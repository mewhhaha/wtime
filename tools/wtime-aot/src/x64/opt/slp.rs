//! Superword-level parallelism, scalar packing, and wide SIMD fusion.

use super::{CfgDom, HashMap, HashSet, PassResult, fx_map, fx_map_cap, fx_set, intern_v128_const};
use crate::x64::ir::{
    Block, BlockId, ByteMaskCombine, CmpBranchKind, CmpOp, FloatBinOp, FloatUnOp, Inst, IntBinOp,
    IrFunc, LoadKind, Op, SimdLaneKind, SimdSplatKind, StoreKind, Term, Ty, Val, ValRange,
    WideChainDesc, WideStep, WideStepOp,
};
use crate::x64::module::{MAX_BLOCKS_PER_FN, MAX_IR_VALS_PER_FN, MAX_VAL_POOL_PER_FN, X64Module};

#[derive(Clone, Copy)]
struct NarrowLoadDef {
    version: u32,
    addr: Val,
    offset: u64,
    is_v128: bool,
}

impl NarrowLoadDef {
    const EMPTY: Self = Self {
        version: 0,
        addr: Val(0),
        offset: 0,
        is_v128: false,
    };

    #[cfg(test)]
    fn from_op(version: u32, op: Op) -> Self {
        match op {
            Op::Load {
                kind: kind @ (LoadKind::V128 | LoadKind::I64),
                addr,
                offset,
                checked: true,
            } => Self {
                version,
                addr,
                offset,
                is_v128: kind == LoadKind::V128,
            },
            _ => Self::EMPTY,
        }
    }
}

/// Scalarize a lane read from a checked vector load. Any original bounds
/// checks still cover all 16 bytes. A write or call ends the forwarding window.
pub(super) fn narrow_checked_vector_loads(ir: &mut IrFunc) -> bool {
    if ir.val_tys.len() > 65_536 {
        return false;
    }
    let mut has_checked_load = false;
    let mut has_narrow_use = false;
    for bb in &ir.blocks {
        for inst in &bb.insts {
            match inst.op {
                Op::Load {
                    kind: LoadKind::V128 | LoadKind::I64,
                    checked: true,
                    ..
                } => has_checked_load = true,
                Op::V128ExtractLane {
                    kind: SimdLaneKind::I64x2 | SimdLaneKind::I32x4,
                    ..
                }
                | Op::I32WrapI64(_) => has_narrow_use = true,
                _ => {}
            }
        }
        if has_checked_load && has_narrow_use {
            break;
        }
    }
    if !has_checked_load || !has_narrow_use {
        return false;
    }
    let mut defs = vec![NarrowLoadDef::EMPTY; ir.val_tys.len()];
    let mut version = 0u32;
    let mut changed = false;
    for bb in &mut ir.blocks {
        version += 1;
        for inst in &mut bb.insts {
            if inst.op.has_side_effect()
                && !matches!(inst.op, Op::BoundsCheck { .. } | Op::Load { .. })
            {
                version += 1;
            }
            let Some(res) = inst.res else { continue };
            if let Some(load) = narrow_checked_load(inst.op, &defs, version) {
                inst.op = load;
                changed = true;
            }
            if let Op::Load {
                kind: kind @ (LoadKind::V128 | LoadKind::I64),
                addr,
                offset,
                checked: true,
            } = inst.op
            {
                defs[res.0 as usize] = NarrowLoadDef {
                    version,
                    addr,
                    offset,
                    is_v128: kind == LoadKind::V128,
                };
            }
        }
    }
    changed
}

fn narrow_checked_load(op: Op, defs: &[NarrowLoadDef], version: u32) -> Option<Op> {
    let (val, want_v128, kind, displacement) = match op {
        Op::V128ExtractLane {
            kind: SimdLaneKind::I64x2,
            v,
            lane,
        } => (v, true, LoadKind::I64, u64::from(lane) * 8),
        Op::V128ExtractLane {
            kind: SimdLaneKind::I32x4,
            v,
            lane,
        } => (v, true, LoadKind::I32, u64::from(lane) * 4),
        Op::I32WrapI64(v) => (v, false, LoadKind::I32, 0),
        _ => return None,
    };
    let def = defs[val.0 as usize];
    if def.version == version && def.is_v128 == want_v128 {
        Some(Op::Load {
            kind,
            addr: def.addr,
            offset: def.offset.checked_add(displacement)?,
            checked: true,
        })
    } else {
        None
    }
}

/// Reconstruct lane-wise F32 arithmetic before a complete four-lane pack.
pub(super) fn slp_vectorize_f32_packs(ir: &mut IrFunc) -> bool {
    if ir.uses_gc || ir.val_tys.len() > 65_536 {
        return false;
    }
    if !ir.blocks.iter().flat_map(|bb| &bb.insts).any(|inst| {
        matches!(
            inst.op,
            Op::V128ReplaceLane {
                kind: SimdLaneKind::F32x4,
                lane: 3,
                ..
            }
        )
    }) {
        return false;
    }

    let mut changed = pack_adjacent_f32_loads(ir);
    let mut defs = vec![None; ir.val_tys.len()];
    let mut uses = vec![0u32; ir.val_tys.len()];
    for bb in &ir.blocks {
        for inst in &bb.insts {
            if let Some(res) = inst.res {
                defs[res.0 as usize] = Some(inst.op);
            }
            inst.op
                .for_each_use(&ir.val_pool, |v| uses[v.0 as usize] += 1);
        }
        bb.term
            .for_each_use(&ir.val_pool, &ir.br_tables, |v| uses[v.0 as usize] += 1);
    }

    for bb in &mut ir.blocks {
        if !bb.insts.iter().any(|inst| {
            matches!(
                inst.op,
                Op::V128ReplaceLane {
                    kind: SimdLaneKind::F32x4,
                    lane: 3,
                    ..
                }
            )
        }) {
            continue;
        }
        let mut rebuilt = Vec::with_capacity(bb.insts.len());
        for inst in bb.insts.drain(..) {
            let Op::V128ReplaceLane {
                kind: SimdLaneKind::F32x4,
                lane: 3,
                v,
                x,
            } = inst.op
            else {
                rebuilt.push(inst);
                continue;
            };
            let Some(lanes) = f32_pack_lanes(&defs, &uses, v, x) else {
                rebuilt.push(inst);
                continue;
            };
            let mut pack = F32Pack {
                defs: &defs,
                uses: &uses,
                insts: Vec::new(),
                masks: Vec::new(),
                first_val: ir.val_tys.len(),
                first_mask: ir.v128_consts.len(),
                saved: 4,
            };
            pack.emit_lanes(lanes, 0);
            if pack.insts.len() >= pack.saved
                || pack.saved == 4
                || pack.first_val + pack.insts.len() > MAX_IR_VALS_PER_FN
            {
                rebuilt.push(inst);
                continue;
            }
            // The final instruction takes the old result ID. Dead scalar work and the
            // original splat/insert chain are removed by the ordinary use-driven DCE.
            let Some(last) = pack.insts.last_mut() else {
                rebuilt.push(inst);
                continue;
            };
            last.res = inst.res;
            ir.val_tys
                .extend(std::iter::repeat_n(Ty::V128, pack.insts.len() - 1));
            ir.v128_consts.extend(pack.masks);
            rebuilt.extend(pack.insts);
            changed = true;
        }
        bb.insts = rebuilt;
    }
    changed
}

/// Adjacent scalar reads can supply a packed consumer and retain scalar lane
/// uses. Widen only across consecutive loads, so even when loads can trap
/// the combined read observes the same bytes before any intervening effects.
fn pack_adjacent_f32_loads(ir: &mut IrFunc) -> bool {
    let mut changed = false;
    for bb in &mut ir.blocks {
        if bb.insts.len() < 4 {
            continue;
        }
        let mut at = 0;
        let mut packed = Vec::new();
        while let Some(group) = bb.insts.get(at..at + 4) {
            let Op::Load {
                kind: LoadKind::F32,
                addr,
                offset,
                checked: _,
            } = group[0].op
            else {
                at += 1;
                continue;
            };
            if offset.checked_add(16).is_none()
                || ir.val_tys.len() == MAX_IR_VALS_PER_FN
                || !group.iter().enumerate().all(|(lane, inst)| {
                    matches!(inst.op, Op::Load { kind: LoadKind::F32, addr: a, offset: o, .. }
                        if a == addr && o == offset + lane as u64 * 4)
                })
            {
                at += 1;
                continue;
            }
            let checked = group
                .iter()
                .all(|inst| matches!(inst.op, Op::Load { checked: true, .. }));
            let vector = Val(ir.val_tys.len() as u32);
            ir.val_tys.push(Ty::V128);
            packed.push((
                at,
                Inst {
                    res: Some(vector),
                    op: Op::Load {
                        kind: LoadKind::V128,
                        addr,
                        offset,
                        checked,
                    },
                },
            ));
            for lane in 0..4 {
                bb.insts[at + lane].op = Op::V128ExtractLane {
                    kind: SimdLaneKind::F32x4,
                    v: vector,
                    lane: lane as u8,
                };
            }
            at += 4;
        }
        if !packed.is_empty() {
            changed = true;
            let mut loads = packed.into_iter().peekable();
            let mut rebuilt = Vec::with_capacity(bb.insts.len() + loads.len());
            for (index, inst) in bb.insts.drain(..).enumerate() {
                if loads.peek().is_some_and(|(insert, _)| *insert == index)
                    && let Some((_, load)) = loads.next()
                {
                    rebuilt.push(load);
                }
                rebuilt.push(inst);
            }
            bb.insts = rebuilt;
        }
    }
    changed
}

fn f32_pack_lanes(defs: &[Option<Op>], uses: &[u32], mut v: Val, x: Val) -> Option<[Val; 4]> {
    let mut lanes = [x; 4];
    for lane in (1..=2).rev() {
        if uses[v.0 as usize] != 1 {
            return None;
        }
        let Op::V128ReplaceLane {
            kind: SimdLaneKind::F32x4,
            lane: actual,
            v: prev,
            x,
        } = defs[v.0 as usize]?
        else {
            return None;
        };
        if actual != lane {
            return None;
        }
        lanes[lane as usize] = x;
        v = prev;
    }
    if uses[v.0 as usize] != 1 {
        return None;
    }
    let Op::V128Splat {
        kind: SimdSplatKind::F32x4,
        val,
    } = defs[v.0 as usize]?
    else {
        return None;
    };
    lanes[0] = val;
    Some(lanes)
}

struct F32Pack<'a> {
    defs: &'a [Option<Op>],
    uses: &'a [u32],
    insts: Vec<Inst>,
    masks: Vec<[u8; 16]>,
    first_val: usize,
    first_mask: usize,
    saved: usize,
}

impl F32Pack<'_> {
    fn emit(&mut self, op: Op) -> Val {
        let val = Val((self.first_val + self.insts.len()) as u32);
        self.insts.push(Inst { res: Some(val), op });
        val
    }

    fn emit_lanes(&mut self, lanes: [Val; 4], depth: u8) -> Val {
        if depth < 5
            && let Some(Op::F32Bin(bin, ..)) = self.defs[lanes[0].0 as usize]
            && let Some(op) = match bin {
                FloatBinOp::Add => Some(0xfde4),
                FloatBinOp::Sub => Some(0xfde5),
                FloatBinOp::Mul => Some(0xfde6),
                _ => None,
            }
            && lanes.iter().all(|v| {
                self.uses[v.0 as usize] == 1
                    && matches!(self.defs[v.0 as usize], Some(Op::F32Bin(kind, ..)) if kind == bin)
            })
        {
            let mut left = lanes;
            let mut right = lanes;
            for (i, v) in lanes.into_iter().enumerate() {
                let Some(Op::F32Bin(_, a, b)) = self.defs[v.0 as usize] else {
                    unreachable!()
                };
                left[i] = a;
                right[i] = b;
            }
            let a = self.emit_lanes(left, depth + 1);
            let b = self.emit_lanes(right, depth + 1);
            self.saved += 4;
            return self.emit(Op::V128Bin { op, a, b });
        }

        if let Some((a, b, mask)) = self.extract_shuffle(lanes) {
            if a == b && mask == std::array::from_fn(|i| i as u8) {
                return a;
            }
            let lanes_idx = (self.first_mask + self.masks.len()) as u32;
            self.masks.push(mask);
            return self.emit(Op::V128Shuffle { a, b, lanes_idx });
        }

        if lanes.iter().all(|v| *v == lanes[0]) {
            return self.emit(Op::V128Splat {
                kind: SimdSplatKind::F32x4,
                val: lanes[0],
            });
        }
        let mut v = self.emit(Op::V128Splat {
            kind: SimdSplatKind::F32x4,
            val: lanes[0],
        });
        for (lane, x) in lanes.into_iter().enumerate().skip(1) {
            if x != lanes[0] {
                v = self.emit(Op::V128ReplaceLane {
                    kind: SimdLaneKind::F32x4,
                    v,
                    x,
                    lane: lane as u8,
                });
            }
        }
        v
    }

    fn extract_shuffle(&self, lanes: [Val; 4]) -> Option<(Val, Val, [u8; 16])> {
        let mut a = None;
        let mut b = None;
        let mut mask = [0; 16];
        for (i, x) in lanes.into_iter().enumerate() {
            let Op::V128ExtractLane {
                kind: SimdLaneKind::F32x4,
                v,
                lane,
            } = self.defs[x.0 as usize]?
            else {
                return None;
            };
            let base = if *a.get_or_insert(v) == v {
                0
            } else if *b.get_or_insert(v) == v {
                16
            } else {
                return None;
            };
            for byte in 0..4 {
                mask[i * 4 + byte] = base + lane * 4 + byte as u8;
            }
        }
        Some((a?, b.or(a)?, mask))
    }
}

#[cfg(test)]
mod scalar_packing_tests {
    use super::*;

    #[test]
    fn narrow_load_retains_checked_extent_and_memory_version() {
        let vector = Op::Load {
            kind: LoadKind::V128,
            addr: Val(0),
            offset: 7,
            checked: true,
        };
        let read = Op::V128ExtractLane {
            kind: SimdLaneKind::I64x2,
            v: Val(1),
            lane: 1,
        };
        let defs = [NarrowLoadDef::EMPTY, NarrowLoadDef::from_op(1, vector)];
        assert!(matches!(
            narrow_checked_load(read, &defs, 1),
            Some(Op::Load {
                kind: LoadKind::I64,
                addr: Val(0),
                offset: 15,
                checked: true
            })
        ));
        assert!(narrow_checked_load(read, &defs, 2).is_none());
        let unchecked = Op::Load {
            kind: LoadKind::V128,
            addr: Val(0),
            offset: 7,
            checked: false,
        };
        assert!(
            narrow_checked_load(
                read,
                &[NarrowLoadDef::EMPTY, NarrowLoadDef::from_op(1, unchecked)],
                1
            )
            .is_none()
        );
    }

    #[test]
    fn f32_pack_keeps_subtraction_operand_order() {
        let mut defs = vec![None; 12];
        let mut uses = vec![0; 12];
        let lanes = std::array::from_fn(|i| {
            defs[i + 8] = Some(Op::F32Bin(
                FloatBinOp::Sub,
                Val(i as u32),
                Val((i + 4) as u32),
            ));
            uses[i + 8] = 1;
            Val((i + 8) as u32)
        });
        let mut pack = F32Pack {
            defs: &defs,
            uses: &uses,
            insts: Vec::new(),
            masks: Vec::new(),
            first_val: defs.len(),
            first_mask: 0,
            saved: 0,
        };
        pack.emit_lanes(lanes, 0);
        assert_eq!(pack.saved, 4);
        assert!(matches!(
            pack.insts[0].op,
            Op::V128Splat { val: Val(0), .. }
        ));
        assert!(matches!(
            pack.insts[4].op,
            Op::V128Splat { val: Val(4), .. }
        ));
        assert!(matches!(
            pack.insts[8].op,
            Op::V128Bin {
                op: 0xfde5,
                a: Val(15),
                b: Val(19)
            }
        ));
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum SlpKind {
    Bin(u16),
    Un(u16),
}

#[derive(Clone, Copy)]
enum SlpOperandPlan {
    Existing(Val),
    Splat(Val),
    ConstPair(u64, u64),
}

#[inline]
fn is_nz_non_nan_f64_bits(bits: u64) -> bool {
    (bits & 0x7fff_ffff_ffff_ffff) != 0 && !f64::from_bits(bits).is_nan()
}

fn classify_slp_f64_op(op: Op, const_f64: &[Option<u64>]) -> Option<(SlpKind, Val, Option<Val>)> {
    let is_nz = |v: Val| {
        const_f64
            .get(v.0 as usize)
            .copied()
            .flatten()
            .is_some_and(is_nz_non_nan_f64_bits)
    };
    match op {
        Op::F64Bin(FloatBinOp::Add, a, b) => Some((SlpKind::Bin(0xfdf0), a, Some(b))),
        Op::F64Bin(FloatBinOp::Sub, a, b) => Some((SlpKind::Bin(0xfdf1), a, Some(b))),
        Op::F64Bin(FloatBinOp::Mul, a, b) => Some((SlpKind::Bin(0xfdf2), a, Some(b))),
        Op::F64Bin(FloatBinOp::Div, a, b) => Some((SlpKind::Bin(0xfdf3), a, Some(b))),
        Op::F64Un(FloatUnOp::Abs, a) => Some((SlpKind::Un(0xfdec), a, None)),
        Op::F64Un(FloatUnOp::Neg, a) => Some((SlpKind::Un(0xfded), a, None)),
        Op::F64Un(FloatUnOp::Sqrt, a) => Some((SlpKind::Un(0xfdef), a, None)),
        Op::F64Un(FloatUnOp::Ceil, a) => Some((SlpKind::Un(0xfd74), a, None)),
        Op::F64Un(FloatUnOp::Floor, a) => Some((SlpKind::Un(0xfd75), a, None)),
        Op::F64Un(FloatUnOp::Trunc, a) => Some((SlpKind::Un(0xfd7a), a, None)),
        Op::F64Un(FloatUnOp::Nearest, a) => Some((SlpKind::Un(0xfd94), a, None)),
        // Bit-exact IEEE-754 `pmin` (`0xfdf6`: `b < a ? b : a`) and `pmax` (`0xfdf7`: `b > a ? b : a`).
        Op::CmpSelect {
            kind: CmpBranchKind::F64(cop),
            a,
            b,
            tv,
            fv,
        } => match cop {
            CmpOp::LtS if tv == a && fv == b => Some((SlpKind::Bin(0xfdf6), b, Some(a))),
            CmpOp::GtS if tv == a && fv == b => Some((SlpKind::Bin(0xfdf7), b, Some(a))),
            CmpOp::LeS if tv == a && fv == b && is_nz(b) => {
                Some((SlpKind::Bin(0xfdf6), b, Some(a)))
            }
            CmpOp::GeS if tv == a && fv == b && is_nz(b) => {
                Some((SlpKind::Bin(0xfdf7), b, Some(a)))
            }
            CmpOp::LtS if tv == b && fv == a => Some((SlpKind::Bin(0xfdf7), a, Some(b))),
            CmpOp::GtS if tv == b && fv == a => Some((SlpKind::Bin(0xfdf6), a, Some(b))),
            CmpOp::LeS if tv == b && fv == a && is_nz(a) => {
                Some((SlpKind::Bin(0xfdf7), a, Some(b)))
            }
            CmpOp::GeS if tv == b && fv == a && is_nz(a) => {
                Some((SlpKind::Bin(0xfdf6), a, Some(b)))
            }
            _ => None,
        },
        _ => None,
    }
}

#[inline]
fn op_touches_linear_mem(op: &Op) -> bool {
    matches!(
        op,
        Op::BoundsCheck { .. }
            | Op::Load { .. }
            | Op::Store { .. }
            | Op::V128LoadLane { .. }
            | Op::V128StoreLane { .. }
            | Op::MemGrow(_)
            | Op::MemCopy { .. }
            | Op::MemFill { .. }
            | Op::MemCopyConst { .. }
            | Op::MemFillConst { .. }
            | Op::MemByteSum { .. }
            | Op::MemByteBlur3Div { .. }
            | Op::F64x4BinMem { .. }
            | Op::SlpWideChain { .. }
            | Op::Avx2ByteMask32 { .. }
            | Op::SimdOuterLoop { .. }
            | Op::F64AxpyLoop { .. }
            | Op::VecElemLoop { .. }
            | Op::VecReduceLoop { .. }
            | Op::Call { .. }
            | Op::CallIndirect { .. }
            | Op::Trap(_)
    )
}

/// Bit-exact 128-bit SSE2 `f64x2` Superword-Level Parallelism (SLP) vectorizer:
/// 1. Packs adjacent checked `F64` load pairs `(addr, off)` + `(addr, off+8)` into `Load(V128)`.
/// 2. Propagates packed `f64x2` lanes through isomorphic IEEE-754 `Add/Sub/Mul/Div/Un/pmin/pmax`
///    ops (hoisting loop-invariant constant pairs and scalar splats into the immediate dominator).
/// 3. Packs paired loop-carried `F64` sum accumulators `(acc0 += x0, acc1 += x1)` in rotated
///    single-block loops into a single `V128` `addpd` accumulator (preserving exact iteration order!).
/// 4. Combines adjacent checked `F64` store pairs into a single `Store(V128)`.
pub(super) fn slp_vectorize_f64x2(ir: &mut IrFunc, dom: &CfgDom) -> PassResult {
    // Fast-path exit: skip immediately unless a block contains an adjacent same-base checked
    // `F64` load pair (`offset +/- 8`) before allocating function-wide `const_f64`/`def_block`.
    let mut candidate_blocks: Vec<usize> = Vec::new();
    let mut seen_f64: Vec<(Val, u64)> = Vec::new();
    for (bi, bb) in ir.blocks.iter().enumerate() {
        seen_f64.clear();
        let mut has_pair = false;
        for inst in &bb.insts {
            if let Op::Load {
                kind: LoadKind::F64,
                addr,
                offset,
                checked: true,
            } = inst.op
            {
                if seen_f64
                    .iter()
                    .any(|&(pa, po)| pa == addr && po.abs_diff(offset) == 8)
                {
                    has_pair = true;
                    break;
                }
                if seen_f64.len() < 32 {
                    seen_f64.push((addr, offset));
                } else {
                    has_pair = true;
                    break;
                }
            }
        }
        if has_pair {
            candidate_blocks.push(bi);
        }
    }
    if candidate_blocks.is_empty() {
        return PassResult::default();
    }

    // Collect global `ConstF64` bits and `def_block` for safe hoisting & constant-pair packing.
    let mut const_f64: Vec<Option<u64>> = vec![None; ir.val_tys.len()];
    let mut def_block: Vec<u32> = vec![u32::MAX; ir.val_tys.len()];
    for (bi, bb) in ir.blocks.iter().enumerate() {
        let bu = bi as u32;
        for &p in &bb.params {
            def_block[p.0 as usize] = bu;
        }
        for inst in &bb.insts {
            if let Some(r) = inst.res {
                def_block[r.0 as usize] = bu;
                if let Op::ConstF64(bits) = inst.op {
                    const_f64[r.0 as usize] = Some(bits);
                }
            }
            match inst.op {
                Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                    for &rv in ir.pool_slice(rets) {
                        def_block[rv.0 as usize] = bu;
                    }
                }
                _ => {}
            }
        }
    }

    let mut changed_cfg = false;
    let mut changed_any = false;

    for bi in candidate_blocks {
        if ir.val_tys.len() + 128 > MAX_IR_VALS_PER_FN
            || ir.val_pool.len() + 128 > MAX_VAL_POOL_PER_FN
            || ir.blocks.len() + 4 > MAX_BLOCKS_PER_FN
        {
            break;
        }

        // Optional loop-invariant hoist target: immediate dominator of a loop header.
        let hoist_bb: Option<u32> = if bi != 0 && ir.blocks[bi].is_loop_header {
            let id = dom.idom[bi];
            if id != u32::MAX && id as usize != bi && dom.dominates(id, bi as u32) {
                Some(id)
            } else {
                None
            }
        } else {
            None
        };

        let mut pair_of: HashMap<(Val, Val), Val> = fx_map();
        let mut splat_of: HashMap<Val, Val> = fx_map();
        let mut const_vec_of: HashMap<(u64, u64), Val> = fx_map();

        // Phase 1: Pack adjacent checked `F64` load pairs in the same memory-write epoch
        // (also stepping past checked stores on the same base pointer proven disjoint from the hoisted load).
        let mut load_pairs: Vec<(usize, usize, Val, u64, Val, Val)> = Vec::new();
        {
            let insts = &ir.blocks[bi].insts;
            let mut mem_ep = 0u32;
            let mut stores_in_ep: Vec<(usize, Val, u64, u64)> = Vec::new();
            let mut open: Vec<(usize, u32, Val, u64, Val)> = Vec::new();
            let mut used = vec![false; insts.len()];
            for (idx, inst) in insts.iter().enumerate() {
                if let Op::Load {
                    kind: LoadKind::F64,
                    addr,
                    offset,
                    checked: true,
                } = inst.op
                    && let Some(res) = inst.res
                {
                    let mut matched = None;
                    for (oi, &(pidx, pep, paddr, poff, pres)) in open.iter().enumerate() {
                        if used[pidx] || pep != mem_ep || paddr != addr {
                            continue;
                        }
                        let is_adj = (poff.checked_add(8) == Some(offset)
                            && poff.checked_add(16).is_some())
                            || (offset.checked_add(8) == Some(poff)
                                && offset.checked_add(16).is_some());
                        if !is_adj {
                            continue;
                        }
                        // Moving `Load(addr, offset)` up to `pidx` is valid iff every store in `(pidx..idx)`
                        // is on the same base `addr` and disjoint from `[offset, offset + 8)`.
                        let no_alias = stores_in_ep
                            .iter()
                            .filter(|&&(sidx, _, _, _)| sidx > pidx)
                            .all(|&(_, sa, soff, ssz)| {
                                sa == addr
                                    && (soff.checked_add(ssz).is_some_and(|e| e <= offset)
                                        || offset.checked_add(8).is_some_and(|e| e <= soff))
                            });
                        if !no_alias {
                            continue;
                        }
                        if poff.checked_add(8) == Some(offset) {
                            matched = Some((oi, pidx, poff, pres, res));
                        } else {
                            matched = Some((oi, pidx, offset, res, pres));
                        }
                        break;
                    }
                    if let Some((oi, pidx, off_lo, vlo, vhi)) = matched {
                        used[pidx] = true;
                        used[idx] = true;
                        open.swap_remove(oi);
                        load_pairs.push((pidx, idx, addr, off_lo, vlo, vhi));
                    } else {
                        open.push((idx, mem_ep, addr, offset, res));
                    }
                } else if let Op::Store {
                    kind,
                    addr: sa,
                    offset: soff,
                    checked: true,
                    ..
                } = inst.op
                {
                    stores_in_ep.push((idx, sa, soff, kind.bytes()));
                } else if inst.op.has_side_effect() {
                    mem_ep = mem_ep.wrapping_add(1);
                    stores_in_ep.clear();
                }
            }
        }
        if load_pairs.is_empty() {
            continue;
        }

        // Apply Phase 1 load replacements.
        let mut replace_at: HashMap<usize, Vec<Inst>> = fx_map_cap(load_pairs.len());
        let mut remove_idx: HashSet<usize> = fx_set();
        for (first_idx, second_idx, addr, off_lo, vlo, vhi) in load_pairs {
            let vec_v = ir.push_val(Ty::V128);
            def_block.push(bi as u32);
            const_f64.push(None);
            pair_of.insert((vlo, vhi), vec_v);
            replace_at.insert(
                first_idx,
                vec![
                    Inst {
                        res: Some(vec_v),
                        op: Op::Load {
                            kind: LoadKind::V128,
                            addr,
                            offset: off_lo,
                            checked: true,
                        },
                    },
                    Inst {
                        res: Some(vhi),
                        op: Op::V128ExtractLane {
                            kind: SimdLaneKind::F64x2,
                            v: vec_v,
                            lane: 1,
                        },
                    },
                    Inst {
                        res: Some(vlo),
                        op: Op::V128ExtractLane {
                            kind: SimdLaneKind::F64x2,
                            v: vec_v,
                            lane: 0,
                        },
                    },
                ],
            );
            remove_idx.insert(second_idx);
        }
        {
            let old = std::mem::take(&mut ir.blocks[bi].insts);
            let mut rebuilt = Vec::with_capacity(old.len() + replace_at.len() * 2);
            for (idx, inst) in old.into_iter().enumerate() {
                if remove_idx.contains(&idx) {
                    continue;
                }
                if let Some(rep) = replace_at.remove(&idx) {
                    rebuilt.extend(rep);
                } else {
                    rebuilt.push(inst);
                }
            }
            ir.blocks[bi].insts = rebuilt;
        }
        changed_any = true;

        // Phase 2: Iteratively pair isomorphic scalar `F64` ops fed by packed pairs.
        for _sweep in 0..8 {
            if ir.val_tys.len() + 64 > MAX_IR_VALS_PER_FN {
                break;
            }
            let insts_len = ir.blocks[bi].insts.len();
            let mut pos_in_bb: HashMap<Val, usize> = fx_map_cap(insts_len);
            for (idx, inst) in ir.blocks[bi].insts.iter().enumerate() {
                if let Some(r) = inst.res {
                    pos_in_bb.insert(r, idx);
                }
            }
            struct PendingNode {
                idx: usize,
                res: Val,
                kind: SlpKind,
                op0: Val,
                op1: Option<Val>,
            }
            let mut pending: Vec<PendingNode> = Vec::new();
            let mut paired = vec![false; insts_len];
            struct MatchedSlpOp {
                i0: usize,
                i1: usize,
                place_at_i0: bool,
                kind: SlpKind,
                r0: Val,
                r1: Val,
                plan_a: SlpOperandPlan,
                plan_b: Option<SlpOperandPlan>,
            }
            let mut matched_ops: Vec<MatchedSlpOp> = Vec::new();

            let resolve_plan = |x0: Val, x1: Val, pairs: &HashMap<(Val, Val), Val>| {
                if let Some(&v) = pairs.get(&(x0, x1)) {
                    Some(SlpOperandPlan::Existing(v))
                } else if x0 == x1 {
                    Some(SlpOperandPlan::Splat(x0))
                } else if let (Some(b0), Some(b1)) = (
                    const_f64.get(x0.0 as usize).copied().flatten(),
                    const_f64.get(x1.0 as usize).copied().flatten(),
                ) {
                    Some(SlpOperandPlan::ConstPair(b0, b1))
                } else {
                    None
                }
            };

            let plan_def_pos =
                |plan: SlpOperandPlan, pos_map: &HashMap<Val, usize>| -> Option<usize> {
                    match plan {
                        SlpOperandPlan::Existing(v) => pos_map.get(&v).copied(),
                        SlpOperandPlan::Splat(s) => pos_map.get(&s).copied(),
                        SlpOperandPlan::ConstPair(_, _) => None,
                    }
                };

            for (idx, inst) in ir.blocks[bi].insts.iter().enumerate() {
                let Some(res) = inst.res else {
                    continue;
                };
                let Some((kind, op0, op1)) = classify_slp_f64_op(inst.op, &const_f64) else {
                    continue;
                };
                let mut found = None;
                for (pi, p) in pending.iter().enumerate() {
                    if paired[p.idx] || p.kind != kind || p.res == res {
                        continue;
                    }
                    let plans: Option<(SlpOperandPlan, Option<SlpOperandPlan>)> = match (p.op1, op1)
                    {
                        (None, None) => {
                            if let Some(&v) = pair_of.get(&(p.op0, op0)) {
                                Some((SlpOperandPlan::Existing(v), None))
                            } else {
                                None
                            }
                        }
                        (Some(pb), Some(cb)) => {
                            let direct = resolve_plan(p.op0, op0, &pair_of)
                                .zip(resolve_plan(pb, cb, &pair_of))
                                .filter(|(pa, pb_p)| {
                                    matches!(pa, SlpOperandPlan::Existing(_))
                                        || matches!(pb_p, SlpOperandPlan::Existing(_))
                                });
                            if let Some((pa, pb_p)) = direct {
                                Some((pa, Some(pb_p)))
                            } else if matches!(kind, SlpKind::Bin(0xfdf0 | 0xfdf2)) {
                                // Commutative `add`/`mul`: also try `(p.op0, cb)` and `(pb, op0)`.
                                resolve_plan(p.op0, cb, &pair_of)
                                    .zip(resolve_plan(pb, op0, &pair_of))
                                    .filter(|(pa, pb_p)| {
                                        matches!(pa, SlpOperandPlan::Existing(_))
                                            || matches!(pb_p, SlpOperandPlan::Existing(_))
                                    })
                                    .map(|(pa, pb_p)| (pa, Some(pb_p)))
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    let Some((plan_a, plan_b)) = plans else {
                        continue;
                    };

                    // Verify safe SSA placement at `p.idx` (preferred) or `idx`.
                    let max_dep = [
                        plan_def_pos(plan_a, &pos_in_bb),
                        plan_b.and_then(|pb_p| plan_def_pos(pb_p, &pos_in_bb)),
                    ]
                    .into_iter()
                    .flatten()
                    .max();
                    let can_place_at_i0 = max_dep.is_none_or(|d| d < p.idx);
                    if can_place_at_i0 {
                        found = Some((pi, p.idx, true, p.res, plan_a, plan_b));
                        break;
                    }
                    // Check if `p.res` has zero uses in `(p.idx + 1)..=idx`.
                    let mut p_used_between = false;
                    for mid in &ir.blocks[bi].insts[(p.idx + 1)..=idx] {
                        mid.op.for_each_use(&ir.val_pool, |u| {
                            if u == p.res {
                                p_used_between = true;
                            }
                        });
                        if p_used_between {
                            break;
                        }
                    }
                    if !p_used_between && max_dep.is_none_or(|d| d < idx) {
                        found = Some((pi, p.idx, false, p.res, plan_a, plan_b));
                        break;
                    }
                }
                if let Some((pi, i0, place_at_i0, r0, plan_a, plan_b)) = found {
                    paired[i0] = true;
                    paired[idx] = true;
                    pending.swap_remove(pi);
                    matched_ops.push(MatchedSlpOp {
                        i0,
                        i1: idx,
                        place_at_i0,
                        kind,
                        r0,
                        r1: res,
                        plan_a,
                        plan_b,
                    });
                } else {
                    pending.push(PendingNode {
                        idx,
                        res,
                        kind,
                        op0,
                        op1,
                    });
                }
            }
            if matched_ops.is_empty() {
                break;
            }

            let mut rep_map: HashMap<usize, Vec<Inst>> = fx_map_cap(matched_ops.len());
            let mut del_set: HashSet<usize> = fx_set();
            for MatchedSlpOp {
                i0,
                i1,
                place_at_i0,
                kind,
                r0,
                r1,
                plan_a,
                plan_b,
            } in matched_ops
            {
                let mut local_prefix: Vec<Inst> = Vec::new();
                let mut materialize = |plan: SlpOperandPlan, prefix: &mut Vec<Inst>| -> Val {
                    match plan {
                        SlpOperandPlan::Existing(v) => v,
                        SlpOperandPlan::ConstPair(b0, b1) => {
                            if let Some(&cv) = const_vec_of.get(&(b0, b1)) {
                                return cv;
                            }
                            let mut bytes = [0u8; 16];
                            bytes[0..8].copy_from_slice(&b0.to_le_bytes());
                            bytes[8..16].copy_from_slice(&b1.to_le_bytes());
                            let cidx = intern_v128_const(ir, bytes);
                            let cv = ir.push_val(Ty::V128);
                            const_f64.push(None);
                            if let Some(hb) = hoist_bb {
                                def_block.push(hb);
                                ir.blocks[hb as usize].insts.push(Inst {
                                    res: Some(cv),
                                    op: Op::ConstV128(cidx),
                                });
                                const_vec_of.insert((b0, b1), cv);
                            } else {
                                def_block.push(bi as u32);
                                prefix.push(Inst {
                                    res: Some(cv),
                                    op: Op::ConstV128(cidx),
                                });
                            }
                            cv
                        }
                        SlpOperandPlan::Splat(s) => {
                            if let Some(bits) = const_f64.get(s.0 as usize).copied().flatten() {
                                if let Some(&cv) = const_vec_of.get(&(bits, bits)) {
                                    return cv;
                                }
                                let mut bytes = [0u8; 16];
                                bytes[0..8].copy_from_slice(&bits.to_le_bytes());
                                bytes[8..16].copy_from_slice(&bits.to_le_bytes());
                                let cidx = intern_v128_const(ir, bytes);
                                let cv = ir.push_val(Ty::V128);
                                const_f64.push(None);
                                if let Some(hb) = hoist_bb {
                                    def_block.push(hb);
                                    ir.blocks[hb as usize].insts.push(Inst {
                                        res: Some(cv),
                                        op: Op::ConstV128(cidx),
                                    });
                                    const_vec_of.insert((bits, bits), cv);
                                } else {
                                    def_block.push(bi as u32);
                                    prefix.push(Inst {
                                        res: Some(cv),
                                        op: Op::ConstV128(cidx),
                                    });
                                }
                                return cv;
                            }
                            if let Some(&sv) = splat_of.get(&s) {
                                return sv;
                            }
                            let sv = ir.push_val(Ty::V128);
                            const_f64.push(None);
                            let s_db = def_block[s.0 as usize];
                            let can_hoist = hoist_bb.is_some_and(|hb| {
                                s_db != u32::MAX && s_db != bi as u32 && dom.dominates(s_db, hb)
                            });
                            if can_hoist {
                                let hb = hoist_bb.unwrap();
                                def_block.push(hb);
                                ir.blocks[hb as usize].insts.push(Inst {
                                    res: Some(sv),
                                    op: Op::V128Splat {
                                        kind: SimdSplatKind::F64x2,
                                        val: s,
                                    },
                                });
                                splat_of.insert(s, sv);
                            } else {
                                def_block.push(bi as u32);
                                prefix.push(Inst {
                                    res: Some(sv),
                                    op: Op::V128Splat {
                                        kind: SimdSplatKind::F64x2,
                                        val: s,
                                    },
                                });
                            }
                            sv
                        }
                    }
                };
                let va = materialize(plan_a, &mut local_prefix);
                let vb_opt = plan_b.map(|pb_p| materialize(pb_p, &mut local_prefix));
                let vec_res = ir.push_val(Ty::V128);
                def_block.push(bi as u32);
                const_f64.push(None);
                let vec_op = match (kind, vb_opt) {
                    (SlpKind::Bin(op), Some(vb)) => Op::V128Bin { op, a: va, b: vb },
                    (SlpKind::Un(op), None) => Op::V128Un { op, a: va },
                    _ => unreachable!(),
                };
                local_prefix.push(Inst {
                    res: Some(vec_res),
                    op: vec_op,
                });
                local_prefix.push(Inst {
                    res: Some(r1),
                    op: Op::V128ExtractLane {
                        kind: SimdLaneKind::F64x2,
                        v: vec_res,
                        lane: 1,
                    },
                });
                local_prefix.push(Inst {
                    res: Some(r0),
                    op: Op::V128ExtractLane {
                        kind: SimdLaneKind::F64x2,
                        v: vec_res,
                        lane: 0,
                    },
                });
                pair_of.insert((r0, r1), vec_res);
                if place_at_i0 {
                    rep_map.insert(i0, local_prefix);
                    del_set.insert(i1);
                } else {
                    del_set.insert(i0);
                    rep_map.insert(i1, local_prefix);
                }
            }
            let old = std::mem::take(&mut ir.blocks[bi].insts);
            let mut rebuilt = Vec::with_capacity(old.len() + rep_map.len() * 3);
            for (idx, inst) in old.into_iter().enumerate() {
                if del_set.contains(&idx) {
                    continue;
                }
                if let Some(rep) = rep_map.remove(&idx) {
                    rebuilt.extend(rep);
                } else {
                    rebuilt.push(inst);
                }
            }
            ir.blocks[bi].insts = rebuilt;
        }

        // Phase 3: Pack paired loop-carried `F64` sum accumulators in rotated single-block loops.
        if bi != 0
            && ir.blocks[bi].is_loop_header
            && ir.blocks[bi].params.len() >= 2
            && ir.blocks.len() < MAX_BLOCKS_PER_FN
            && let Term::CmpBranch {
                kind,
                a,
                b,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } = ir.blocks[bi].term
            && then_bb.0 as usize == bi
            && else_bb.0 as usize != bi
        {
            let bi_id = BlockId(bi as u32);
            let has_br_table_pred = ir.blocks.iter().enumerate().any(|(ob, obb)| {
                ob != bi
                    && matches!(obb.term, Term::BrTable { table_idx, .. }
                        if ir.br_tables[table_idx as usize].unique_edges.iter().any(|&(t, _)| t == bi_id))
            });
            if !has_br_table_pred {
                let params_snap: Vec<Val> = ir.blocks[bi].params.clone();
                let then_snap: Vec<Val> = ir.pool_slice(then_args).to_vec();
                let else_snap: Vec<Val> = ir.pool_slice(else_args).to_vec();
                // Find candidate scalar accumulators: `param[k]` (`F64`) updated by `next = param[k] + d`.
                let mut acc_cands: Vec<(usize, Val, Val, Val)> = Vec::new(); // (k, p, next, delta)
                for (k, (&p, &nxt)) in params_snap.iter().zip(&then_snap).enumerate() {
                    if ir.val_tys[p.0 as usize] != Ty::F64 || nxt == p {
                        continue;
                    }
                    let Some(delta) = ir.blocks[bi].insts.iter().find_map(|ins| {
                        if ins.res != Some(nxt) {
                            return None;
                        }
                        match ins.op {
                            Op::F64Bin(FloatBinOp::Add, x, y) if x == p => Some(y),
                            Op::F64Bin(FloatBinOp::Add, x, y) if y == p => Some(x),
                            _ => None,
                        }
                    }) else {
                        continue;
                    };
                    // Verify `p` is used ONLY by `nxt` inside `bi` (and optionally `else_args`),
                    // `nxt` is used ONLY by `then_args[k]` (and optionally `else_args`),
                    // and neither `p` nor `nxt` is used by any outside block.
                    let mut p_ok = true;
                    let mut nxt_ok = true;
                    for ins in &ir.blocks[bi].insts {
                        let is_nxt = ins.res == Some(nxt);
                        ins.op.for_each_use(&ir.val_pool, |u| {
                            if u == p && !is_nxt {
                                p_ok = false;
                            }
                            if u == nxt {
                                nxt_ok = false;
                            }
                        });
                    }
                    if !p_ok || !nxt_ok {
                        continue;
                    }
                    // Check terminator comparison operands & other `then_args` slots.
                    if a == p || a == nxt || b == p || b == nxt {
                        continue;
                    }
                    if then_snap
                        .iter()
                        .enumerate()
                        .any(|(j, &v)| j != k && (v == p || v == nxt))
                    {
                        continue;
                    }
                    let mut outside_used = false;
                    for (ob, obb) in ir.blocks.iter().enumerate() {
                        if ob == bi {
                            continue;
                        }
                        for ins in &obb.insts {
                            ins.op.for_each_use(&ir.val_pool, |u| {
                                if u == p || u == nxt {
                                    outside_used = true;
                                }
                            });
                        }
                        obb.term.for_each_use(&ir.val_pool, &ir.br_tables, |u| {
                            if u == p || u == nxt {
                                outside_used = true;
                            }
                        });
                        if outside_used {
                            break;
                        }
                    }
                    if !outside_used {
                        acc_cands.push((k, p, nxt, delta));
                    }
                }

                // Pair accumulators whose deltas `(d0, d1)` are already packed in `pair_of`.
                let mut used_cand = vec![false; acc_cands.len()];
                let mut acc_pairs: Vec<(usize, usize, Val, Val, Val, Val, Val)> = Vec::new();
                for i in 0..acc_cands.len() {
                    if used_cand[i] {
                        continue;
                    }
                    let (k0, p0, n0, d0) = acc_cands[i];
                    for j in (i + 1)..acc_cands.len() {
                        if used_cand[j] {
                            continue;
                        }
                        let (k1, p1, n1, d1) = acc_cands[j];
                        if let Some(&d_vec) = pair_of.get(&(d0, d1)) {
                            used_cand[i] = true;
                            used_cand[j] = true;
                            acc_pairs.push((k0, k1, p0, p1, n0, n1, d_vec));
                            break;
                        } else if let Some(&d_vec) = pair_of.get(&(d1, d0)) {
                            used_cand[i] = true;
                            used_cand[j] = true;
                            acc_pairs.push((k1, k0, p1, p0, n1, n0, d_vec));
                            break;
                        }
                    }
                }

                if !acc_pairs.is_empty()
                    && ir.val_tys.len() + acc_pairs.len() * 12 <= MAX_IR_VALS_PER_FN
                    && ir.val_pool.len()
                        + (params_snap.len() + acc_pairs.len()) * (ir.blocks.len().min(16) + 2)
                        + else_snap.len()
                        <= MAX_VAL_POOL_PER_FN
                {
                    let mut new_then = then_snap.clone();
                    let mut exit_insts: Vec<Inst> = Vec::new();
                    let mut exit_subst: HashMap<Val, Val> = fx_map();
                    let mut packed_specs: Vec<(usize, usize, Val, Val, Val)> = Vec::new(); // (k0, k1, p_vec, next_vec, d_vec)

                    for &(k0, k1, p0, p1, n0, n1, d_vec) in &acc_pairs {
                        let p_vec = ir.push_val(Ty::V128);
                        def_block.push(bi as u32);
                        const_f64.push(None);
                        let next_vec = ir.push_val(Ty::V128);
                        def_block.push(bi as u32);
                        const_f64.push(None);

                        // Turn dead scalar loop carries into self-copies so `prune_block_params` drops them!
                        new_then[k0] = p0;
                        new_then[k1] = p1;
                        new_then.push(next_vec);
                        packed_specs.push((k0, k1, p_vec, next_vec, d_vec));

                        // Extract lanes lazily in `loop_exit_tramp` ONLY if `else_args` uses them.
                        if else_snap.contains(&n0) {
                            let e0 = ir.push_val(Ty::F64);
                            def_block.push(u32::MAX);
                            const_f64.push(None);
                            exit_insts.push(Inst {
                                res: Some(e0),
                                op: Op::V128ExtractLane {
                                    kind: SimdLaneKind::F64x2,
                                    v: next_vec,
                                    lane: 0,
                                },
                            });
                            exit_subst.insert(n0, e0);
                        }
                        if else_snap.contains(&n1) {
                            let e1 = ir.push_val(Ty::F64);
                            def_block.push(u32::MAX);
                            const_f64.push(None);
                            exit_insts.push(Inst {
                                res: Some(e1),
                                op: Op::V128ExtractLane {
                                    kind: SimdLaneKind::F64x2,
                                    v: next_vec,
                                    lane: 1,
                                },
                            });
                            exit_subst.insert(n1, e1);
                        }
                        if else_snap.contains(&p0) {
                            let e0 = ir.push_val(Ty::F64);
                            def_block.push(u32::MAX);
                            const_f64.push(None);
                            exit_insts.push(Inst {
                                res: Some(e0),
                                op: Op::V128ExtractLane {
                                    kind: SimdLaneKind::F64x2,
                                    v: p_vec,
                                    lane: 0,
                                },
                            });
                            exit_subst.insert(p0, e0);
                        }
                        if else_snap.contains(&p1) {
                            let e1 = ir.push_val(Ty::F64);
                            def_block.push(u32::MAX);
                            const_f64.push(None);
                            exit_insts.push(Inst {
                                res: Some(e1),
                                op: Op::V128ExtractLane {
                                    kind: SimdLaneKind::F64x2,
                                    v: p_vec,
                                    lane: 1,
                                },
                            });
                            exit_subst.insert(p1, e1);
                        }
                    }

                    // Prepare outside predecessor edge updates BEFORE mutating `ir.blocks[bi].params`.
                    let n_existing = ir.blocks.len();
                    let mut edge_updates: Vec<(usize, bool, ValRange, Vec<Inst>)> = Vec::new();
                    let mut edges_ok = true;
                    for ob in 0..n_existing {
                        if ob == bi {
                            continue;
                        }
                        let mut targets: Vec<(bool, ValRange)> = Vec::new();
                        match ir.blocks[ob].term {
                            Term::Jump { target, args } if target == bi_id => {
                                targets.push((true, args));
                            }
                            Term::BranchIf {
                                then_bb: tb,
                                then_args: ta,
                                else_bb: eb,
                                else_args: ea,
                                ..
                            }
                            | Term::CmpBranch {
                                then_bb: tb,
                                then_args: ta,
                                else_bb: eb,
                                else_args: ea,
                                ..
                            } => {
                                if tb == bi_id {
                                    targets.push((true, ta));
                                }
                                if eb == bi_id {
                                    targets.push((false, ea));
                                }
                            }
                            _ => {}
                        }
                        for (is_then, old_r) in targets {
                            let mut new_args: Vec<Val> = ir.pool_slice(old_r).to_vec();
                            let mut ob_insts: Vec<Inst> = Vec::new();
                            for &(k0, k1, _, _, _) in &packed_specs {
                                let i0 = new_args[k0];
                                let i1 = new_args[k1];
                                let init_v = if let (Some(b0), Some(b1)) = (
                                    const_f64.get(i0.0 as usize).copied().flatten(),
                                    const_f64.get(i1.0 as usize).copied().flatten(),
                                ) {
                                    let mut bytes = [0u8; 16];
                                    bytes[0..8].copy_from_slice(&b0.to_le_bytes());
                                    bytes[8..16].copy_from_slice(&b1.to_le_bytes());
                                    let cidx = intern_v128_const(ir, bytes);
                                    let v = ir.push_val(Ty::V128);
                                    def_block.push(ob as u32);
                                    const_f64.push(None);
                                    ob_insts.push(Inst {
                                        res: Some(v),
                                        op: Op::ConstV128(cidx),
                                    });
                                    v
                                } else if i0 == i1 {
                                    let v = ir.push_val(Ty::V128);
                                    def_block.push(ob as u32);
                                    const_f64.push(None);
                                    ob_insts.push(Inst {
                                        res: Some(v),
                                        op: Op::V128Splat {
                                            kind: SimdSplatKind::F64x2,
                                            val: i0,
                                        },
                                    });
                                    v
                                } else {
                                    let zidx = intern_v128_const(ir, [0u8; 16]);
                                    let z = ir.push_val(Ty::V128);
                                    let t = ir.push_val(Ty::V128);
                                    let v = ir.push_val(Ty::V128);
                                    def_block.extend_from_slice(&[ob as u32; 3]);
                                    const_f64.extend_from_slice(&[None; 3]);
                                    ob_insts.push(Inst {
                                        res: Some(z),
                                        op: Op::ConstV128(zidx),
                                    });
                                    ob_insts.push(Inst {
                                        res: Some(t),
                                        op: Op::V128ReplaceLane {
                                            kind: SimdLaneKind::F64x2,
                                            v: z,
                                            x: i0,
                                            lane: 0,
                                        },
                                    });
                                    ob_insts.push(Inst {
                                        res: Some(v),
                                        op: Op::V128ReplaceLane {
                                            kind: SimdLaneKind::F64x2,
                                            v: t,
                                            x: i1,
                                            lane: 1,
                                        },
                                    });
                                    v
                                };
                                new_args.push(init_v);
                            }
                            if let Ok(nr) = ir.push_pool(&new_args) {
                                edge_updates.push((ob, is_then, nr, ob_insts));
                            } else {
                                edges_ok = false;
                                break;
                            }
                        }
                        if !edges_ok {
                            break;
                        }
                    }

                    let rew_else_range_opt = if exit_insts.is_empty() {
                        Some(ValRange::EMPTY)
                    } else {
                        let rewritten_else: Vec<Val> = else_snap
                            .iter()
                            .map(|&v| exit_subst.get(&v).copied().unwrap_or(v))
                            .collect();
                        ir.push_pool(&rewritten_else).ok()
                    };

                    if edges_ok
                        && let Some(rew_else_range) = rew_else_range_opt
                        && let Ok(new_then_range) = ir.push_pool(&new_then)
                    {
                        for &(_, _, p_vec, next_vec, d_vec) in &packed_specs {
                            ir.blocks[bi].params.push(p_vec);
                            ir.blocks[bi].insts.push(Inst {
                                res: Some(next_vec),
                                op: Op::V128Bin {
                                    op: 0xfdf0,
                                    a: p_vec,
                                    b: d_vec,
                                },
                            });
                        }
                        for (ob, is_then, nr, ob_insts) in edge_updates {
                            ir.blocks[ob].insts.extend(ob_insts);
                            match &mut ir.blocks[ob].term {
                                Term::Jump { args, .. } => *args = nr,
                                Term::BranchIf {
                                    then_args: ta,
                                    else_args: ea,
                                    ..
                                }
                                | Term::CmpBranch {
                                    then_args: ta,
                                    else_args: ea,
                                    ..
                                } => {
                                    if is_then {
                                        *ta = nr;
                                    } else {
                                        *ea = nr;
                                    }
                                }
                                _ => {}
                            }
                        }
                        if exit_insts.is_empty() {
                            ir.blocks[bi].term = Term::CmpBranch {
                                kind,
                                a,
                                b,
                                then_bb,
                                then_args: new_then_range,
                                else_bb,
                                else_args,
                            };
                        } else {
                            let tramp_id = BlockId(ir.blocks.len() as u32);
                            changed_cfg = true;
                            ir.blocks.push(Block {
                                params: Vec::new(),
                                insts: exit_insts,
                                term: Term::Jump {
                                    target: else_bb,
                                    args: rew_else_range,
                                },
                                is_loop_header: false,
                                preds: 1,
                            });
                            ir.blocks[bi].term = Term::CmpBranch {
                                kind,
                                a,
                                b,
                                then_bb,
                                then_args: new_then_range,
                                else_bb: tramp_id,
                                else_args: ValRange::EMPTY,
                            };
                        }
                    }
                }
            }
        }

        // Phase 4: Combine adjacent checked `F64` store pairs into `Store(V128)`.
        {
            let insts = &ir.blocks[bi].insts;
            let mut pos_in_bb: HashMap<Val, usize> = fx_map_cap(insts.len());
            for (idx, inst) in insts.iter().enumerate() {
                if let Some(r) = inst.res {
                    pos_in_bb.insert(r, idx);
                }
            }
            let mut store_pairs: Vec<(usize, usize, Val, Val, u64)> = Vec::new();
            let mut used = vec![false; insts.len()];
            let mut i = 0usize;
            while i < insts.len() {
                if !used[i]
                    && let Op::Store {
                        kind: StoreKind::F64,
                        addr: a0,
                        val: v0,
                        offset: off0,
                        checked: true,
                    } = insts[i].op
                {
                    // Find the next linear-memory/side-effect op; pair if it's an adjacent F64 store.
                    let mut j = i + 1;
                    while j < insts.len() {
                        if let Op::Store {
                            kind: StoreKind::F64,
                            addr: a1,
                            val: v1,
                            offset: off1,
                            checked: true,
                        } = insts[j].op
                        {
                            if !used[j] && a0 == a1 {
                                let pair = if off0.checked_add(8) == Some(off1)
                                    && off0.checked_add(16).is_some()
                                {
                                    pair_of.get(&(v0, v1)).copied().map(|vv| (vv, off0))
                                } else if off1.checked_add(8) == Some(off0)
                                    && off1.checked_add(16).is_some()
                                {
                                    pair_of.get(&(v1, v0)).copied().map(|vv| (vv, off1))
                                } else {
                                    None
                                };
                                if let Some((vec_v, off_lo)) = pair
                                    && pos_in_bb.get(&vec_v).copied().is_none_or(|p| p < j)
                                {
                                    used[i] = true;
                                    used[j] = true;
                                    store_pairs.push((i, j, a0, vec_v, off_lo));
                                }
                            }
                            break;
                        }
                        if let Op::Load {
                            kind: lk,
                            addr: la,
                            offset: loff,
                            checked: true,
                        } = insts[j].op
                        {
                            let lsz = lk.bytes();
                            let disj = la == a0
                                && (off0.checked_add(8).is_some_and(|e| e <= loff)
                                    || loff.checked_add(lsz).is_some_and(|e| e <= off0));
                            if disj {
                                j += 1;
                                continue;
                            }
                            break;
                        }
                        if op_touches_linear_mem(&insts[j].op) || insts[j].op.has_side_effect() {
                            break;
                        }
                        j += 1;
                    }
                }
                i += 1;
            }
            if !store_pairs.is_empty() {
                let mut del_s: HashSet<usize> = fx_set();
                let mut rep_s: HashMap<usize, Inst> = fx_map_cap(store_pairs.len());
                for (s0, s1, addr, vec_v, off_lo) in store_pairs {
                    del_s.insert(s0);
                    rep_s.insert(
                        s1,
                        Inst {
                            res: None,
                            op: Op::Store {
                                kind: StoreKind::V128,
                                addr,
                                val: vec_v,
                                offset: off_lo,
                                checked: true,
                            },
                        },
                    );
                }
                let old = std::mem::take(&mut ir.blocks[bi].insts);
                let mut rebuilt = Vec::with_capacity(old.len());
                for (idx, inst) in old.into_iter().enumerate() {
                    if del_s.contains(&idx) {
                        continue;
                    }
                    if let Some(rep) = rep_s.remove(&idx) {
                        rebuilt.push(rep);
                    } else {
                        rebuilt.push(inst);
                    }
                }
                ir.blocks[bi].insts = rebuilt;
            }
        }
    }

    PassResult {
        changed_ir: changed_any,
        changed_cfg,
    }
}

/// Bring two independent f64x2.sqrt operations together before assigning registers.
/// Only the second root and its immediately preceding pure lane inputs move.
pub(in super::super) fn schedule_paired_roots(ir: &mut IrFunc) {
    for bb in &mut ir.blocks {
        let insts = &mut bb.insts;
        let mut first = 0;
        while first < insts.len() {
            if !matches!(insts[first].op, Op::V128Un { op: 0xfdef, .. }) {
                first += 1;
                continue;
            }
            let end = (first + 16).min(insts.len());
            let Some(offset) = insts[first + 1..end]
                .iter()
                .position(|i| matches!(i.op, Op::V128Un { op: 0xfdef, .. }))
            else {
                first += 1;
                continue;
            };
            let second = first + 1 + offset;
            let mut start = second;
            while start > first + 1
                && matches!(
                    insts[start - 1].op,
                    Op::ConstF64(_)
                        | Op::ConstV128(_)
                        | Op::F64Bin(..)
                        | Op::F64Un(..)
                        | Op::V128Splat { .. }
                        | Op::V128ReplaceLane { .. }
                )
            {
                start -= 1;
            }
            // Calls can define multiple results outside Inst::res. Cross only ordinary
            // register operations with a single explicit SSA definition.
            if !insts[first + 1..start].iter().all(|i| {
                matches!(
                    i.op,
                    Op::V128Bin { .. }
                        | Op::V128Un { .. }
                        | Op::V128ExtractLane { .. }
                        | Op::V128Splat { .. }
                        | Op::V128ReplaceLane { .. }
                )
            }) {
                first += 1;
                continue;
            }
            let mut independent = true;
            for ins in &insts[start..=second] {
                ins.op.for_each_use(&ir.val_pool, |v| {
                    independent &= !insts[first..start].iter().any(|p| p.res == Some(v));
                });
            }
            if independent {
                insts[first..=second].rotate_right(second + 1 - start);
                first += second + 2 - start;
            } else {
                first += 1;
            }
        }
    }
}

/// Fuses adjacent checked 128-bit `f64x2` `Store(V128)` pairs fed by identical single-use
/// `V128Bin` (`f64x2.add/sub/mul/div`) over adjacent checked `Load(V128)` inputs (or a
/// broadcast scalar `f64`) into a single 256-bit `Op::F64x4BinMem` (lowered to AVX2 `ymm`
/// `vmovupd` + `vaddpd/vsubpd/vmulpd/vdivpd` + `vmovupd`, or 2×128-bit SSE2/NEON).
/// Preserves exact IEEE-754 semantics and aliasing safety (all reads strictly precede writes,
/// and any interleaved load between the two stores is only moved if proven disjoint on the
/// same base pointer).
pub(super) fn slp_fuse_f64x4(ir: &mut IrFunc) -> bool {
    let mut candidate_blocks: Vec<usize> = Vec::new();
    for (bi, bb) in ir.blocks.iter().enumerate() {
        let mut v128_stores = 0usize;
        for inst in &bb.insts {
            if matches!(
                inst.op,
                Op::Store {
                    kind: StoreKind::V128,
                    checked: true,
                    ..
                }
            ) {
                v128_stores += 1;
                if v128_stores >= 2 {
                    candidate_blocks.push(bi);
                    break;
                }
            }
        }
    }
    if candidate_blocks.is_empty() {
        return false;
    }

    // Collect global use counts and global splat/constant-splat definitions once.
    let mut use_count: Vec<u32> = vec![0u32; ir.val_tys.len()];
    let mut splat_val_of: HashMap<Val, Val> = fx_map();
    let mut const_splat_bits: HashMap<Val, u64> = fx_map();
    for bb in &ir.blocks {
        for inst in &bb.insts {
            inst.op.for_each_use(&ir.val_pool, |v| {
                let idx = v.0 as usize;
                if idx < use_count.len() {
                    use_count[idx] = use_count[idx].saturating_add(1);
                }
            });
            if let Some(r) = inst.res {
                match inst.op {
                    Op::V128Splat {
                        kind: SimdSplatKind::F64x2,
                        val,
                    } => {
                        splat_val_of.insert(r, val);
                    }
                    Op::ConstV128(cidx) => {
                        let bytes = ir.v128_consts[cidx as usize];
                        if bytes[0..8] == bytes[8..16] {
                            const_splat_bits
                                .insert(r, u64::from_le_bytes(bytes[0..8].try_into().unwrap()));
                        }
                    }
                    _ => {}
                }
            }
        }
        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
            let idx = v.0 as usize;
            if idx < use_count.len() {
                use_count[idx] = use_count[idx].saturating_add(1);
            }
        });
    }

    let op_writes_or_traps = |op: &Op| -> bool {
        !matches!(op, Op::Load { checked: true, .. })
            && (op_touches_linear_mem(op) || op.has_side_effect())
    };
    let fits_f64x4_off = |off: u64| -> bool {
        off.checked_add(32)
            .is_some_and(|e| i32::try_from(e).is_ok())
    };
    let ranges_disjoint_16 = |o0: u64, o1: u64| -> bool {
        o0.checked_add(16).is_some_and(|e0| e0 <= o1)
            || o1.checked_add(16).is_some_and(|e1| e1 <= o0)
    };

    let mut changed_any = false;
    for bi in candidate_blocks {
        let insts = &ir.blocks[bi].insts;
        let mut def_idx: HashMap<Val, usize> = fx_map_cap(insts.len());
        for (idx, inst) in insts.iter().enumerate() {
            if let Some(r) = inst.res {
                def_idx.insert(r, idx);
            }
        }
        let load_info = |v: Val| -> Option<(usize, Val, u64)> {
            let &idx = def_idx.get(&v)?;
            if let Op::Load {
                kind: LoadKind::V128,
                addr,
                offset,
                checked: true,
            } = insts[idx].op
            {
                Some((idx, addr, offset))
            } else {
                None
            }
        };
        let splat_src = |v0: Val, v1: Val| -> Option<Result<Val, u64>> {
            if let (Some(&s0), Some(&s1)) = (splat_val_of.get(&v0), splat_val_of.get(&v1))
                && s0 == s1
            {
                return Some(Ok(s0));
            }
            if let (Some(&b0), Some(&b1)) = (const_splat_bits.get(&v0), const_splat_bits.get(&v1))
                && b0 == b1
            {
                return Some(Err(b0));
            }
            None
        };

        struct FusePlan {
            s0: usize,
            s1: usize,
            fop: FloatBinOp,
            dst: Val,
            dst_off: u64,
            lhs: Val,
            lhs_off: u64,
            rhs: Result<(Val, u64), Result<Val, u64>>, // Ok((addr, off)) | Err(Ok(scalar_val) | Err(const_bits))
        }

        let mut plans: Vec<FusePlan> = Vec::new();
        let mut used = vec![false; insts.len()];

        for s0 in 0..insts.len() {
            if used[s0] {
                continue;
            }
            let Op::Store {
                kind: StoreKind::V128,
                addr: dst0,
                val: sv0,
                offset: off0,
                checked: true,
            } = insts[s0].op
            else {
                continue;
            };
            // Scan forward for a matching adjacent `Store(V128)` `s1` within the same write epoch.
            let mut s1_cand: Option<(usize, Val, u64)> = None;
            let mut k = s0 + 1;
            while k < insts.len() {
                if let Op::Store {
                    kind: StoreKind::V128,
                    addr: dst1,
                    val: sv1,
                    offset: off1,
                    checked: true,
                } = insts[k].op
                {
                    if !used[k]
                        && dst1 == dst0
                        && (off0.checked_add(16) == Some(off1)
                            || off1.checked_add(16) == Some(off0))
                    {
                        s1_cand = Some((k, sv1, off1));
                    }
                    break;
                }
                if op_writes_or_traps(&insts[k].op) {
                    break;
                }
                // Any non-Store load between `s0` and `s1` must be disjoint from `s0` on the same base!
                if let Op::Load {
                    kind: lk,
                    addr: la,
                    offset: loff,
                    checked: true,
                } = insts[k].op
                {
                    let lsz = lk.bytes();
                    let disj = la == dst0
                        && (off0.checked_add(16).is_some_and(|e0| e0 <= loff)
                            || loff.checked_add(lsz).is_some_and(|e1| e1 <= off0));
                    if !disj {
                        break;
                    }
                }
                k += 1;
            }
            let Some((s1, sv1, off1)) = s1_cand else {
                continue;
            };
            let (dst_off, v_lo, v_hi) = if off0.checked_add(16) == Some(off1) {
                (off0, sv0, sv1)
            } else {
                (off1, sv1, sv0)
            };
            if !fits_f64x4_off(dst_off) {
                continue;
            }
            if use_count[v_lo.0 as usize] != 1 || use_count[v_hi.0 as usize] != 1 {
                continue;
            }
            let (Some(&i_lo), Some(&i_hi)) = (def_idx.get(&v_lo), def_idx.get(&v_hi)) else {
                continue;
            };
            if i_lo >= s1 || i_hi >= s1 {
                continue;
            }
            let (
                Op::V128Bin {
                    op: bop0,
                    a: a0,
                    b: b0,
                },
                Op::V128Bin {
                    op: bop1,
                    a: a1,
                    b: b1,
                },
            ) = (insts[i_lo].op, insts[i_hi].op)
            else {
                continue;
            };
            if bop0 != bop1 {
                continue;
            }
            let fop = match bop0 {
                0xfdf0 => FloatBinOp::Add,
                0xfdf1 => FloatBinOp::Sub,
                0xfdf2 => FloatBinOp::Mul,
                0xfdf3 => FloatBinOp::Div,
                _ => continue,
            };
            let is_comm = matches!(fop, FloatBinOp::Add | FloatBinOp::Mul);

            // Helper: verify a pair of `Load(V128)` values are contiguous `(base, off)` & `(base, off+16)`
            // with no aliasing write between either load and `s1` (other than `s0`, already checked disjoint if `l > s0`).
            let check_load_pair = |x0: Val, x1: Val| -> Option<(Val, u64)> {
                let (idx0, addr0, lo0) = load_info(x0)?;
                let (idx1, addr1, lo1) = load_info(x1)?;
                if addr0 != addr1 || lo0.checked_add(16) != Some(lo1) || !fits_f64x4_off(lo0) {
                    return None;
                }
                let earliest = idx0.min(idx1);
                if idx0 >= s1 || idx1 >= s1 {
                    return None;
                }
                for (m, mid_inst) in insts.iter().enumerate().take(s1).skip(earliest + 1) {
                    if m == s0 {
                        // If a load happens AFTER `s0`, `s0` must not alias that load;
                        // if a load happens BEFORE `s0`, `s0` moves DOWN to `s1` so `s0` is still after it —
                        // wait: `F64x4BinMem` executes at `s1`, so ANY load strictly BEFORE `s0` is re-read at `s1`!
                        // Since `s0` is deleted (not executed before `s1`), `s0` does NOT modify memory before `s1`!
                        // And if a load is AFTER `s0`, we already verified `s0` is disjoint from that load!
                        if (idx0 > s0 && !(addr0 == dst0 && ranges_disjoint_16(off0, lo0)))
                            || (idx1 > s0 && !(addr1 == dst0 && ranges_disjoint_16(off0, lo1)))
                        {
                            return None;
                        }
                        continue;
                    }
                    if op_writes_or_traps(&mid_inst.op) {
                        return None;
                    }
                }
                Some((addr0, lo0))
            };

            let matched = if let Some((l_addr, l_off)) = check_load_pair(a0, a1) {
                if let Some((r_addr, r_off)) = check_load_pair(b0, b1) {
                    Some((l_addr, l_off, Ok((r_addr, r_off))))
                } else {
                    splat_src(b0, b1).map(|sp| (l_addr, l_off, Err(sp)))
                }
            } else if is_comm && let Some((l_addr, l_off)) = check_load_pair(b0, b1) {
                splat_src(a0, a1).map(|sp| (l_addr, l_off, Err(sp)))
            } else {
                None
            };

            if let Some((lhs, lhs_off, rhs)) = matched {
                // Make sure emitting an extra ConstF64 (if constant splat) respects IR value budget.
                if matches!(rhs, Err(Err(_)))
                    && ir.val_tys.len() + plans.len() + 1 > MAX_IR_VALS_PER_FN
                {
                    continue;
                }
                used[s0] = true;
                used[s1] = true;
                plans.push(FusePlan {
                    s0,
                    s1,
                    fop,
                    dst: dst0,
                    dst_off,
                    lhs,
                    lhs_off,
                    rhs,
                });
            }
        }

        if !plans.is_empty() {
            let mut del_s: HashSet<usize> = fx_set();
            let mut rep_s: HashMap<usize, Vec<Inst>> = fx_map_cap(plans.len());
            for p in plans {
                del_s.insert(p.s0);
                let mut seq = Vec::with_capacity(2);
                let (rhs_v, rhs_off, rhs_is_splat) = match p.rhs {
                    Ok((ra, ro)) => (ra, ro, false),
                    Err(Ok(sv)) => (sv, 0, true),
                    Err(Err(bits)) => {
                        let cv = ir.push_val(Ty::F64);
                        seq.push(Inst {
                            res: Some(cv),
                            op: Op::ConstF64(bits),
                        });
                        (cv, 0, true)
                    }
                };
                seq.push(Inst {
                    res: None,
                    op: Op::F64x4BinMem {
                        op: p.fop,
                        dst: p.dst,
                        dst_off: p.dst_off,
                        lhs: p.lhs,
                        lhs_off: p.lhs_off,
                        rhs: rhs_v,
                        rhs_off,
                        rhs_is_splat,
                    },
                });
                rep_s.insert(p.s1, seq);
            }
            let old = std::mem::take(&mut ir.blocks[bi].insts);
            let mut rebuilt = Vec::with_capacity(old.len());
            for (idx, inst) in old.into_iter().enumerate() {
                if del_s.contains(&idx) {
                    continue;
                }
                if let Some(seq) = rep_s.remove(&idx) {
                    rebuilt.extend(seq);
                } else {
                    rebuilt.push(inst);
                }
            }
            ir.blocks[bi].insts = rebuilt;
            changed_any = true;
        }
    }

    changed_any
}

/// Widens contiguous 4× (`64 B` -> AVX-512 `ZMM` / 2×AVX2 `YMM`) or 2× (`32 B` -> `YMM`)
/// unrolled `v128` elementwise load→compute→store chains into a single `Op::SlpWideChain`.
///
/// Supports `f32x4`/`f64x2` add/sub/mul/div/relaxed_madd/relaxed_nmadd/NaN-canonicalize,
/// `i32x4` add/sub/mul, `i64x2` add/sub, and `v128` bitwise and/or/xor, compiled into a
/// 2-slot micro-program (`SCRATCH_FP1`/`SCRATCH_FP2`) with memory-operand folding.
///
/// Aliasing & trap-order soundness:
/// - Only fuses already-checked `Load(V128, checked: true)` and `Store(V128, checked: true)`.
/// - Rejects any group with unrelated memory/side-effecting ops interleaved between `s_first`
///   and `s_last`, or any statically partial-overlapping `(dst, load)` on the same base.
/// - For interleaved chunk-sequential chains (ascending or descending), emits a runtime
///   overlap guard (`0 < |dst_eff - load_eff| < 16*chunks`) on non-identical bases that falls
///   back to exact original-order 128-bit execution.
/// - For all-loads-before-all-stores chains with non-identical bases, only fuses `chunks == 2`
///   without FMA (buffered so both chunks compute before either stores on 128-bit backends).
pub(super) fn slp_fuse_v128_wide(ir: &mut IrFunc) -> bool {
    const MAX_WIDE_DEPTH: usize = 8;
    const MAX_WIDE_LOADS: usize = 6;
    const MAX_WIDE_BCASTS: usize = 6;

    let mut candidate_blocks: Vec<usize> = Vec::new();
    for (bi, bb) in ir.blocks.iter().enumerate() {
        let mut v128_stores = 0usize;
        for inst in &bb.insts {
            if matches!(
                inst.op,
                Op::Store {
                    kind: StoreKind::V128,
                    checked: true,
                    ..
                }
            ) {
                v128_stores += 1;
                if v128_stores >= 2 {
                    candidate_blocks.push(bi);
                    break;
                }
            }
        }
    }
    if candidate_blocks.is_empty() {
        return false;
    }

    let mut use_count: Vec<u32> = vec![0u32; ir.val_tys.len()];
    for bb in &ir.blocks {
        for inst in &bb.insts {
            inst.op.for_each_use(&ir.val_pool, |v| {
                let idx = v.0 as usize;
                if idx < use_count.len() {
                    use_count[idx] = use_count[idx].saturating_add(1);
                }
            });
        }
        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
            let idx = v.0 as usize;
            if idx < use_count.len() {
                use_count[idx] = use_count[idx].saturating_add(1);
            }
        });
    }

    let map_bin_op = |op: u16| -> Option<WideStepOp> {
        match op {
            0xfde4 => Some(WideStepOp::F32Add),
            0xfde5 => Some(WideStepOp::F32Sub),
            0xfde6 => Some(WideStepOp::F32Mul),
            0xfde7 => Some(WideStepOp::F32Div),
            0xfdf0 => Some(WideStepOp::F64Add),
            0xfdf1 => Some(WideStepOp::F64Sub),
            0xfdf2 => Some(WideStepOp::F64Mul),
            0xfdf3 => Some(WideStepOp::F64Div),
            0xfdae => Some(WideStepOp::I32Add),
            0xfdb1 => Some(WideStepOp::I32Sub),
            0xfdb5 => Some(WideStepOp::I32Mul),
            0xfdce => Some(WideStepOp::I64Add),
            0xfdd1 => Some(WideStepOp::I64Sub),
            0xfd4e => Some(WideStepOp::VAnd),
            0xfd50 => Some(WideStepOp::VOr),
            0xfd51 => Some(WideStepOp::VXor),
            _ => None,
        }
    };
    let map_fma_op = |op: u16| -> Option<WideStepOp> {
        match op {
            0xfa05 => Some(WideStepOp::F32Madd),
            0xfa06 => Some(WideStepOp::F32Nmadd),
            0xfa07 => Some(WideStepOp::F64Madd),
            0xfa08 => Some(WideStepOp::F64Nmadd),
            _ => None,
        }
    };

    enum WideExpr {
        Load {
            addr: Val,
            base_off: u32,
            inst_idxs: [usize; 4],
        },
        Broadcast(Val),
        Bin {
            op: WideStepOp,
            lhs: Box<WideExpr>,
            rhs: Box<WideExpr>,
        },
        Fma {
            op: WideStepOp,
            a: Box<WideExpr>,
            b: Box<WideExpr>,
            c: Box<WideExpr>,
        },
        CanonNan {
            op: WideStepOp,
            x: Box<WideExpr>,
            qnan: Val,
        },
    }

    fn expr_regs(e: &WideExpr) -> usize {
        match e {
            WideExpr::Load { .. } | WideExpr::Broadcast(_) => 1,
            WideExpr::CanonNan { x, .. } => expr_regs(x).max(2),
            WideExpr::Bin { op, lhs, rhs } => {
                if matches!(rhs.as_ref(), WideExpr::Load { .. }) && op.supports_mem_rhs() {
                    expr_regs(lhs)
                } else if op.is_commutative()
                    && matches!(lhs.as_ref(), WideExpr::Load { .. })
                    && op.supports_mem_rhs()
                {
                    expr_regs(rhs)
                } else {
                    let rl = expr_regs(lhs);
                    let rr = expr_regs(rhs);
                    if rl == rr { rl + 1 } else { rl.max(rr) }
                }
            }
            WideExpr::Fma { a, b, c, .. } => {
                let try_fold = |other: &WideExpr, acc: &WideExpr| -> Option<usize> {
                    let ro = expr_regs(other);
                    let rc = expr_regs(acc);
                    if ro <= 1 && rc <= 2 {
                        Some(rc.max(2))
                    } else {
                        None
                    }
                };
                if matches!(b.as_ref(), WideExpr::Load { .. })
                    && let Some(r) = try_fold(a, c)
                {
                    return r;
                }
                if matches!(a.as_ref(), WideExpr::Load { .. })
                    && let Some(r) = try_fold(b, c)
                {
                    return r;
                }
                3
            }
        }
    }

    fn collect_expr_meta(
        e: &WideExpr,
        chunks: usize,
        loads: &mut Vec<(Val, u32, [usize; 4])>,
        bcasts: &mut Vec<Val>,
        has_compute: &mut bool,
        uses_fma: &mut bool,
        uses_canon_nan: &mut bool,
    ) -> bool {
        match e {
            WideExpr::Load {
                addr,
                base_off,
                inst_idxs,
            } => {
                if !loads.iter().any(|&(a, o, idxs)| {
                    a == *addr && o == *base_off && idxs[..chunks] == inst_idxs[..chunks]
                }) {
                    if loads.len() >= MAX_WIDE_LOADS {
                        return false;
                    }
                    loads.push((*addr, *base_off, *inst_idxs));
                }
                true
            }
            WideExpr::Broadcast(v) => {
                if !bcasts.contains(v) {
                    if bcasts.len() >= MAX_WIDE_BCASTS {
                        return false;
                    }
                    bcasts.push(*v);
                }
                true
            }
            WideExpr::Bin { lhs, rhs, .. } => {
                *has_compute = true;
                collect_expr_meta(
                    lhs,
                    chunks,
                    loads,
                    bcasts,
                    has_compute,
                    uses_fma,
                    uses_canon_nan,
                ) && collect_expr_meta(
                    rhs,
                    chunks,
                    loads,
                    bcasts,
                    has_compute,
                    uses_fma,
                    uses_canon_nan,
                )
            }
            WideExpr::Fma { a, b, c, .. } => {
                *has_compute = true;
                *uses_fma = true;
                collect_expr_meta(
                    a,
                    chunks,
                    loads,
                    bcasts,
                    has_compute,
                    uses_fma,
                    uses_canon_nan,
                ) && collect_expr_meta(
                    b,
                    chunks,
                    loads,
                    bcasts,
                    has_compute,
                    uses_fma,
                    uses_canon_nan,
                ) && collect_expr_meta(
                    c,
                    chunks,
                    loads,
                    bcasts,
                    has_compute,
                    uses_fma,
                    uses_canon_nan,
                )
            }
            WideExpr::CanonNan { x, qnan, .. } => {
                *has_compute = true;
                *uses_canon_nan = true;
                if !bcasts.contains(qnan) {
                    if bcasts.len() >= MAX_WIDE_BCASTS {
                        return false;
                    }
                    bcasts.push(*qnan);
                }
                collect_expr_meta(
                    x,
                    chunks,
                    loads,
                    bcasts,
                    has_compute,
                    uses_fma,
                    uses_canon_nan,
                )
            }
        }
    }

    fn compile_expr(
        e: &WideExpr,
        dst_slot: u8,
        chunks: usize,
        loads: &[(Val, u32, [usize; 4])],
        bcasts: &[Val],
        steps: &mut Vec<WideStep>,
    ) -> bool {
        let find_load = |addr: Val, base_off: u32, inst_idxs: &[usize; 4]| -> u8 {
            loads
                .iter()
                .position(|&(a, o, idxs)| {
                    a == addr && o == base_off && idxs[..chunks] == inst_idxs[..chunks]
                })
                .unwrap() as u8
        };
        let find_bcast = |v: Val| -> u8 { bcasts.iter().position(|&b| b == v).unwrap() as u8 };

        match e {
            WideExpr::Load {
                addr,
                base_off,
                inst_idxs,
            } => {
                steps.push(WideStep::Load {
                    dst_slot,
                    load_idx: find_load(*addr, *base_off, inst_idxs),
                    offset: *base_off,
                });
                true
            }
            WideExpr::Broadcast(v) => {
                steps.push(WideStep::Broadcast {
                    dst_slot,
                    bcast_idx: find_bcast(*v),
                });
                true
            }
            WideExpr::CanonNan { op, x, qnan } => {
                if expr_regs(x) > 2 {
                    return false;
                }
                if !compile_expr(x, dst_slot, chunks, loads, bcasts, steps) {
                    return false;
                }
                let other = 1 - dst_slot;
                steps.push(WideStep::Broadcast {
                    dst_slot: other,
                    bcast_idx: find_bcast(*qnan),
                });
                steps.push(WideStep::Bin {
                    op: *op,
                    dst_slot,
                    lhs_slot: dst_slot,
                    rhs_slot: other,
                });
                true
            }
            WideExpr::Bin { op, lhs, rhs } => {
                if let WideExpr::Load {
                    addr,
                    base_off,
                    inst_idxs,
                } = rhs.as_ref()
                    && op.supports_mem_rhs()
                {
                    if !compile_expr(lhs, dst_slot, chunks, loads, bcasts, steps) {
                        return false;
                    }
                    steps.push(WideStep::BinMem {
                        op: *op,
                        dst_slot,
                        lhs_slot: dst_slot,
                        load_idx: find_load(*addr, *base_off, inst_idxs),
                        offset: *base_off,
                    });
                    return true;
                }
                if op.is_commutative()
                    && let WideExpr::Load {
                        addr,
                        base_off,
                        inst_idxs,
                    } = lhs.as_ref()
                    && op.supports_mem_rhs()
                {
                    if !compile_expr(rhs, dst_slot, chunks, loads, bcasts, steps) {
                        return false;
                    }
                    steps.push(WideStep::BinMem {
                        op: *op,
                        dst_slot,
                        lhs_slot: dst_slot,
                        load_idx: find_load(*addr, *base_off, inst_idxs),
                        offset: *base_off,
                    });
                    return true;
                }
                let rl = expr_regs(lhs);
                let rr = expr_regs(rhs);
                let other = 1 - dst_slot;
                if rl <= 2 && rr <= 1 {
                    if !compile_expr(lhs, dst_slot, chunks, loads, bcasts, steps) {
                        return false;
                    }
                    if !compile_expr(rhs, other, chunks, loads, bcasts, steps) {
                        return false;
                    }
                    steps.push(WideStep::Bin {
                        op: *op,
                        dst_slot,
                        lhs_slot: dst_slot,
                        rhs_slot: other,
                    });
                    true
                } else if rr <= 2 && rl <= 1 {
                    if !compile_expr(rhs, other, chunks, loads, bcasts, steps) {
                        return false;
                    }
                    if !compile_expr(lhs, dst_slot, chunks, loads, bcasts, steps) {
                        return false;
                    }
                    steps.push(WideStep::Bin {
                        op: *op,
                        dst_slot,
                        lhs_slot: dst_slot,
                        rhs_slot: other,
                    });
                    true
                } else {
                    false
                }
            }
            WideExpr::Fma { op, a, b, c } => {
                let other = 1 - dst_slot;
                let (mul_other, load_node) = if let WideExpr::Load {
                    addr,
                    base_off,
                    inst_idxs,
                } = b.as_ref()
                {
                    (a.as_ref(), (*addr, *base_off, *inst_idxs))
                } else if let WideExpr::Load {
                    addr,
                    base_off,
                    inst_idxs,
                } = a.as_ref()
                {
                    (b.as_ref(), (*addr, *base_off, *inst_idxs))
                } else {
                    return false;
                };
                if expr_regs(c) > 2 || expr_regs(mul_other) > 1 {
                    return false;
                }
                if !compile_expr(c, dst_slot, chunks, loads, bcasts, steps) {
                    return false;
                }
                if !compile_expr(mul_other, other, chunks, loads, bcasts, steps) {
                    return false;
                }
                steps.push(WideStep::TerMem {
                    op: *op,
                    acc_slot: dst_slot,
                    a_slot: other,
                    load_idx: find_load(load_node.0, load_node.1, &load_node.2),
                    offset: load_node.1,
                });
                true
            }
        }
    }

    let mut changed_any = false;
    for bi in candidate_blocks {
        let insts = &ir.blocks[bi].insts;
        let mut def_idx: HashMap<Val, usize> = fx_map_cap(insts.len());
        for (idx, inst) in insts.iter().enumerate() {
            if let Some(r) = inst.res {
                def_idx.insert(r, idx);
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn match_tree(
            vals: &[Val],
            depth: usize,
            s_last: usize,
            insts: &[Inst],
            def_idx: &HashMap<Val, usize>,
            use_count: &[u32],
            map_bin_op: &dyn Fn(u16) -> Option<WideStepOp>,
            map_fma_op: &dyn Fn(u16) -> Option<WideStepOp>,
            expected_uses: u32,
        ) -> Option<WideExpr> {
            let k = vals.len();
            if depth > MAX_WIDE_DEPTH {
                return None;
            }
            // Shared loop-invariant / block-dominating V128 broadcast value.
            if vals.iter().all(|&v| v == vals[0]) {
                let v = vals[0];
                if let Some(&di) = def_idx.get(&v)
                    && di >= s_last
                {
                    return None;
                }
                return Some(WideExpr::Broadcast(v));
            }
            // Every chunk must be a distinct local definition in this block with exact expected use count.
            let mut idxs = [0usize; 4];
            for (c, &v) in vals.iter().enumerate() {
                if use_count[v.0 as usize] != expected_uses {
                    return None;
                }
                let &di = def_idx.get(&v)?;
                if di >= s_last {
                    return None;
                }
                idxs[c] = di;
            }
            // Verify all chunk instruction indices are distinct.
            for i in 0..k {
                for j in (i + 1)..k {
                    if idxs[i] == idxs[j] {
                        return None;
                    }
                }
            }

            // 1. Contiguous checked `Load(V128)`.
            if let Op::Load {
                kind: LoadKind::V128,
                addr: a0,
                offset: o0,
                checked: true,
            } = insts[idxs[0]].op
            {
                let width = (k as u64) * 16;
                if o0
                    .checked_add(width)
                    .is_some_and(|e| i32::try_from(e).is_ok())
                {
                    let mut ok = true;
                    for c in 1..k {
                        if !matches!(
                            insts[idxs[c]].op,
                            Op::Load {
                                kind: LoadKind::V128,
                                addr,
                                offset,
                                checked: true,
                            } if addr == a0 && offset == o0 + (c as u64) * 16
                        ) {
                            ok = false;
                            break;
                        }
                    }
                    if ok {
                        return Some(WideExpr::Load {
                            addr: a0,
                            base_off: o0 as u32,
                            inst_idxs: idxs,
                        });
                    }
                }
                return None;
            }

            // 2. Binary elementwise `V128Bin`.
            if let Op::V128Bin { op: op0, .. } = insts[idxs[0]].op
                && let Some(wop) = map_bin_op(op0)
            {
                let mut lhs_v = [Val(0); 4];
                let mut rhs_v = [Val(0); 4];
                for c in 0..k {
                    let Op::V128Bin { op, a, b } = insts[idxs[c]].op else {
                        return None;
                    };
                    if op != op0 {
                        return None;
                    }
                    lhs_v[c] = a;
                    rhs_v[c] = b;
                }
                let lhs = match_tree(
                    &lhs_v[..k],
                    depth + 1,
                    s_last,
                    insts,
                    def_idx,
                    use_count,
                    map_bin_op,
                    map_fma_op,
                    1,
                )?;
                let rhs = match_tree(
                    &rhs_v[..k],
                    depth + 1,
                    s_last,
                    insts,
                    def_idx,
                    use_count,
                    map_bin_op,
                    map_fma_op,
                    1,
                )?;
                return Some(WideExpr::Bin {
                    op: wop,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                });
            }

            // 3. Relaxed FMA `V128Ternary(0xfa05..=0xfa08)`.
            if let Op::V128Ternary { op: op0, .. } = insts[idxs[0]].op
                && let Some(wop) = map_fma_op(op0)
            {
                let mut av = [Val(0); 4];
                let mut bv = [Val(0); 4];
                let mut cv = [Val(0); 4];
                for c in 0..k {
                    let Op::V128Ternary { op, a, b, c: cc } = insts[idxs[c]].op else {
                        return None;
                    };
                    if op != op0 {
                        return None;
                    }
                    av[c] = a;
                    bv[c] = b;
                    cv[c] = cc;
                }
                let a = match_tree(
                    &av[..k],
                    depth + 1,
                    s_last,
                    insts,
                    def_idx,
                    use_count,
                    map_bin_op,
                    map_fma_op,
                    1,
                )?;
                let b = match_tree(
                    &bv[..k],
                    depth + 1,
                    s_last,
                    insts,
                    def_idx,
                    use_count,
                    map_bin_op,
                    map_fma_op,
                    1,
                )?;
                let c = match_tree(
                    &cv[..k],
                    depth + 1,
                    s_last,
                    insts,
                    def_idx,
                    use_count,
                    map_bin_op,
                    map_fma_op,
                    1,
                )?;
                return Some(WideExpr::Fma {
                    op: wop,
                    a: Box::new(a),
                    b: Box::new(b),
                    c: Box::new(c),
                });
            }

            // 4. NaN canonicalization `v128.bitselect(x, qnan, f32x4.eq/f64x2.eq(x, x))`.
            if let Op::V128Ternary {
                op: 0xfd52,
                b: qnan0,
                ..
            } = insts[idxs[0]].op
            {
                if let Some(&qdi) = def_idx.get(&qnan0)
                    && qdi >= s_last
                {
                    return None;
                }
                let mut xv = [Val(0); 4];
                let mut eq_op: Option<u16> = None;
                for c in 0..k {
                    let Op::V128Ternary {
                        op: 0xfd52,
                        a: x,
                        b: qnan,
                        c: mask,
                    } = insts[idxs[c]].op
                    else {
                        return None;
                    };
                    if qnan != qnan0 || use_count[mask.0 as usize] != 1 {
                        return None;
                    }
                    let &mi = def_idx.get(&mask)?;
                    if mi >= s_last {
                        return None;
                    }
                    let Op::V128Bin {
                        op: eop,
                        a: ea,
                        b: eb,
                    } = insts[mi].op
                    else {
                        return None;
                    };
                    if ea != x || eb != x || !matches!(eop, 0xfd41 | 0xfd47) {
                        return None;
                    }
                    match eq_op {
                        None => eq_op = Some(eop),
                        Some(prev) if prev == eop => {}
                        _ => return None,
                    }
                    xv[c] = x;
                }
                let canon_op = if eq_op == Some(0xfd47) {
                    WideStepOp::F64CanonNan
                } else {
                    WideStepOp::F32CanonNan
                };
                // `x` is used 3 times: twice in `eq(x, x)` and once in `bitselect(x, qnan, eq)`.
                let x_expr = match_tree(
                    &xv[..k],
                    depth + 1,
                    s_last,
                    insts,
                    def_idx,
                    use_count,
                    map_bin_op,
                    map_fma_op,
                    3,
                )?;
                return Some(WideExpr::CanonNan {
                    op: canon_op,
                    x: Box::new(x_expr),
                    qnan: qnan0,
                });
            }

            None
        }

        struct WidePlan {
            store_idxs: Vec<usize>,
            insert_at: usize,
            desc: WideChainDesc,
            args: Vec<Val>,
        }

        let mut plans: Vec<WidePlan> = Vec::new();
        let mut used = vec![false; insts.len()];

        for s0 in 0..insts.len() {
            if used[s0] {
                continue;
            }
            let Op::Store {
                kind: StoreKind::V128,
                addr: dst,
                val: sv0,
                offset: off0,
                checked: true,
            } = insts[s0].op
            else {
                continue;
            };

            // Collect up to 4 consecutive `Store(V128, checked: true)` to `dst` in the same write epoch.
            let mut chain: Vec<(usize, Val, u64)> = vec![(s0, sv0, off0)];
            let mut k = s0 + 1;
            while k < insts.len() && chain.len() < 4 {
                if let Op::Store {
                    kind: StoreKind::V128,
                    addr: d_k,
                    val: sv_k,
                    offset: off_k,
                    checked: true,
                } = insts[k].op
                {
                    if used[k] || d_k != dst {
                        break;
                    }
                    let prev_off = chain.last().unwrap().2;
                    let ok_dir = if chain.len() == 1 {
                        prev_off.checked_add(16) == Some(off_k)
                            || off_k.checked_add(16) == Some(prev_off)
                    } else {
                        let asc = chain[1].2 > chain[0].2;
                        if asc {
                            prev_off.checked_add(16) == Some(off_k)
                        } else {
                            off_k.checked_add(16) == Some(prev_off)
                        }
                    };
                    if !ok_dir {
                        break;
                    }
                    chain.push((k, sv_k, off_k));
                    k += 1;
                    continue;
                }
                if !matches!(insts[k].op, Op::Load { checked: true, .. })
                    && (op_touches_linear_mem(&insts[k].op) || insts[k].op.has_side_effect())
                {
                    break;
                }
                k += 1;
            }
            if chain.len() < 2 {
                continue;
            }

            // Try 4-chunk widening first (if available), then fall back to 2-chunk.
            let try_sizes: &[usize] = if chain.len() == 4 { &[4, 2] } else { &[2] };
            for &chunks in try_sizes {
                let sub = &chain[..chunks];
                let descending = sub[1].2 < sub[0].2;
                let dst_base_off_u64 = if descending {
                    sub[chunks - 1].2
                } else {
                    sub[0].2
                };
                let width = (chunks as u64) * 16;
                if dst_base_off_u64
                    .checked_add(width)
                    .is_none_or(|e| i32::try_from(e).is_err())
                {
                    continue;
                }
                let dst_off = dst_base_off_u64 as u32;
                let s_first = sub[0].0;
                let s_last = sub[chunks - 1].0;

                // Order store values in ascending chunk offset order (`0..chunks`).
                let mut roots = [Val(0); 4];
                for (j, &(_, sv, _)) in sub.iter().enumerate() {
                    let c = if descending { chunks - 1 - j } else { j };
                    roots[c] = sv;
                }

                let Some(expr) = match_tree(
                    &roots[..chunks],
                    0,
                    s_last,
                    insts,
                    &def_idx,
                    &use_count,
                    &map_bin_op,
                    &map_fma_op,
                    1,
                ) else {
                    continue;
                };
                if expr_regs(&expr) > 2 {
                    continue;
                }

                let mut loads: Vec<(Val, u32, [usize; 4])> = Vec::new();
                let mut bcasts: Vec<Val> = Vec::new();
                let mut has_compute = false;
                let mut uses_fma = false;
                let mut uses_canon_nan = false;
                if !collect_expr_meta(
                    &expr,
                    chunks,
                    &mut loads,
                    &mut bcasts,
                    &mut has_compute,
                    &mut uses_fma,
                    &mut uses_canon_nan,
                ) || loads.is_empty()
                {
                    continue;
                }

                // Collect every load inst index belonging to `expr` and check memory/ordering soundness.
                let mut expr_load_set: HashSet<usize> = fx_set();
                let mut earliest_load = s_last;
                let mut latest_load = 0usize;
                for &(_, _, idxs) in &loads {
                    for &li in &idxs[..chunks] {
                        expr_load_set.insert(li);
                        earliest_load = earliest_load.min(li);
                        latest_load = latest_load.max(li);
                    }
                }
                let store_set: HashSet<usize> = sub.iter().map(|&(si, _, _)| si).collect();

                // 1. No non-group memory op or side-effecting op between `earliest_load` and `s_last`.
                let mut mem_clean = true;
                for (m, mid_inst) in insts
                    .iter()
                    .enumerate()
                    .take(s_last)
                    .skip(earliest_load + 1)
                {
                    if store_set.contains(&m) || expr_load_set.contains(&m) {
                        continue;
                    }
                    // Between `earliest_load` and `s_first`: no write or trap may intervene.
                    // Between `s_first` and `s_last`: no write, trap, OR unrelated load may intervene
                    // (moving `s_0..s_{K-2}` down to `s_last` must not bypass an unrelated load!).
                    if m > s_first {
                        if op_touches_linear_mem(&mid_inst.op) || mid_inst.op.has_side_effect() {
                            mem_clean = false;
                            break;
                        }
                    } else if !matches!(mid_inst.op, Op::Load { checked: true, .. })
                        && (op_touches_linear_mem(&mid_inst.op) || mid_inst.op.has_side_effect())
                    {
                        mem_clean = false;
                        break;
                    }
                }
                if !mem_clean {
                    continue;
                }

                // 2. Check static same-base overlap & execution-order class (chunk-sequential vs all-before).
                let mut static_partial_overlap = false;
                let mut all_same_base_safe = true;
                for &(la, lo, _) in &loads {
                    if la == dst {
                        let lo64 = u64::from(lo);
                        let do64 = u64::from(dst_off);
                        let identical = lo64 == do64;
                        let disjoint = lo64 + width <= do64 || do64 + width <= lo64;
                        if !identical && !disjoint {
                            static_partial_overlap = true;
                            break;
                        }
                    } else {
                        all_same_base_safe = false;
                    }
                }
                if static_partial_overlap {
                    continue;
                }

                let all_loads_before_stores = latest_load < s_first;
                let chunk_sequential = !all_loads_before_stores
                    && loads.iter().all(|&(_, _, idxs)| {
                        (0..chunks).all(|j| {
                            let c = if descending { chunks - 1 - j } else { j };
                            let li = idxs[c];
                            if j == 0 {
                                li < sub[0].0
                            } else {
                                li > sub[j - 1].0 && li < sub[j].0
                            }
                        })
                    });

                let (need_overlap_check, buffer_all_loads) = if all_same_base_safe {
                    (false, false)
                } else if chunk_sequential {
                    (true, false)
                } else if all_loads_before_stores && chunks == 2 && !uses_fma {
                    (false, true)
                } else {
                    continue;
                };

                let mut steps: Vec<WideStep> = Vec::with_capacity(8);
                if !compile_expr(&expr, 0, chunks, &loads, &bcasts, &mut steps) || steps.is_empty()
                {
                    continue;
                }

                let mut args = Vec::with_capacity(1 + loads.len() + bcasts.len());
                args.push(dst);
                let mut load_offs = Vec::with_capacity(loads.len());
                for &(la, lo, _) in &loads {
                    args.push(la);
                    load_offs.push(lo);
                }
                for &bv in &bcasts {
                    args.push(bv);
                }

                // Respect `MAX_VAL_POOL_PER_FN`.
                let pending_pool: usize = plans.iter().map(|p| p.args.len()).sum();
                if ir.val_pool.len() + pending_pool + args.len() > MAX_VAL_POOL_PER_FN {
                    continue;
                }

                for &(si, _, _) in sub {
                    used[si] = true;
                }
                plans.push(WidePlan {
                    store_idxs: sub.iter().map(|&(si, _, _)| si).collect(),
                    insert_at: s_last,
                    desc: WideChainDesc {
                        chunks: chunks as u8,
                        descending,
                        need_overlap_check,
                        buffer_all_loads,
                        uses_canon_nan,
                        dst_off,
                        n_loads: loads.len() as u8,
                        n_bcasts: bcasts.len() as u8,
                        result_slot: 0,
                        load_offs,
                        steps,
                    },
                    args,
                });
                break;
            }
        }

        if !plans.is_empty() {
            let mut del_s: HashSet<usize> = fx_set();
            let mut rep_s: HashMap<usize, Inst> = fx_map_cap(plans.len());
            for p in plans {
                let Ok(args_range) = ir.push_pool(&p.args) else {
                    continue;
                };
                let desc_idx = ir.wide_chains.len() as u32;
                ir.wide_chains.push(p.desc);
                for &si in &p.store_idxs {
                    if si != p.insert_at {
                        del_s.insert(si);
                    }
                }
                rep_s.insert(
                    p.insert_at,
                    Inst {
                        res: None,
                        op: Op::SlpWideChain {
                            desc_idx,
                            args: args_range,
                        },
                    },
                );
            }
            if !rep_s.is_empty() {
                let old = std::mem::take(&mut ir.blocks[bi].insts);
                let mut rebuilt = Vec::with_capacity(old.len());
                for (idx, inst) in old.into_iter().enumerate() {
                    if del_s.contains(&idx) {
                        continue;
                    }
                    if let Some(wide_inst) = rep_s.remove(&idx) {
                        rebuilt.push(wide_inst);
                    } else {
                        rebuilt.push(inst);
                    }
                }
                ir.blocks[bi].insts = rebuilt;
                changed_any = true;
            }
        }
    }

    changed_any
}

/// Fuses paired 2×16-byte `v128.load` + `i8x16.eq` (+ optional bitwise/min_u/max_u combine) +
/// `i8x16.bitmask` + `(hi << 16) | lo` search idioms into a single `Op::Avx2ByteMask32`
/// (lowered to 256-bit AVX2 `vinserti128` + `vpcmpeqb ymm, [mem]` + `vpmovmskb r32, ymm` on
/// `x64-v3`, or exact 2×128-bit SSE2 / NEON otherwise).
pub(super) fn slp_fuse_byte_mask32(ir: &mut IrFunc, module: &X64Module) -> bool {
    let mut candidate_blocks: Vec<usize> = Vec::new();
    for (bi, bb) in ir.blocks.iter().enumerate() {
        let mut bitmasks = 0usize;
        let mut has_or = false;
        for inst in &bb.insts {
            match inst.op {
                Op::V128ToI32 { op: 0xfd64, .. } => bitmasks += 1,
                Op::I32Bin(IntBinOp::Or, _, _) => has_or = true,
                _ => {}
            }
        }
        if bitmasks >= 2 && has_or {
            candidate_blocks.push(bi);
        }
    }
    if candidate_blocks.is_empty() {
        return false;
    }

    let n_vals = ir.val_tys.len();
    let mut use_count: Vec<u32> = vec![0u32; n_vals];
    let mut def_loc: Vec<Option<(usize, usize)>> = vec![None; n_vals];
    for (bi, bb) in ir.blocks.iter().enumerate() {
        for (ii, inst) in bb.insts.iter().enumerate() {
            if let Some(r) = inst.res {
                def_loc[r.0 as usize] = Some((bi, ii));
            }
            inst.op.for_each_use(&ir.val_pool, |v| {
                let idx = v.0 as usize;
                if idx < use_count.len() {
                    use_count[idx] = use_count[idx].saturating_add(1);
                }
            });
        }
        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
            let idx = v.0 as usize;
            if idx < use_count.len() {
                use_count[idx] = use_count[idx].saturating_add(1);
            }
        });
    }

    let map_combine = |op: u16| -> Option<ByteMaskCombine> {
        match op {
            0xfd4e => Some(ByteMaskCombine::And),
            0xfd50 => Some(ByteMaskCombine::Or),
            0xfd51 => Some(ByteMaskCombine::Xor),
            0xfd77 => Some(ByteMaskCombine::MinU),
            0xfd79 => Some(ByteMaskCombine::MaxU),
            _ => None,
        }
    };

    let mem_no_wrap_32 = |mem: u32| -> bool {
        if mem == 0 {
            !module.memory64 && module.memory.is_some() && module.mem_max_bytes(0) < (1u64 << 32)
        } else {
            module
                .extra_memories
                .get((mem - 1) as usize)
                .is_some_and(|em| !em.memory64 && module.mem_max_bytes(mem) < (1u64 << 32))
        }
    };

    fn is_i32_plus_16(
        ir: &IrFunc,
        def_loc: &[Option<(usize, usize)>],
        lo: Val,
        hi: Val,
        depth: u8,
    ) -> bool {
        if depth > 2 {
            return false;
        }
        let Some((hbi, hii)) = def_loc.get(hi.0 as usize).copied().flatten() else {
            return false;
        };
        let hi_op = ir.blocks[hbi].insts[hii].op;
        if let Op::I32BinImm(IntBinOp::Add, base, 16) = hi_op
            && base == lo
        {
            return true;
        }
        let Some((lbi, lii)) = def_loc.get(lo.0 as usize).copied().flatten() else {
            return false;
        };
        let lo_op = ir.blocks[lbi].insts[lii].op;
        match (lo_op, hi_op) {
            (Op::I32BinImm(IntBinOp::Add, b0, k0), Op::I32BinImm(IntBinOp::Add, b1, k1))
                if b0 == b1 && k0.wrapping_add(16) == k1 =>
            {
                true
            }
            (Op::I32Bin(IntBinOp::Add, a0, a1), Op::I32Bin(IntBinOp::Add, b0, b1)) => {
                (a0 == b0 && is_i32_plus_16(ir, def_loc, a1, b1, depth + 1))
                    || (a0 == b1 && is_i32_plus_16(ir, def_loc, a1, b0, depth + 1))
                    || (a1 == b0 && is_i32_plus_16(ir, def_loc, a0, b1, depth + 1))
                    || (a1 == b1 && is_i32_plus_16(ir, def_loc, a0, b0, depth + 1))
            }
            _ => false,
        }
    }

    #[derive(Clone, Copy)]
    struct StreamMatch {
        mem: u32,
        addr: Val,
        off: u32,
        checked: bool,
        vec: Val,
        lo_load_ii: usize,
        hi_load_ii: usize,
        lo_eq_ii: usize,
        hi_eq_ii: usize,
    }

    let match_stream =
        |ir: &IrFunc, bi: usize, eq_lo_val: Val, eq_hi_val: Val| -> Option<StreamMatch> {
            if use_count[eq_lo_val.0 as usize] != 1 || use_count[eq_hi_val.0 as usize] != 1 {
                return None;
            }
            let (lbi, lo_eq_ii) = def_loc[eq_lo_val.0 as usize]?;
            let (hbi, hi_eq_ii) = def_loc[eq_hi_val.0 as usize]?;
            if lbi != bi || hbi != bi {
                return None;
            }
            let Op::V128Bin {
                op: 0xfd23,
                a: la0,
                b: la1,
            } = ir.blocks[bi].insts[lo_eq_ii].op
            else {
                return None;
            };
            let Op::V128Bin {
                op: 0xfd23,
                a: ha0,
                b: ha1,
            } = ir.blocks[bi].insts[hi_eq_ii].op
            else {
                return None;
            };
            let extract_load = |v: Val| -> Option<(usize, u32, Val, u64, bool)> {
                if use_count[v.0 as usize] != 1 {
                    return None;
                }
                let (vbi, vii) = def_loc[v.0 as usize]?;
                if vbi != bi {
                    return None;
                }
                match ir.blocks[bi].insts[vii].op {
                    Op::Load {
                        kind: LoadKind::V128,
                        addr,
                        offset,
                        checked,
                    } => Some((vii, 0, addr, offset, checked)),
                    Op::LoadMem {
                        mem,
                        kind: LoadKind::V128,
                        addr,
                        offset,
                        checked,
                    } => Some((vii, mem, addr, offset, checked)),
                    _ => None,
                }
            };
            for &(lo_ld_v, lo_vec) in &[(la0, la1), (la1, la0)] {
                let Some((lo_load_ii, mem_lo, addr_lo, off_lo, chk_lo)) = extract_load(lo_ld_v)
                else {
                    continue;
                };
                for &(hi_ld_v, hi_vec) in &[(ha0, ha1), (ha1, ha0)] {
                    if lo_vec != hi_vec {
                        continue;
                    }
                    let Some((hi_load_ii, mem_hi, addr_hi, off_hi, chk_hi)) = extract_load(hi_ld_v)
                    else {
                        continue;
                    };
                    if mem_lo != mem_hi || off_lo > u64::from(u32::MAX) - 32 {
                        continue;
                    }
                    let contiguous = (addr_lo == addr_hi && off_hi == off_lo.saturating_add(16))
                        || (off_lo == off_hi
                            && mem_no_wrap_32(mem_lo)
                            && is_i32_plus_16(ir, &def_loc, addr_lo, addr_hi, 0));
                    if !contiguous {
                        continue;
                    }
                    return Some(StreamMatch {
                        mem: mem_lo,
                        addr: addr_lo,
                        off: off_lo as u32,
                        checked: chk_lo && chk_hi,
                        vec: lo_vec,
                        lo_load_ii,
                        hi_load_ii,
                        lo_eq_ii,
                        hi_eq_ii,
                    });
                }
            }
            None
        };

    let mut changed_any = false;
    for bi in candidate_blocks {
        let mut del_s: HashSet<usize> = fx_set();
        let mut rep_s: HashMap<usize, Inst> = fx_map();
        let insts = &ir.blocks[bi].insts;
        for (i_or, inst) in insts.iter().enumerate() {
            let Op::I32Bin(IntBinOp::Or, x, y) = inst.op else {
                continue;
            };
            let Some(r_or) = inst.res else {
                continue;
            };
            let Some((lo_v, sh_v, sh_ii, hi_v)) =
                [(x, y), (y, x)].into_iter().find_map(|(a, b)| {
                    if use_count[a.0 as usize] != 1 || use_count[b.0 as usize] != 1 {
                        return None;
                    }
                    let (sbi, sii) = def_loc[b.0 as usize]?;
                    if sbi != bi {
                        return None;
                    }
                    let Op::I32BinImm(IntBinOp::Shl, hi_v, 16) = insts[sii].op else {
                        return None;
                    };
                    if use_count[hi_v.0 as usize] != 1 {
                        return None;
                    }
                    Some((a, b, sii, hi_v))
                })
            else {
                continue;
            };
            let Some((lo_bm_bi, lo_bm_ii)) = def_loc[lo_v.0 as usize] else {
                continue;
            };
            let Some((hi_bm_bi, hi_bm_ii)) = def_loc[hi_v.0 as usize] else {
                continue;
            };
            if lo_bm_bi != bi || hi_bm_bi != bi {
                continue;
            }
            let Op::V128ToI32 {
                op: 0xfd64,
                a: v_lo,
            } = insts[lo_bm_ii].op
            else {
                continue;
            };
            let Op::V128ToI32 {
                op: 0xfd64,
                a: v_hi,
            } = insts[hi_bm_ii].op
            else {
                continue;
            };
            let _ = sh_v;
            if use_count[v_lo.0 as usize] != 1 || use_count[v_hi.0 as usize] != 1 {
                continue;
            }
            let Some((vl_bi, vl_ii)) = def_loc[v_lo.0 as usize] else {
                continue;
            };
            let Some((vh_bi, vh_ii)) = def_loc[v_hi.0 as usize] else {
                continue;
            };
            if vl_bi != bi || vh_bi != bi {
                continue;
            }

            let mut fused_idxs: Vec<usize> = vec![lo_bm_ii, hi_bm_ii, sh_ii, i_or];
            let matched: Option<(ByteMaskCombine, StreamMatch, Option<StreamMatch>)> =
                if let Some(sa) = match_stream(ir, bi, v_lo, v_hi) {
                    fused_idxs.extend_from_slice(&[
                        sa.lo_load_ii,
                        sa.hi_load_ii,
                        sa.lo_eq_ii,
                        sa.hi_eq_ii,
                    ]);
                    Some((ByteMaskCombine::None, sa, None))
                } else if let (
                    Op::V128Bin {
                        op: op_lo,
                        a: la,
                        b: lb,
                    },
                    Op::V128Bin {
                        op: op_hi,
                        a: ha,
                        b: hb,
                    },
                ) = (insts[vl_ii].op, insts[vh_ii].op)
                    && op_lo == op_hi
                    && let Some(comb) = map_combine(op_lo)
                {
                    let pair = match_stream(ir, bi, la, ha)
                        .and_then(|sa| match_stream(ir, bi, lb, hb).map(|sb| (sa, sb)))
                        .or_else(|| {
                            match_stream(ir, bi, la, hb)
                                .and_then(|sa| match_stream(ir, bi, lb, ha).map(|sb| (sa, sb)))
                        });
                    pair.map(|(sa, sb)| {
                        fused_idxs.extend_from_slice(&[
                            vl_ii,
                            vh_ii,
                            sa.lo_load_ii,
                            sa.hi_load_ii,
                            sa.lo_eq_ii,
                            sa.hi_eq_ii,
                            sb.lo_load_ii,
                            sb.hi_load_ii,
                            sb.lo_eq_ii,
                            sb.hi_eq_ii,
                        ]);
                        (comb, sa, Some(sb))
                    })
                } else {
                    None
                };

            let Some((combine, sa, sb_opt)) = matched else {
                continue;
            };
            if fused_idxs
                .iter()
                .any(|idx| del_s.contains(idx) || rep_s.contains_key(idx))
            {
                continue;
            }
            let min_load_ii = sb_opt.map_or(sa.lo_load_ii.min(sa.hi_load_ii), |sb| {
                sa.lo_load_ii
                    .min(sa.hi_load_ii)
                    .min(sb.lo_load_ii)
                    .min(sb.hi_load_ii)
            });
            // Ensure no side-effecting instruction intervenes between the earliest fused load and `i_or`.
            let safe_to_sink = ((min_load_ii + 1)..i_or)
                .all(|k| fused_idxs.contains(&k) || !insts[k].op.has_side_effect());
            if !safe_to_sink {
                continue;
            }
            // Preserve Wasm trap ordering: if stream B's first load preceded stream A's first load,
            // swap A and B (all supported `ByteMaskCombine` ops are commutative!).
            let (sa, sb_opt) = match sb_opt {
                Some(sb) if sb.lo_load_ii.min(sb.hi_load_ii) < sa.lo_load_ii.min(sa.hi_load_ii) => {
                    (sb, Some(sa))
                }
                other => (sa, other),
            };
            let (mem_b, addr_b, off_b, checked_b, vec_b) = match sb_opt {
                Some(sb) => (sb.mem, sb.addr, sb.off, sb.checked, sb.vec),
                None => (sa.mem, sa.addr, sa.off, sa.checked, sa.vec),
            };
            for &idx in &fused_idxs {
                if idx != i_or {
                    del_s.insert(idx);
                }
            }
            rep_s.insert(
                i_or,
                Inst {
                    res: Some(r_or),
                    op: Op::Avx2ByteMask32 {
                        combine,
                        mem_a: sa.mem,
                        addr_a: sa.addr,
                        off_a: sa.off,
                        checked_a: sa.checked,
                        vec_a: sa.vec,
                        mem_b,
                        addr_b,
                        off_b,
                        checked_b,
                        vec_b,
                    },
                },
            );
        }
        if !rep_s.is_empty() {
            let old = std::mem::take(&mut ir.blocks[bi].insts);
            let mut rebuilt = Vec::with_capacity(old.len());
            for (idx, inst) in old.into_iter().enumerate() {
                if del_s.contains(&idx) {
                    continue;
                }
                if let Some(fused) = rep_s.remove(&idx) {
                    rebuilt.push(fused);
                } else {
                    rebuilt.push(inst);
                }
            }
            ir.blocks[bi].insts = rebuilt;
            changed_any = true;
        }
    }
    changed_any
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IntSlpWidth {
    /// 4 × `i32` (`i32x4`), 4 bytes/lane.
    I32x4,
    /// 2 × `i64` (`i64x2`), 8 bytes/lane.
    I64x2,
}

impl IntSlpWidth {
    #[inline]
    const fn lanes(self) -> usize {
        match self {
            Self::I32x4 => 4,
            Self::I64x2 => 2,
        }
    }

    #[inline]
    const fn lane_bytes(self) -> u64 {
        match self {
            Self::I32x4 => 4,
            Self::I64x2 => 8,
        }
    }

    #[inline]
    const fn load_kind(self) -> LoadKind {
        match self {
            Self::I32x4 => LoadKind::I32,
            Self::I64x2 => LoadKind::I64,
        }
    }

    #[inline]
    const fn store_kind(self) -> StoreKind {
        match self {
            Self::I32x4 => StoreKind::I32,
            Self::I64x2 => StoreKind::I64,
        }
    }

    #[inline]
    const fn splat_kind(self) -> SimdSplatKind {
        match self {
            Self::I32x4 => SimdSplatKind::I32x4,
            Self::I64x2 => SimdSplatKind::I64x2,
        }
    }

    #[inline]
    const fn lane_kind(self) -> SimdLaneKind {
        match self {
            Self::I32x4 => SimdLaneKind::I32x4,
            Self::I64x2 => SimdLaneKind::I64x2,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IntSlpOpKind {
    Bin(u16, bool), // (v128 bin opcode, commutative)
    Un(u16),        // v128 unary opcode (neg / not)
    Shift(u16),     // v128 shift opcode
}

fn classify_int_slp_op(
    width: IntSlpWidth,
    op: Op,
    const_i32: &[Option<i32>],
    const_i64: &[Option<i64>],
) -> Option<(IntSlpOpKind, Val, Option<Val>, Option<i64>)> {
    // Returns `(kind, lhs, rhs_val_opt, rhs_imm_opt)`.
    match (width, op) {
        (IntSlpWidth::I32x4, Op::I32Bin(bop, a, b)) => match bop {
            IntBinOp::Sub if const_i32.get(a.0 as usize).copied().flatten() == Some(0) => {
                Some((IntSlpOpKind::Un(0xfda1), b, None, None))
            }
            IntBinOp::Xor if const_i32.get(b.0 as usize).copied().flatten() == Some(-1) => {
                Some((IntSlpOpKind::Un(0xfd4d), a, None, None))
            }
            IntBinOp::Xor if const_i32.get(a.0 as usize).copied().flatten() == Some(-1) => {
                Some((IntSlpOpKind::Un(0xfd4d), b, None, None))
            }
            IntBinOp::Add => Some((IntSlpOpKind::Bin(0xfdae, true), a, Some(b), None)),
            IntBinOp::Sub => Some((IntSlpOpKind::Bin(0xfdb1, false), a, Some(b), None)),
            IntBinOp::Mul => Some((IntSlpOpKind::Bin(0xfdb5, true), a, Some(b), None)),
            IntBinOp::And => Some((IntSlpOpKind::Bin(0xfd4e, true), a, Some(b), None)),
            IntBinOp::Or => Some((IntSlpOpKind::Bin(0xfd50, true), a, Some(b), None)),
            IntBinOp::Xor => Some((IntSlpOpKind::Bin(0xfd51, true), a, Some(b), None)),
            IntBinOp::Shl => Some((IntSlpOpKind::Shift(0xfdab), a, Some(b), None)),
            IntBinOp::ShrS => Some((IntSlpOpKind::Shift(0xfdac), a, Some(b), None)),
            IntBinOp::ShrU => Some((IntSlpOpKind::Shift(0xfdad), a, Some(b), None)),
            _ => None,
        },
        (IntSlpWidth::I32x4, Op::I32BinImm(bop, a, imm)) => match bop {
            IntBinOp::Xor if imm == -1 => Some((IntSlpOpKind::Un(0xfd4d), a, None, None)),
            IntBinOp::Add => Some((
                IntSlpOpKind::Bin(0xfdae, true),
                a,
                None,
                Some(i64::from(imm)),
            )),
            IntBinOp::Sub => Some((
                IntSlpOpKind::Bin(0xfdb1, false),
                a,
                None,
                Some(i64::from(imm)),
            )),
            IntBinOp::Mul => Some((
                IntSlpOpKind::Bin(0xfdb5, true),
                a,
                None,
                Some(i64::from(imm)),
            )),
            IntBinOp::And => Some((
                IntSlpOpKind::Bin(0xfd4e, true),
                a,
                None,
                Some(i64::from(imm)),
            )),
            IntBinOp::Or => Some((
                IntSlpOpKind::Bin(0xfd50, true),
                a,
                None,
                Some(i64::from(imm)),
            )),
            IntBinOp::Xor => Some((
                IntSlpOpKind::Bin(0xfd51, true),
                a,
                None,
                Some(i64::from(imm)),
            )),
            IntBinOp::Shl => Some((
                IntSlpOpKind::Shift(0xfdab),
                a,
                None,
                Some(i64::from(imm & 31)),
            )),
            IntBinOp::ShrS => Some((
                IntSlpOpKind::Shift(0xfdac),
                a,
                None,
                Some(i64::from(imm & 31)),
            )),
            IntBinOp::ShrU => Some((
                IntSlpOpKind::Shift(0xfdad),
                a,
                None,
                Some(i64::from(imm & 31)),
            )),
            _ => None,
        },
        (
            IntSlpWidth::I32x4,
            Op::CmpSelect {
                kind: CmpBranchKind::I32(cop),
                a,
                b,
                tv,
                fv,
            },
        ) => {
            let direct = tv == a && fv == b;
            let swapped = tv == b && fv == a;
            if !direct && !swapped {
                return None;
            }
            let vop = match (cop, direct) {
                (CmpOp::LtS | CmpOp::LeS, true) | (CmpOp::GtS | CmpOp::GeS, false) => 0xfdb6,
                (CmpOp::LtU | CmpOp::LeU, true) | (CmpOp::GtU | CmpOp::GeU, false) => 0xfdb7,
                (CmpOp::GtS | CmpOp::GeS, true) | (CmpOp::LtS | CmpOp::LeS, false) => 0xfdb8,
                (CmpOp::GtU | CmpOp::GeU, true) | (CmpOp::LtU | CmpOp::LeU, false) => 0xfdb9,
                _ => return None,
            };
            Some((IntSlpOpKind::Bin(vop, true), a, Some(b), None))
        }
        (IntSlpWidth::I64x2, Op::I64Bin(bop, a, b)) => match bop {
            IntBinOp::Sub if const_i64.get(a.0 as usize).copied().flatten() == Some(0) => {
                Some((IntSlpOpKind::Un(0xfdc1), b, None, None))
            }
            IntBinOp::Xor if const_i64.get(b.0 as usize).copied().flatten() == Some(-1) => {
                Some((IntSlpOpKind::Un(0xfd4d), a, None, None))
            }
            IntBinOp::Xor if const_i64.get(a.0 as usize).copied().flatten() == Some(-1) => {
                Some((IntSlpOpKind::Un(0xfd4d), b, None, None))
            }
            IntBinOp::Add => Some((IntSlpOpKind::Bin(0xfdce, true), a, Some(b), None)),
            IntBinOp::Sub => Some((IntSlpOpKind::Bin(0xfdd1, false), a, Some(b), None)),
            IntBinOp::Mul => Some((IntSlpOpKind::Bin(0xfdd5, true), a, Some(b), None)),
            IntBinOp::And => Some((IntSlpOpKind::Bin(0xfd4e, true), a, Some(b), None)),
            IntBinOp::Or => Some((IntSlpOpKind::Bin(0xfd50, true), a, Some(b), None)),
            IntBinOp::Xor => Some((IntSlpOpKind::Bin(0xfd51, true), a, Some(b), None)),
            IntBinOp::Shl => Some((IntSlpOpKind::Shift(0xfdcb), a, Some(b), None)),
            IntBinOp::ShrS => Some((IntSlpOpKind::Shift(0xfdcc), a, Some(b), None)),
            IntBinOp::ShrU => Some((IntSlpOpKind::Shift(0xfdcd), a, Some(b), None)),
            _ => None,
        },
        (IntSlpWidth::I64x2, Op::I64BinImm(bop, a, imm)) => match bop {
            IntBinOp::Xor if imm == -1 => Some((IntSlpOpKind::Un(0xfd4d), a, None, None)),
            IntBinOp::Add => Some((
                IntSlpOpKind::Bin(0xfdce, true),
                a,
                None,
                Some(i64::from(imm)),
            )),
            IntBinOp::Sub => Some((
                IntSlpOpKind::Bin(0xfdd1, false),
                a,
                None,
                Some(i64::from(imm)),
            )),
            IntBinOp::Mul => Some((
                IntSlpOpKind::Bin(0xfdd5, true),
                a,
                None,
                Some(i64::from(imm)),
            )),
            IntBinOp::And => Some((
                IntSlpOpKind::Bin(0xfd4e, true),
                a,
                None,
                Some(i64::from(imm)),
            )),
            IntBinOp::Or => Some((
                IntSlpOpKind::Bin(0xfd50, true),
                a,
                None,
                Some(i64::from(imm)),
            )),
            IntBinOp::Xor => Some((
                IntSlpOpKind::Bin(0xfd51, true),
                a,
                None,
                Some(i64::from(imm)),
            )),
            IntBinOp::Shl => Some((
                IntSlpOpKind::Shift(0xfdcb),
                a,
                None,
                Some(i64::from(imm & 63)),
            )),
            IntBinOp::ShrS => Some((
                IntSlpOpKind::Shift(0xfdcc),
                a,
                None,
                Some(i64::from(imm & 63)),
            )),
            IntBinOp::ShrU => Some((
                IntSlpOpKind::Shift(0xfdcd),
                a,
                None,
                Some(i64::from(imm & 63)),
            )),
            _ => None,
        },
        _ => None,
    }
}

#[derive(Clone)]
enum IntSlpNode {
    LoadPack {
        addr: Val,
        base_off: u64,
        lane_vals: [Val; 4],
        checked: bool,
        place_at: usize,
    },
    ConstVec([u8; 16]),
    Splat(Val),
    Un {
        op: u16,
        a: usize,
    },
    Bin {
        op: u16,
        a: usize,
        b: usize,
    },
    Shift {
        op: u16,
        v: usize,
        shift_val: Option<Val>,
        shift_imm: Option<i32>,
    },
}

#[inline]
fn range_disjoint(a_off: u64, a_sz: u64, b_off: u64, b_sz: u64) -> bool {
    a_off.checked_add(a_sz).is_some_and(|e| e <= b_off)
        || b_off.checked_add(b_sz).is_some_and(|e| e <= a_off)
}

#[inline]
fn is_non_trapping_mem_free(op: Op) -> bool {
    !op.has_side_effect()
        && !matches!(
            op,
            Op::Load { .. }
                | Op::LoadScaled { .. }
                | Op::LoadMem { .. }
                | Op::V128LoadLane { .. }
                | Op::V128LoadLaneMem { .. }
        )
}

/// General intra-block Integer Superword-Level Parallelism (SLP) vectorizer: detects 4-lane
/// `i32` (`i32x4`) and 2-lane `i64` (`i64x2`) adjacent load -> binary/unary/shift -> adjacent
/// store chains inside basic blocks and vectorizes them into packed `V128` SIMD operations while
/// strictly preserving memory aliasing and exact Wasm trap semantics.
pub(super) fn slp_vectorize_int(ir: &mut IrFunc, _dom: &CfgDom, module: &X64Module) -> bool {
    if ir.uses_gc || ir.val_tys.len() > 65_536 {
        return false;
    }

    // Fast-path scan: find blocks with >= 4 same-base `I32` stores or >= 2 adjacent same-base
    // `I64` stores before allocating whole-function constant/use tables.
    let mut cand_blocks: Vec<usize> = Vec::new();
    let mut i32_addrs: Vec<(Val, u64)> = Vec::new();
    let mut i64_addrs: Vec<(Val, u64)> = Vec::new();
    for (bi, bb) in ir.blocks.iter().enumerate() {
        i32_addrs.clear();
        i64_addrs.clear();
        for inst in &bb.insts {
            match inst.op {
                Op::Store {
                    kind: StoreKind::I32,
                    addr,
                    offset,
                    ..
                } => i32_addrs.push((addr, offset)),
                Op::Store {
                    kind: StoreKind::I64,
                    addr,
                    offset,
                    ..
                } => i64_addrs.push((addr, offset)),
                _ => {}
            }
        }
        let has_i64_pair = i64_addrs.len() >= 2 && {
            let mut found = false;
            'i64_chk: for i in 0..i64_addrs.len() {
                let (a, o) = i64_addrs[i];
                for &(a2, o2) in &i64_addrs[i + 1..] {
                    if a == a2 && (o2 == o.wrapping_add(8) || o == o2.wrapping_add(8)) {
                        found = true;
                        break 'i64_chk;
                    }
                }
            }
            found
        };
        let has_i32_quad = !has_i64_pair && i32_addrs.len() >= 4 && {
            let mut found = false;
            for i in 0..i32_addrs.len() {
                let (a, o) = i32_addrs[i];
                let mut mask = 0u8;
                for &(a2, o2) in &i32_addrs {
                    if a2 == a {
                        let d = o2.wrapping_sub(o);
                        if d == 4 {
                            mask |= 1;
                        } else if d == 8 {
                            mask |= 2;
                        } else if d == 12 {
                            mask |= 4;
                        }
                    }
                }
                if mask == 7 {
                    found = true;
                    break;
                }
            }
            found
        };
        if has_i64_pair || has_i32_quad {
            cand_blocks.push(bi);
        }
    }
    if cand_blocks.is_empty() {
        return false;
    }

    // Collect global scalar constants & total uses across the function.
    let n_vals = ir.val_tys.len();
    let mut const_i32: Vec<Option<i32>> = vec![None; n_vals];
    let mut const_i64: Vec<Option<i64>> = vec![None; n_vals];
    let mut total_uses: Vec<u32> = vec![0; n_vals];
    for bb in &ir.blocks {
        for inst in &bb.insts {
            if let Some(r) = inst.res {
                match inst.op {
                    Op::ConstI32(c) => const_i32[r.0 as usize] = Some(c),
                    Op::ConstI64(c) => const_i64[r.0 as usize] = Some(c),
                    _ => {}
                }
            }
            inst.op.for_each_use(&ir.val_pool, |u| {
                total_uses[u.0 as usize] = total_uses[u.0 as usize].saturating_add(1);
            });
        }
        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |u| {
            total_uses[u.0 as usize] = total_uses[u.0 as usize].saturating_add(1);
        });
    }

    let min_mem0_bytes = module.mem_min_bytes(0);
    let mut changed_any = false;

    for bi in cand_blocks {
        if ir.val_tys.len() + 128 > MAX_IR_VALS_PER_FN {
            break;
        }
        for width in [IntSlpWidth::I32x4, IntSlpWidth::I64x2] {
            if ir.val_tys.len() + 64 > MAX_IR_VALS_PER_FN {
                break;
            }
            let lanes = width.lanes();
            let lane_bytes = width.lane_bytes();
            let st_kind = width.store_kind();
            let ld_kind = width.load_kind();

            let insts = &ir.blocks[bi].insts;
            let n_insts = insts.len();
            if n_insts < lanes {
                continue;
            }

            // Collect candidate stores of `st_kind` in `bi`.
            struct StoreRec {
                idx: usize,
                addr: Val,
                off: u64,
                val: Val,
                checked: bool,
                next: usize,
            }
            let mut stores: Vec<StoreRec> = Vec::new();
            for (idx, inst) in insts.iter().enumerate() {
                if let Op::Store {
                    kind,
                    addr,
                    val,
                    offset,
                    checked,
                } = inst.op
                    && kind == st_kind
                {
                    stores.push(StoreRec {
                        idx,
                        addr,
                        off: offset,
                        val,
                        checked,
                        next: usize::MAX,
                    });
                }
            }
            if stores.len() < lanes {
                continue;
            }

            // Chain duplicate addresses in program order. Each lane needs the first
            // unclaimed store, even if it precedes the seed. Claims are permanent,
            // so each chain advances at most once per store across all seeds.
            let mut first = fx_map_cap(stores.len());
            for (i, store) in stores.iter_mut().enumerate().rev() {
                if let Some(next) = first.insert((store.addr, store.off), i) {
                    store.next = next;
                }
            }
            let mut def_in_bb: HashMap<Val, usize> = fx_map_cap(n_insts);
            for (idx, inst) in insts.iter().enumerate() {
                if let Some(r) = inst.res {
                    def_in_bb.insert(r, idx);
                }
            }

            // Helper: checks if an earlier access in `bi` BEFORE `limit_idx` (with no intervening
            // `MemGrow` or `Call`) already bounds-checked `addr` up to `>= req_end`.
            let has_dom_bounds_check = |addr: Val, req_end: u64, limit_idx: usize| -> bool {
                if !module.memory64
                    && let Some(c) = const_i32.get(addr.0 as usize).copied().flatten()
                    && u64::from(c as u32)
                        .checked_add(req_end)
                        .is_some_and(|e| e <= min_mem0_bytes)
                {
                    return true;
                }
                let mut seen = false;
                for inst in &insts[..limit_idx] {
                    match inst.op {
                        Op::BoundsCheck {
                            addr: a, end_off, ..
                        } if a == addr && end_off >= req_end => {
                            seen = true;
                        }
                        Op::Load {
                            kind,
                            addr: a,
                            offset,
                            ..
                        } if a == addr
                            && offset
                                .checked_add(kind.bytes())
                                .is_some_and(|e| e >= req_end) =>
                        {
                            seen = true;
                        }
                        Op::Store {
                            kind,
                            addr: a,
                            offset,
                            ..
                        } if a == addr
                            && offset
                                .checked_add(kind.bytes())
                                .is_some_and(|e| e >= req_end) =>
                        {
                            seen = true;
                        }
                        Op::MemGrow(_)
                        | Op::MemGrowIdx { .. }
                        | Op::Call { .. }
                        | Op::CallIndirect { .. } => {
                            seen = false;
                        }
                        _ => {}
                    }
                }
                seen
            };

            // Track instructions already consumed by an accepted SLP pack in this block.
            let mut claimed = vec![false; n_insts];
            let mut insert_before: Vec<(usize, Vec<Inst>)> = Vec::new();
            let mut replace_at: HashMap<usize, Vec<Inst>> = fx_map();
            let mut remove_idxs: HashSet<usize> = fx_set();
            let mut new_val_tys: Vec<Ty> = Vec::new();
            let mut new_v128_consts: Vec<[u8; 16]> = Vec::new();
            let base_val_len = ir.val_tys.len();
            let base_const_len = ir.v128_consts.len();

            'seed: for si in 0..stores.len() {
                let s0 = &stores[si];
                if claimed[s0.idx] || s0.off.checked_add(16).is_none() {
                    continue;
                }
                // Match contiguous lanes `s0.off + lane * lane_bytes` on the same `addr`.
                let mut s_idxs = [0usize; 4];
                let mut s_vals = [Val(0); 4];
                let mut s_checked = [false; 4];
                for lane in 0..lanes {
                    let rec = if lane == 0 {
                        s0
                    } else {
                        let off = s0.off + lane as u64 * lane_bytes;
                        let Some(head) = first.get_mut(&(s0.addr, off)) else {
                            continue 'seed;
                        };
                        while *head != usize::MAX && claimed[stores[*head].idx] {
                            *head = stores[*head].next;
                        }
                        if *head == usize::MAX {
                            continue 'seed;
                        }
                        &stores[*head]
                    };
                    s_idxs[lane] = rec.idx;
                    s_vals[lane] = rec.val;
                    s_checked[lane] = rec.checked;
                }
                let s_min = s_idxs[..lanes].iter().copied().min().unwrap();
                let s_max = s_idxs[..lanes].iter().copied().max().unwrap();

                // Build SLP expression tree bottom-up from `s_vals[..lanes]`.
                let mut nodes: Vec<IntSlpNode> = Vec::new();
                let mut node_cache: HashMap<[Val; 4], usize> = fx_map();
                let mut tree_load_idxs: HashSet<usize> = fx_set();
                let mut tree_uses: HashMap<Val, u32> = fx_map();
                let mut n_vec_loads = 0usize;
                let mut n_vec_alu = 0usize;

                #[allow(clippy::too_many_arguments)]
                fn build_tree(
                    lanes_vals: [Val; 4],
                    lanes: usize,
                    lane_bytes: u64,
                    width: IntSlpWidth,
                    ld_kind: LoadKind,
                    depth: u8,
                    insts: &[Inst],
                    def_in_bb: &HashMap<Val, usize>,
                    claimed: &[bool],
                    const_i32: &[Option<i32>],
                    const_i64: &[Option<i64>],
                    total_uses: &[u32],
                    has_dom_bc: &dyn Fn(Val, u64, usize) -> bool,
                    nodes: &mut Vec<IntSlpNode>,
                    node_cache: &mut HashMap<[Val; 4], usize>,
                    tree_load_idxs: &mut HashSet<usize>,
                    tree_uses: &mut HashMap<Val, u32>,
                    n_vec_loads: &mut usize,
                    n_vec_alu: &mut usize,
                ) -> Option<usize> {
                    if let Some(&existing) = node_cache.get(&lanes_vals) {
                        return Some(existing);
                    }
                    if nodes.len() >= 32 {
                        return None;
                    }
                    // 1. Uniform scalar splat.
                    if lanes_vals[..lanes].iter().all(|&v| v == lanes_vals[0]) {
                        let id = nodes.len();
                        nodes.push(IntSlpNode::Splat(lanes_vals[0]));
                        node_cache.insert(lanes_vals, id);
                        return Some(id);
                    }
                    // 2. Compile-time constant vector.
                    match width {
                        IntSlpWidth::I32x4 => {
                            if let (Some(c0), Some(c1), Some(c2), Some(c3)) = (
                                const_i32.get(lanes_vals[0].0 as usize).copied().flatten(),
                                const_i32.get(lanes_vals[1].0 as usize).copied().flatten(),
                                const_i32.get(lanes_vals[2].0 as usize).copied().flatten(),
                                const_i32.get(lanes_vals[3].0 as usize).copied().flatten(),
                            ) {
                                let mut bytes = [0u8; 16];
                                bytes[0..4].copy_from_slice(&c0.to_le_bytes());
                                bytes[4..8].copy_from_slice(&c1.to_le_bytes());
                                bytes[8..12].copy_from_slice(&c2.to_le_bytes());
                                bytes[12..16].copy_from_slice(&c3.to_le_bytes());
                                let id = nodes.len();
                                nodes.push(IntSlpNode::ConstVec(bytes));
                                node_cache.insert(lanes_vals, id);
                                return Some(id);
                            }
                        }
                        IntSlpWidth::I64x2 => {
                            if let (Some(c0), Some(c1)) = (
                                const_i64.get(lanes_vals[0].0 as usize).copied().flatten(),
                                const_i64.get(lanes_vals[1].0 as usize).copied().flatten(),
                            ) {
                                let mut bytes = [0u8; 16];
                                bytes[0..8].copy_from_slice(&c0.to_le_bytes());
                                bytes[8..16].copy_from_slice(&c1.to_le_bytes());
                                let id = nodes.len();
                                nodes.push(IntSlpNode::ConstVec(bytes));
                                node_cache.insert(lanes_vals, id);
                                return Some(id);
                            }
                        }
                    }

                    // All remaining cases require every lane to be defined in this basic block.
                    let mut def_idxs = [0usize; 4];
                    for l in 0..lanes {
                        let idx = *def_in_bb.get(&lanes_vals[l])?;
                        if claimed[idx] {
                            return None;
                        }
                        def_idxs[l] = idx;
                    }
                    // Reject duplicate lane defs (distinct scalar instructions required).
                    for a in 0..lanes {
                        for b in (a + 1)..lanes {
                            if def_idxs[a] == def_idxs[b] {
                                return None;
                            }
                        }
                    }

                    // 3. Contiguous memory loads on the exact same base pointer.
                    if let Op::Load {
                        kind,
                        addr,
                        offset: base_off,
                        ..
                    } = insts[def_idxs[0]].op
                        && kind == ld_kind
                        && base_off.checked_add(16).is_some()
                    {
                        let mut all_adj = true;
                        let mut all_checked = true;
                        for l in 0..lanes {
                            if let Op::Load {
                                kind: lk,
                                addr: la,
                                offset: lo,
                                checked: lc,
                            } = insts[def_idxs[l]].op
                                && lk == ld_kind
                                && la == addr
                                && lo == base_off + (l as u64) * lane_bytes
                            {
                                all_checked &= lc;
                            } else {
                                all_adj = false;
                                break;
                            }
                        }
                        if all_adj {
                            let place_at = def_idxs[..lanes].iter().copied().min().unwrap();
                            let last_ld = def_idxs[..lanes].iter().copied().max().unwrap();
                            let effective_checked =
                                all_checked || has_dom_bc(addr, base_off + 16, place_at);

                            // Alias & trap check for hoisting each lane `l` from `def_idxs[l]`
                            // up to `place_at`.
                            let mut load_ok = true;
                            for l in 0..lanes {
                                let l_off = base_off + (l as u64) * lane_bytes;
                                for (m, min_inst) in
                                    insts.iter().enumerate().take(def_idxs[l]).skip(place_at)
                                {
                                    if def_idxs[..lanes].contains(&m) {
                                        continue;
                                    }
                                    if !effective_checked {
                                        // Unchecked vector load can trap OOB: allow ONLY pure
                                        // non-trapping ops or other unchecked `Op::Load`s (which
                                        // also only produce `TRAP_OOB` with zero side effects).
                                        if !is_non_trapping_mem_free(min_inst.op)
                                            && !matches!(min_inst.op, Op::Load { .. })
                                        {
                                            load_ok = false;
                                            break;
                                        }
                                    } else {
                                        match min_inst.op {
                                            Op::Store {
                                                kind: sk,
                                                addr: sa,
                                                offset: soff,
                                                ..
                                            } => {
                                                if sa != addr
                                                    || !range_disjoint(
                                                        soff,
                                                        sk.bytes(),
                                                        l_off,
                                                        lane_bytes,
                                                    )
                                                {
                                                    load_ok = false;
                                                    break;
                                                }
                                            }
                                            op if op.has_side_effect()
                                                && !matches!(
                                                    op,
                                                    Op::BoundsCheck { .. } | Op::Load { .. }
                                                ) =>
                                            {
                                                load_ok = false;
                                                break;
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                if !load_ok {
                                    break;
                                }
                            }
                            if !effective_checked && load_ok {
                                // Also ensure no non-load trapping/side-effecting op between
                                // `place_at` and `last_ld` (for any lane order).
                                for (m, min_inst) in
                                    insts.iter().enumerate().take(last_ld).skip(place_at)
                                {
                                    if def_idxs[..lanes].contains(&m) {
                                        continue;
                                    }
                                    if !is_non_trapping_mem_free(min_inst.op)
                                        && !matches!(min_inst.op, Op::Load { .. })
                                    {
                                        load_ok = false;
                                        break;
                                    }
                                }
                            }
                            if load_ok
                                && !def_idxs[..lanes]
                                    .iter()
                                    .any(|idx| tree_load_idxs.contains(idx))
                            {
                                for l in 0..lanes {
                                    tree_load_idxs.insert(def_idxs[l]);
                                    *tree_uses.entry(lanes_vals[l]).or_insert(0) += 1;
                                }
                                *n_vec_loads += 1;
                                let id = nodes.len();
                                nodes.push(IntSlpNode::LoadPack {
                                    addr,
                                    base_off,
                                    lane_vals: lanes_vals,
                                    checked: effective_checked,
                                    place_at,
                                });
                                node_cache.insert(lanes_vals, id);
                                return Some(id);
                            }
                        }
                    }

                    // 4. Recursive isomorphic integer unary / binary / shift operations.
                    if depth >= 8 {
                        return None;
                    }
                    // Require interior ALU results to be single-use so we never duplicate scalar work.
                    if lanes_vals[..lanes]
                        .iter()
                        .any(|&v| total_uses.get(v.0 as usize).copied().unwrap_or(0) != 1)
                    {
                        return None;
                    }
                    let (k0, lhs0, rhs0_v, rhs0_imm) =
                        classify_int_slp_op(width, insts[def_idxs[0]].op, const_i32, const_i64)?;
                    let mut lhs_lanes = [Val(0); 4];
                    let mut rhs_lanes = [Val(0); 4];
                    let mut rhs_imms = [0i64; 4];
                    let mut has_rhs_val = [false; 4];
                    lhs_lanes[0] = lhs0;
                    if let Some(rv) = rhs0_v {
                        rhs_lanes[0] = rv;
                        has_rhs_val[0] = true;
                    }
                    if let Some(ri) = rhs0_imm {
                        rhs_imms[0] = ri;
                    }
                    for l in 1..lanes {
                        let (kl, lhsl, rhsl_v, rhsl_imm) = classify_int_slp_op(
                            width,
                            insts[def_idxs[l]].op,
                            const_i32,
                            const_i64,
                        )?;
                        if kl != k0 {
                            return None;
                        }
                        lhs_lanes[l] = lhsl;
                        if let Some(rv) = rhsl_v {
                            rhs_lanes[l] = rv;
                            has_rhs_val[l] = true;
                        }
                        if let Some(ri) = rhsl_imm {
                            rhs_imms[l] = ri;
                        }
                    }

                    match k0 {
                        IntSlpOpKind::Un(uop) => {
                            let a_id = build_tree(
                                lhs_lanes,
                                lanes,
                                lane_bytes,
                                width,
                                ld_kind,
                                depth + 1,
                                insts,
                                def_in_bb,
                                claimed,
                                const_i32,
                                const_i64,
                                total_uses,
                                has_dom_bc,
                                nodes,
                                node_cache,
                                tree_load_idxs,
                                tree_uses,
                                n_vec_loads,
                                n_vec_alu,
                            )?;
                            *n_vec_alu += 1;
                            let id = nodes.len();
                            nodes.push(IntSlpNode::Un { op: uop, a: a_id });
                            node_cache.insert(lanes_vals, id);
                            Some(id)
                        }
                        IntSlpOpKind::Shift(sop) => {
                            let (shift_val, shift_imm) = if has_rhs_val[..lanes].iter().all(|&b| b)
                            {
                                if rhs_lanes[..lanes].iter().all(|&v| v == rhs_lanes[0]) {
                                    (Some(rhs_lanes[0]), None)
                                } else {
                                    return None;
                                }
                            } else if has_rhs_val[..lanes].iter().all(|&b| !b) {
                                if rhs_imms[..lanes].iter().all(|&c| c == rhs_imms[0]) {
                                    (None, Some(rhs_imms[0] as i32))
                                } else {
                                    return None;
                                }
                            } else {
                                return None;
                            };
                            let v_id = build_tree(
                                lhs_lanes,
                                lanes,
                                lane_bytes,
                                width,
                                ld_kind,
                                depth + 1,
                                insts,
                                def_in_bb,
                                claimed,
                                const_i32,
                                const_i64,
                                total_uses,
                                has_dom_bc,
                                nodes,
                                node_cache,
                                tree_load_idxs,
                                tree_uses,
                                n_vec_loads,
                                n_vec_alu,
                            )?;
                            *n_vec_alu += 1;
                            let id = nodes.len();
                            nodes.push(IntSlpNode::Shift {
                                op: sop,
                                v: v_id,
                                shift_val,
                                shift_imm,
                            });
                            node_cache.insert(lanes_vals, id);
                            Some(id)
                        }
                        IntSlpOpKind::Bin(bop, comm) => {
                            let all_val_rhs = has_rhs_val[..lanes].iter().all(|&b| b);
                            let all_imm_rhs = has_rhs_val[..lanes].iter().all(|&b| !b);
                            if !all_val_rhs && !all_imm_rhs {
                                return None;
                            }
                            let a_id = build_tree(
                                lhs_lanes,
                                lanes,
                                lane_bytes,
                                width,
                                ld_kind,
                                depth + 1,
                                insts,
                                def_in_bb,
                                claimed,
                                const_i32,
                                const_i64,
                                total_uses,
                                has_dom_bc,
                                nodes,
                                node_cache,
                                tree_load_idxs,
                                tree_uses,
                                n_vec_loads,
                                n_vec_alu,
                            );
                            let (a_id, b_id) = if let Some(aid) = a_id {
                                let bid = if all_imm_rhs {
                                    let mut bytes = [0u8; 16];
                                    match width {
                                        IntSlpWidth::I32x4 => {
                                            for (l, &imm) in rhs_imms.iter().enumerate() {
                                                bytes[l * 4..l * 4 + 4]
                                                    .copy_from_slice(&(imm as i32).to_le_bytes());
                                            }
                                        }
                                        IntSlpWidth::I64x2 => {
                                            for (l, &imm) in rhs_imms[..2].iter().enumerate() {
                                                bytes[l * 8..l * 8 + 8]
                                                    .copy_from_slice(&imm.to_le_bytes());
                                            }
                                        }
                                    }
                                    let id = nodes.len();
                                    nodes.push(IntSlpNode::ConstVec(bytes));
                                    id
                                } else {
                                    build_tree(
                                        rhs_lanes,
                                        lanes,
                                        lane_bytes,
                                        width,
                                        ld_kind,
                                        depth + 1,
                                        insts,
                                        def_in_bb,
                                        claimed,
                                        const_i32,
                                        const_i64,
                                        total_uses,
                                        has_dom_bc,
                                        nodes,
                                        node_cache,
                                        tree_load_idxs,
                                        tree_uses,
                                        n_vec_loads,
                                        n_vec_alu,
                                    )?
                                };
                                (aid, bid)
                            } else if comm && all_val_rhs {
                                // Try swapping commutative operands on lanes 1..lanes if needed
                                // is unnecessary for uniform trees, but try swapping ALL lanes
                                // `(rhs_lanes, lhs_lanes)`? No, swapping all lanes gives the same
                                // failure on `lhs_lanes`. Only partial swaps could help; bail cleanly.
                                return None;
                            } else {
                                return None;
                            };
                            *n_vec_alu += 1;
                            let id = nodes.len();
                            nodes.push(IntSlpNode::Bin {
                                op: bop,
                                a: a_id,
                                b: b_id,
                            });
                            node_cache.insert(lanes_vals, id);
                            Some(id)
                        }
                    }
                }

                let Some(root_id) = build_tree(
                    s_vals,
                    lanes,
                    lane_bytes,
                    width,
                    ld_kind,
                    0,
                    insts,
                    &def_in_bb,
                    &claimed,
                    &const_i32,
                    &const_i64,
                    &total_uses,
                    &has_dom_bounds_check,
                    &mut nodes,
                    &mut node_cache,
                    &mut tree_load_idxs,
                    &mut tree_uses,
                    &mut n_vec_loads,
                    &mut n_vec_alu,
                ) else {
                    continue;
                };

                // Profitability: require at least one vectorized load pack or ALU op (avoid packing
                // unrelated scalars just to store them).
                if n_vec_loads == 0 && n_vec_alu == 0 {
                    continue;
                }

                // Verify store-pack delaying to `s_max` preserves exact aliasing & trap order.
                let mut store_ok = true;
                for l in 0..lanes {
                    let s_l_idx = s_idxs[l];
                    let s_l_off = s0.off + (l as u64) * lane_bytes;
                    for (m, min_inst) in insts.iter().enumerate().take(s_max).skip(s_l_idx + 1) {
                        if s_idxs[..lanes].contains(&m) || tree_load_idxs.contains(&m) {
                            continue;
                        }
                        match min_inst.op {
                            Op::Load {
                                kind: lk,
                                addr: la,
                                offset: lo,
                                checked: true,
                            } => {
                                if la != s0.addr
                                    || !range_disjoint(lo, lk.bytes(), s_l_off, lane_bytes)
                                {
                                    store_ok = false;
                                    break;
                                }
                            }
                            Op::Store {
                                kind: sk,
                                addr: sa,
                                offset: soff,
                                checked: true,
                                ..
                            } => {
                                if sa != s0.addr
                                    || !range_disjoint(soff, sk.bytes(), s_l_off, lane_bytes)
                                {
                                    store_ok = false;
                                    break;
                                }
                            }
                            op if is_non_trapping_mem_free(op) => {}
                            _ => {
                                store_ok = false;
                                break;
                            }
                        }
                    }
                    if !store_ok {
                        break;
                    }
                }
                if !store_ok {
                    continue;
                }

                // Determine whether a single `Store(V128)` is 100% trap-exact (no partial-write
                // difference on OOB): true if all stores are already `checked: true`, or an earlier
                // dominating access covers `[s0.off, s0.off + 16)`, or one of this tree's hoisted
                // `Load(V128)`s already checked `s0.addr` up to `>= s0.off + 16` with no intervening
                // `MemGrow`/`Call`!
                let mut store_in_bounds = s_checked[..lanes].iter().all(|&c| c)
                    || has_dom_bounds_check(s0.addr, s0.off + 16, s_min);
                if !store_in_bounds {
                    for node in &nodes {
                        if let IntSlpNode::LoadPack {
                            addr: la,
                            base_off: lo,
                            place_at,
                            ..
                        } = *node
                            && la == s0.addr
                            && lo + 16 >= s0.off + 16
                            && place_at < s_max
                            && !insts[place_at..s_max].iter().any(|ins| {
                                matches!(
                                    ins.op,
                                    Op::MemGrow(_)
                                        | Op::MemGrowIdx { .. }
                                        | Op::Call { .. }
                                        | Op::CallIndirect { .. }
                                )
                            })
                        {
                            store_in_bounds = true;
                            break;
                        }
                    }
                }
                // For `V128StoreLane` fallback (unchecked separate write-only `dst`), only transform
                // when we vectorized at least one ALU op (so we still strictly cut instruction count).
                if !store_in_bounds && n_vec_alu == 0 {
                    continue;
                }

                // Check value-count headroom before emitting.
                if base_val_len + new_val_tys.len() + nodes.len() + 8 > MAX_IR_VALS_PER_FN {
                    break;
                }

                // Mark stores and loads claimed so overlapping seeds in this block do not conflict.
                for l in 0..lanes {
                    claimed[s_idxs[l]] = true;
                    remove_idxs.insert(s_idxs[l]);
                }
                for &li in &tree_load_idxs {
                    claimed[li] = true;
                    remove_idxs.insert(li);
                }

                let mut alloc_val = |ty: Ty| -> Val {
                    let v = Val((base_val_len + new_val_tys.len()) as u32);
                    new_val_tys.push(ty);
                    v
                };

                let mut node_vals: Vec<Val> = vec![Val(0); nodes.len()];
                let mut tail_insts: Vec<Inst> = Vec::with_capacity(nodes.len() + lanes);

                for (nid, node) in nodes.iter().enumerate() {
                    match *node {
                        IntSlpNode::LoadPack {
                            addr,
                            base_off,
                            lane_vals,
                            checked,
                            place_at,
                        } => {
                            let vec_v = alloc_val(Ty::V128);
                            node_vals[nid] = vec_v;
                            let mut ld_emit = vec![Inst {
                                res: Some(vec_v),
                                op: Op::Load {
                                    kind: LoadKind::V128,
                                    addr,
                                    offset: base_off,
                                    checked,
                                },
                            }];
                            for (lane, &lv) in lane_vals[..lanes].iter().enumerate() {
                                let ext_uses = total_uses
                                    .get(lv.0 as usize)
                                    .copied()
                                    .unwrap_or(0)
                                    .saturating_sub(tree_uses.get(&lv).copied().unwrap_or(0));
                                if ext_uses > 0 {
                                    ld_emit.push(Inst {
                                        res: Some(lv),
                                        op: Op::V128ExtractLane {
                                            kind: width.lane_kind(),
                                            v: vec_v,
                                            lane: lane as u8,
                                        },
                                    });
                                }
                            }
                            insert_before.push((place_at, ld_emit));
                        }
                        IntSlpNode::ConstVec(bytes) => {
                            let cidx = (base_const_len + new_v128_consts.len()) as u32;
                            new_v128_consts.push(bytes);
                            let v = alloc_val(Ty::V128);
                            node_vals[nid] = v;
                            tail_insts.push(Inst {
                                res: Some(v),
                                op: Op::ConstV128(cidx),
                            });
                        }
                        IntSlpNode::Splat(sv) => {
                            let v = alloc_val(Ty::V128);
                            node_vals[nid] = v;
                            tail_insts.push(Inst {
                                res: Some(v),
                                op: Op::V128Splat {
                                    kind: width.splat_kind(),
                                    val: sv,
                                },
                            });
                        }
                        IntSlpNode::Un { op, a } => {
                            let v = alloc_val(Ty::V128);
                            node_vals[nid] = v;
                            tail_insts.push(Inst {
                                res: Some(v),
                                op: Op::V128Un {
                                    op,
                                    a: node_vals[a],
                                },
                            });
                        }
                        IntSlpNode::Bin { op, a, b } => {
                            let v = alloc_val(Ty::V128);
                            node_vals[nid] = v;
                            tail_insts.push(Inst {
                                res: Some(v),
                                op: Op::V128Bin {
                                    op,
                                    a: node_vals[a],
                                    b: node_vals[b],
                                },
                            });
                        }
                        IntSlpNode::Shift {
                            op,
                            v: src_id,
                            shift_val,
                            shift_imm,
                        } => {
                            let sh_i32 = if let Some(imm) = shift_imm {
                                let sv = alloc_val(Ty::I32);
                                tail_insts.push(Inst {
                                    res: Some(sv),
                                    op: Op::ConstI32(imm),
                                });
                                sv
                            } else {
                                let sv = shift_val.unwrap();
                                match width {
                                    IntSlpWidth::I32x4 => sv,
                                    IntSlpWidth::I64x2 => {
                                        let w = alloc_val(Ty::I32);
                                        tail_insts.push(Inst {
                                            res: Some(w),
                                            op: Op::I32WrapI64(sv),
                                        });
                                        w
                                    }
                                }
                            };
                            let v = alloc_val(Ty::V128);
                            node_vals[nid] = v;
                            tail_insts.push(Inst {
                                res: Some(v),
                                op: Op::V128Shift {
                                    op,
                                    v: node_vals[src_id],
                                    shift: sh_i32,
                                },
                            });
                        }
                    }
                }

                let root_vec = node_vals[root_id];
                if store_in_bounds {
                    tail_insts.push(Inst {
                        res: None,
                        op: Op::Store {
                            kind: StoreKind::V128,
                            addr: s0.addr,
                            val: root_vec,
                            offset: s0.off,
                            checked: true,
                        },
                    });
                } else {
                    // Emit lane stores in exact original store program order to preserve exact
                    // partial-write-before-trap behavior on OOB.
                    let mut order: [(usize, usize); 4] = [(0, 0); 4];
                    for (l, slot) in order[..lanes].iter_mut().enumerate() {
                        *slot = (s_idxs[l], l);
                    }
                    order[..lanes].sort_unstable_by_key(|&(idx, _)| idx);
                    for &(_, lane) in &order[..lanes] {
                        tail_insts.push(Inst {
                            res: None,
                            op: Op::V128StoreLane {
                                width: lane_bytes as u8,
                                addr: s0.addr,
                                vec: root_vec,
                                offset: s0.off + (lane as u64) * lane_bytes,
                                lane: lane as u8,
                                checked: s_checked[lane],
                            },
                        });
                    }
                }
                replace_at.insert(s_max, tail_insts);
            }

            if !replace_at.is_empty() {
                ir.val_tys.extend(&new_val_tys);
                const_i32.resize(ir.val_tys.len(), None);
                const_i64.resize(ir.val_tys.len(), None);
                total_uses.resize(ir.val_tys.len(), 0);
                ir.v128_consts.extend(new_v128_consts);

                let mut before_map: HashMap<usize, Vec<Inst>> = fx_map_cap(insert_before.len());
                for (pos, ins) in insert_before {
                    before_map.entry(pos).or_default().extend(ins);
                }

                let old = std::mem::take(&mut ir.blocks[bi].insts);
                let mut rebuilt = Vec::with_capacity(old.len() + 16);
                for (idx, inst) in old.into_iter().enumerate() {
                    if let Some(pre) = before_map.remove(&idx) {
                        rebuilt.extend(pre);
                    }
                    if let Some(rep) = replace_at.remove(&idx) {
                        rebuilt.extend(rep);
                    } else if !remove_idxs.contains(&idx) {
                        rebuilt.push(inst);
                    }
                }
                ir.blocks[bi].insts = rebuilt;
                changed_any = true;
            }
        }
    }

    changed_any
}
