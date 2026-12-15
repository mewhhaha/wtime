//! Preheader-guarded variable-step loop versioning for read-only host memories (`squid:host_ro`).
//!
//! Recognizes loops guarded by one or more dominating unsigned cursor checks
//! (`cursor <=u limit` or `cursor <u limit`, where `limit` is loop-invariant) whose
//! `Op::LoadMem { mem, checked: false, .. }` addresses are bounded sums of
//! `cursor + opt_inv_base + [0..=extra_max]` (with `extra_max` derived from constants,
//! `ctz`/`clz`/`popcnt`, `bitmask`, `and`, `shr_u`, `shl`, and `AddScaled`).
//!
//! Emits a preheader dispatch block checking `(uint64_t)(uint32_t)limit + base + max_span
//! <= MemByteLen(mem)` once before entering a cloned fast loop with `checked: true`.
//! Since `host_ro` memory length is immutable across an entire guest call, calls inside
//! cold branches of the loop do not invalidate the guard.

use super::super::cfg::{LoopMembers, remap_op_uses_map, rewrite_op_uses, rewrite_term_uses};
use super::super::{CfgDom, HashMap, HashSet, Res, fx_map, fx_map_cap, fx_set};
use crate::x64::ir::{
    Block, BlockId, CmpBranchKind, CmpOp, Inst, IntBinOp, IrFunc, LoadKind, Op, Term, Ty, Val,
    ValRange,
};
use crate::x64::module::{
    CompileBudget, MAX_BLOCKS_PER_FN, MAX_IR_VALS_PER_FN, MAX_VAL_POOL_PER_FN, X64Module,
};
use std::collections::BTreeSet;

const HOST_RO_MAX_BLOCKS: usize = 64;
const HOST_RO_MAX_INSTS: usize = 768;
const HOST_RO_MAX_PER_FN: usize = 4;
const HOST_RO_MAX_GUARDS: usize = 6;

#[derive(Clone, Copy)]
struct CursorGuard {
    cursor: Val,
    limit: Val,
    /// True when guard is `cursor <u limit` (so `cursor <= limit - 1` when entered).
    strict: bool,
    /// Block entered when the guard passes (dominates all loads guarded by this check).
    guarded_bb: u32,
}

#[derive(Clone, Copy)]
struct AddrDecomp {
    cursor: Option<Val>,
    inv_base: Option<Val>,
    extra_max: u64,
}

impl AddrDecomp {
    fn bounded(max: u64) -> Self {
        Self {
            cursor: None,
            inv_base: None,
            extra_max: max,
        }
    }

    fn combine(self, other: Self) -> Option<Self> {
        let cursor = match (self.cursor, other.cursor) {
            (None, c) | (c, None) => c,
            (Some(_), Some(_)) => return None,
        };
        let inv_base = match (self.inv_base, other.inv_base) {
            (None, b) | (b, None) => b,
            (Some(_), Some(_)) => return None,
        };
        let extra_max = self.extra_max.checked_add(other.extra_max)?;
        Some(Self {
            cursor,
            inv_base,
            extra_max,
        })
    }
}

/// Check if a specific outgoing edge from `src_bb` to `target_bb` enforces
/// `edge_val <=u limit` (or `<u limit`) for some loop-invariant `limit`.
fn extract_edge_guard(
    src_bb: u32,
    target_bb: u32,
    edge_val: Val,
    ir: &IrFunc,
    body_set: &LoopMembers,
    def_block: &[u32],
    def_op: &[Option<Op>],
) -> Option<(Val, bool)> {
    let is_inv = |v: Val| -> bool {
        let db = def_block[v.0 as usize];
        db == u32::MAX || !body_set.contains(&db)
    };
    let normalize = |op: CmpOp, lhs: Val, rhs: Val, take_then: bool| -> Option<(Val, bool)> {
        let eff = if take_then { op } else { op.invert_int() };
        match eff {
            CmpOp::LeU if lhs == edge_val && is_inv(rhs) => Some((rhs, false)),
            CmpOp::LtU if lhs == edge_val && is_inv(rhs) => Some((rhs, true)),
            CmpOp::GeU if rhs == edge_val && is_inv(lhs) => Some((lhs, false)),
            CmpOp::GtU if rhs == edge_val && is_inv(lhs) => Some((lhs, true)),
            _ => None,
        }
    };
    let bb = &ir.blocks[src_bb as usize];
    match bb.term {
        Term::CmpBranch {
            kind: CmpBranchKind::I32(op),
            a,
            b,
            then_bb,
            else_bb,
            ..
        } if (then_bb.0 == target_bb) ^ (else_bb.0 == target_bb) => {
            normalize(op, a, b, then_bb.0 == target_bb)
        }
        Term::BranchIf {
            cond,
            then_bb,
            else_bb,
            ..
        } if (then_bb.0 == target_bb) ^ (else_bb.0 == target_bb) => {
            let Some(Op::I32Cmp(op, a, b)) = def_op[cond.0 as usize] else {
                return None;
            };
            normalize(op, a, b, then_bb.0 == target_bb)
        }
        _ => None,
    }
}

/// Extract a cursor guard `(cursor, limit, strict, cont_bb)` from a block terminator
/// where one successor exits `body_set` and the other stays inside `body_set`.
fn extract_guard(
    bb_id: u32,
    ir: &IrFunc,
    body_set: &LoopMembers,
    def_block: &[u32],
    def_op: &[Option<Op>],
) -> Option<CursorGuard> {
    let is_inv = |v: Val| -> bool {
        let db = def_block[v.0 as usize];
        db == u32::MAX || !body_set.contains(&db)
    };
    let normalize = |op: CmpOp, lhs: Val, rhs: Val, then_in: bool| -> Option<(Val, Val, bool)> {
        // Flip comparison when the in-loop branch is the `else` edge.
        let eff = if then_in { op } else { op.invert_int() };
        match eff {
            CmpOp::LeU => is_inv(rhs).then_some((lhs, rhs, false)),
            CmpOp::LtU => is_inv(rhs).then_some((lhs, rhs, true)),
            CmpOp::GeU => is_inv(lhs).then_some((rhs, lhs, false)),
            CmpOp::GtU => is_inv(lhs).then_some((rhs, lhs, true)),
            _ => None,
        }
    };

    let bb = &ir.blocks[bb_id as usize];
    match bb.term {
        Term::CmpBranch {
            kind: CmpBranchKind::I32(op),
            a,
            b,
            then_bb,
            else_bb,
            ..
        } => {
            let then_in = body_set.contains(&then_bb.0);
            let else_in = body_set.contains(&else_bb.0);
            if then_in == else_in {
                return None;
            }
            let (cursor, limit, strict) = normalize(op, a, b, then_in)?;
            let guarded_bb = if then_in { then_bb.0 } else { else_bb.0 };
            Some(CursorGuard {
                cursor,
                limit,
                strict,
                guarded_bb,
            })
        }
        Term::BranchIf {
            cond,
            then_bb,
            else_bb,
            ..
        } => {
            let then_in = body_set.contains(&then_bb.0);
            let else_in = body_set.contains(&else_bb.0);
            if then_in == else_in {
                return None;
            }
            let (op, a, b) = match def_op[cond.0 as usize] {
                Some(Op::I32Cmp(op, a, b)) => (op, a, b),
                _ => return None,
            };
            let (cursor, limit, strict) = normalize(op, a, b, then_in)?;
            let guarded_bb = if then_in { then_bb.0 } else { else_bb.0 };
            Some(CursorGuard {
                cursor,
                limit,
                strict,
                guarded_bb,
            })
        }
        _ => None,
    }
}

/// Decompose an `I32` address expression into `opt_cursor + opt_inv_base + [0..=extra_max]`.
fn decompose_addr(
    v: Val,
    depth: u8,
    guards: &[CursorGuard],
    body_set: &LoopMembers,
    val_tys: &[Ty],
    def_block: &[u32],
    def_op: &[Option<Op>],
) -> Option<AddrDecomp> {
    if depth > 12 || val_tys[v.0 as usize] != Ty::I32 {
        return None;
    }
    if guards.iter().any(|g| g.cursor == v) {
        return Some(AddrDecomp {
            cursor: Some(v),
            inv_base: None,
            extra_max: 0,
        });
    }
    let db = def_block[v.0 as usize];
    let is_inv = db == u32::MAX || !body_set.contains(&db);
    match def_op[v.0 as usize] {
        Some(Op::ConstI32(c)) => Some(AddrDecomp::bounded(u64::from(c as u32))),
        Some(Op::Copy(src)) => {
            decompose_addr(src, depth + 1, guards, body_set, val_tys, def_block, def_op)
        }
        Some(Op::Select { a: t, b: f, .. } | Op::CmpSelect { tv: t, fv: f, .. }) => {
            let dt = decompose_addr(t, depth + 1, guards, body_set, val_tys, def_block, def_op)?;
            let df = decompose_addr(f, depth + 1, guards, body_set, val_tys, def_block, def_op)?;
            if dt.cursor == df.cursor && dt.inv_base == df.inv_base {
                Some(AddrDecomp {
                    cursor: dt.cursor,
                    inv_base: dt.inv_base,
                    extra_max: dt.extra_max.max(df.extra_max),
                })
            } else {
                None
            }
        }
        Some(Op::I32Clz(_) | Op::I32Ctz(_) | Op::I32Popcnt(_)) => Some(AddrDecomp::bounded(32)),
        Some(Op::I32Eqz(_) | Op::I64Eqz(_) | Op::I32Cmp(..) | Op::I32CmpImm(..)) => {
            Some(AddrDecomp::bounded(1))
        }
        Some(Op::V128ToI32 { op, .. }) => match op {
            0xfd53 | 0xfd63 | 0xfd83 | 0xfda3 | 0xfdc3 => Some(AddrDecomp::bounded(1)),
            0xfd64 => Some(AddrDecomp::bounded(65535)),
            0xfd84 => Some(AddrDecomp::bounded(255)),
            0xfda4 => Some(AddrDecomp::bounded(15)),
            0xfdc4 => Some(AddrDecomp::bounded(3)),
            _ => None,
        },
        Some(Op::Load { kind, .. } | Op::LoadMem { kind, .. }) => match kind {
            LoadKind::I32Load8U => Some(AddrDecomp::bounded(255)),
            LoadKind::I32Load16U => Some(AddrDecomp::bounded(65535)),
            _ if is_inv => Some(AddrDecomp {
                cursor: None,
                inv_base: Some(v),
                extra_max: 0,
            }),
            _ => None,
        },
        Some(Op::I32BinImm(IntBinOp::And, lhs, imm)) => {
            let mask = u64::from(imm as u32);
            let lhs_max =
                decompose_addr(lhs, depth + 1, guards, body_set, val_tys, def_block, def_op)
                    .filter(|d| d.cursor.is_none() && d.inv_base.is_none())
                    .map_or(mask, |d| d.extra_max.min(mask));
            Some(AddrDecomp::bounded(lhs_max))
        }
        Some(Op::I32Bin(IntBinOp::And, lhs, rhs)) => {
            let l = decompose_addr(lhs, depth + 1, guards, body_set, val_tys, def_block, def_op)
                .filter(|d| d.cursor.is_none() && d.inv_base.is_none())
                .map(|d| d.extra_max);
            let r = decompose_addr(rhs, depth + 1, guards, body_set, val_tys, def_block, def_op)
                .filter(|d| d.cursor.is_none() && d.inv_base.is_none())
                .map(|d| d.extra_max);
            match (l, r) {
                (Some(a), Some(b)) => Some(AddrDecomp::bounded(a.min(b))),
                (Some(a), None) | (None, Some(a)) => Some(AddrDecomp::bounded(a)),
                (None, None) => None,
            }
        }
        Some(Op::I32BinImm(IntBinOp::ShrU, lhs, imm)) => {
            let sh = (imm as u32) & 31;
            let lhs_max =
                decompose_addr(lhs, depth + 1, guards, body_set, val_tys, def_block, def_op)
                    .filter(|d| d.cursor.is_none() && d.inv_base.is_none())
                    .map_or(u64::from(u32::MAX), |d| d.extra_max);
            Some(AddrDecomp::bounded(lhs_max >> sh))
        }
        Some(Op::I32BinImm(IntBinOp::Shl, lhs, imm)) => {
            let sh = (imm as u32) & 31;
            let d = decompose_addr(lhs, depth + 1, guards, body_set, val_tys, def_block, def_op)?;
            if d.cursor.is_none()
                && d.inv_base.is_none()
                && d.extra_max <= (u64::from(u32::MAX) >> sh)
            {
                Some(AddrDecomp::bounded(d.extra_max << sh))
            } else {
                None
            }
        }
        Some(Op::I32BinImm(IntBinOp::Add, lhs, imm)) => {
            if imm < 0 {
                return None;
            }
            let d = decompose_addr(lhs, depth + 1, guards, body_set, val_tys, def_block, def_op)?;
            d.combine(AddrDecomp::bounded(imm as u64))
        }
        Some(Op::I32Bin(IntBinOp::Add, lhs, rhs)) => {
            let dl = decompose_addr(lhs, depth + 1, guards, body_set, val_tys, def_block, def_op)?;
            let dr = decompose_addr(rhs, depth + 1, guards, body_set, val_tys, def_block, def_op)?;
            dl.combine(dr)
        }
        Some(Op::AddScaled {
            is64: false,
            base,
            idx,
            shift,
            disp,
        }) => {
            if disp < 0 {
                return None;
            }
            let db_d = decompose_addr(
                base,
                depth + 1,
                guards,
                body_set,
                val_tys,
                def_block,
                def_op,
            )?;
            let di_d =
                decompose_addr(idx, depth + 1, guards, body_set, val_tys, def_block, def_op)?;
            let scaled_i = if shift == 0 {
                di_d
            } else if di_d.cursor.is_none()
                && di_d.inv_base.is_none()
                && di_d.extra_max <= (u64::from(u32::MAX) >> shift)
            {
                AddrDecomp::bounded(di_d.extra_max << shift)
            } else {
                return None;
            };
            db_d.combine(scaled_i)?
                .combine(AddrDecomp::bounded(disp as u64))
        }
        _ if is_inv => Some(AddrDecomp {
            cursor: None,
            inv_base: Some(v),
            extra_max: 0,
        }),
        _ => None,
    }
}

/// Version loops whose `host_ro` `Op::LoadMem` accesses are bounded by one or more
/// loop-entry cursor checks (`cursor <=u limit` / `cursor <u limit`).
pub(in crate::x64::opt) fn version_host_ro_loops(
    ir: &mut IrFunc,
    dom: &CfgDom,
    module: &X64Module,
    budget: Option<&CompileBudget>,
) -> Res<bool> {
    if ir.blocks.len() <= 1
        || dom.rpo.is_empty()
        || !module.extra_memories.iter().any(|em| em.host_ro)
    {
        return Ok(false);
    }

    let is_host_ro_32 = |mem: u32| -> bool {
        mem != 0
            && !module.mem_is_64(mem)
            && module
                .extra_memories
                .get((mem - 1) as usize)
                .is_some_and(|em| em.host_ro)
    };

    let has_unchecked_host_ro = |body: &[u32]| -> bool {
        body.iter().any(|&b| {
            ir.blocks[b as usize].insts.iter().any(|ins| {
                matches!(
                    ins.op,
                    Op::LoadMem {
                        mem,
                        checked: false,
                        ..
                    } if is_host_ro_32(mem)
                )
            })
        })
    };

    let loops: Vec<_> = dom
        .natural_loops()
        .iter()
        .filter(|lp| {
            lp.header != 0
                && lp.body.len() <= HOST_RO_MAX_BLOCKS
                && lp
                    .body
                    .iter()
                    .map(|&b| ir.blocks[b as usize].insts.len())
                    .sum::<usize>()
                    <= HOST_RO_MAX_INSTS
                && has_unchecked_host_ro(&lp.body)
        })
        .collect();
    if loops.is_empty() {
        return Ok(false);
    }

    let mut def_block = vec![u32::MAX; ir.val_tys.len()];
    let mut def_op: Vec<Option<Op>> = vec![None; ir.val_tys.len()];
    for (bi, bb) in ir.blocks.iter().enumerate() {
        for &p in &bb.params {
            def_block[p.0 as usize] = bi as u32;
        }
        for inst in &bb.insts {
            if let Some(r) = inst.res {
                def_block[r.0 as usize] = bi as u32;
                def_op[r.0 as usize] = Some(inst.op);
            }
            if let Op::Call { rets, .. } | Op::CallIndirect { rets, .. } = inst.op {
                for &r in ir.pool_slice(rets) {
                    def_block[r.0 as usize] = bi as u32;
                }
            }
        }
    }

    let mut versioned_any = false;
    let mut versioned_count = 0usize;
    let mut versioned_blocks: HashSet<u32> = fx_set();

    for lp in loops {
        if versioned_count >= HOST_RO_MAX_PER_FN {
            break;
        }
        if let Some(bg) = budget {
            bg.check_deadline()?;
        }
        let (hdr, body, body_set) = (lp.header, &lp.body, &lp.members);
        if body.iter().any(|b| versioned_blocks.contains(b)) {
            continue;
        }
        let outside_preds: Vec<u32> = dom
            .preds(hdr)
            .iter()
            .copied()
            .filter(|p| !body_set.contains(p))
            .collect();
        if outside_preds.len() != 1 {
            continue;
        }
        let pre = outside_preds[0];
        if versioned_blocks.contains(&pre) || !dom.dominates(pre, hdr) {
            continue;
        }
        let entry_args: ValRange = match ir.blocks[pre as usize].term {
            Term::Jump { target, args } if target.0 == hdr => args,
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
            } if (then_bb.0 == hdr) ^ (else_bb.0 == hdr) => {
                if then_bb.0 == hdr {
                    then_args
                } else {
                    else_args
                }
            }
            _ => continue,
        };

        // Ensure body has no unsupported terminators/ops for direct cloning.
        let mut clean = true;
        let mut outside_exits: BTreeSet<u32> = BTreeSet::new();
        for &bb_id in body {
            let bb = &ir.blocks[bb_id as usize];
            if matches!(
                bb.term,
                Term::BrTable { .. }
                    | Term::ReturnCall { .. }
                    | Term::ReturnCallIndirect { .. }
                    | Term::CallCatch { .. }
                    | Term::CallIndirectCatch { .. }
                    | Term::ThrowActive
            ) {
                clean = false;
                break;
            }
            if bb.insts.iter().any(|ins| {
                matches!(
                    ins.op,
                    Op::MemGrowIdx { .. }
                        | Op::ExnAlloc { .. }
                        | Op::ExnSetActive(_)
                        | Op::ExnGetActive
                        | Op::ExnClearActive
                        | Op::ExnGetTag(_)
                        | Op::ExnGetPayload { .. }
                        | Op::PgoFuncEnter(_)
                        | Op::PgoRecordCi { .. }
                ) || ins.op.is_cont_op()
            }) {
                clean = false;
                break;
            }
            bb.term.for_each_succ(&ir.br_tables, |s| {
                if !body_set.contains(&s.0) {
                    if s.0 == 0 {
                        clean = false;
                    }
                    outside_exits.insert(s.0);
                }
            });
            if !clean {
                break;
            }
        }
        if !clean {
            continue;
        }

        // Collect header-param cursor guards proven by rotated preheader + backedge checks:
        // if every incoming edge to `hdr` enforces `edge_arg[k] <=u limit` (or `<u limit`)
        // for the same loop-invariant `limit`, then `hdr.params[k]` is guarded throughout `hdr`.
        let mut guards: Vec<CursorGuard> = Vec::new();
        let hdr_preds = dom.preds(hdr);
        if !ir.blocks[hdr as usize].params.is_empty() && !hdr_preds.is_empty() {
            let mut in_edges: Vec<(u32, ValRange)> = Vec::with_capacity(hdr_preds.len());
            let mut edges_ok = true;
            for &p in hdr_preds {
                match ir.blocks[p as usize].term {
                    Term::Jump { target, args } if target.0 == hdr => in_edges.push((p, args)),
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
                    } if (then_bb.0 == hdr) ^ (else_bb.0 == hdr) => {
                        in_edges.push((
                            p,
                            if then_bb.0 == hdr {
                                then_args
                            } else {
                                else_args
                            },
                        ));
                    }
                    _ => {
                        edges_ok = false;
                        break;
                    }
                }
            }
            if edges_ok {
                let n_params = ir.blocks[hdr as usize].params.len();
                for k in 0..n_params {
                    let param = ir.blocks[hdr as usize].params[k];
                    if ir.val_tys[param.0 as usize] != Ty::I32 {
                        continue;
                    }
                    let mut common_lim: Option<Val> = None;
                    let mut all_strict = true;
                    let mut param_guarded = true;
                    let mut zero_init_edges = 0usize;
                    for &(src, args) in &in_edges {
                        let arg = ir.pool_slice(args)[k];
                        if let Some((lim, strict)) =
                            extract_edge_guard(src, hdr, arg, ir, body_set, &def_block, &def_op)
                        {
                            match common_lim {
                                None => common_lim = Some(lim),
                                Some(prev) if prev == lim => {}
                                Some(_) => {
                                    param_guarded = false;
                                    break;
                                }
                            }
                            all_strict &= strict;
                        } else if matches!(def_op[arg.0 as usize], Some(Op::ConstI32(0))) {
                            // `0 <=u limit` holds unconditionally for all `u32` limits.
                            zero_init_edges += 1;
                            all_strict = false;
                        } else {
                            param_guarded = false;
                            break;
                        }
                    }
                    if param_guarded
                        && zero_init_edges < in_edges.len()
                        && let Some(limit) = common_lim
                    {
                        guards.push(CursorGuard {
                            cursor: param,
                            limit,
                            strict: all_strict,
                            guarded_bb: hdr,
                        });
                    }
                }
            }
        }

        // Collect the linear chain of dominating top-tested cursor guards starting at `hdr`.
        let mut cur_guard_bb = hdr;
        let mut seen_guard_bbs: HashSet<u32> = fx_set();
        while seen_guard_bbs.insert(cur_guard_bb) && guards.len() < 4 {
            let Some(g) = extract_guard(cur_guard_bb, ir, body_set, &def_block, &def_op) else {
                break;
            };
            let next_bb = g.guarded_bb;
            if !guards.iter().any(|old| old.cursor == g.cursor) {
                guards.push(g);
            }
            // Continue only if `next_bb` is uniquely entered from `cur_guard_bb`
            // (so `cur_guard_bb` dominates `next_bb` and the next guard).
            let next_preds = dom.preds(next_bb);
            if next_preds.len() == 1 && next_preds[0] == cur_guard_bb {
                cur_guard_bb = next_bb;
            } else {
                break;
            }
        }
        if guards.is_empty() {
            continue;
        }

        // Prove `Op::LoadMem { mem, checked: false, .. }` accesses dominated by a cursor guard.
        let mut proven_loads: HashSet<(u32, usize)> = fx_set();
        // Guard table keyed by `(mem, limit, inv_base)` -> worst-case `max_span`.
        let mut guard_reqs: HashMap<(u32, Val, Option<Val>), u64> = fx_map();
        for &bb_id in body {
            for (ii, inst) in ir.blocks[bb_id as usize].insts.iter().enumerate() {
                let Op::LoadMem {
                    mem,
                    kind,
                    addr,
                    offset,
                    checked: false,
                } = inst.op
                else {
                    continue;
                };
                if !is_host_ro_32(mem) {
                    continue;
                }
                let Some(d) =
                    decompose_addr(addr, 0, &guards, body_set, &ir.val_tys, &def_block, &def_op)
                else {
                    continue;
                };
                let Some(cursor) = d.cursor else {
                    continue;
                };
                let Some(g) = guards
                    .iter()
                    .find(|g| g.cursor == cursor && dom.dominates(g.guarded_bb, bb_id))
                else {
                    continue;
                };
                let Some(raw_span) = d
                    .extra_max
                    .checked_add(offset)
                    .and_then(|x| x.checked_add(kind.bytes()))
                else {
                    continue;
                };
                let span = if g.strict {
                    raw_span.saturating_sub(1)
                } else {
                    raw_span
                };
                if span > i32::MAX as u64 {
                    continue;
                }
                let entry = guard_reqs.entry((mem, g.limit, d.inv_base)).or_insert(0);
                *entry = (*entry).max(span);
                proven_loads.insert((bb_id, ii));
            }
        }
        if proven_loads.is_empty() || guard_reqs.len() > HOST_RO_MAX_GUARDS {
            continue;
        }

        // Check for values defined inside `body_set` that are used outside `body_set`.
        let single_exit_bb = (outside_exits.len() == 1)
            .then(|| *outside_exits.iter().next().unwrap())
            .filter(|&ex| {
                !versioned_blocks.contains(&ex)
                    && dom.preds(ex).iter().all(|p| body_set.contains(p))
            });
        let mut promoted_vals: Vec<Val> = Vec::new();
        let mut rewrite_blocks: Vec<usize> = Vec::new();
        let mut outside_ok = true;
        for b_idx in 0..ir.blocks.len() {
            if body_set.contains(&(b_idx as u32)) {
                continue;
            }
            let mut block_uses_body = false;
            let mut check_v = |v: Val| {
                if !outside_ok {
                    return;
                }
                let db = def_block[v.0 as usize];
                if db != u32::MAX && body_set.contains(&db) {
                    let Some(ex) = single_exit_bb else {
                        outside_ok = false;
                        return;
                    };
                    if !dom.dominates(db, ex) || !dom.dominates(ex, b_idx as u32) {
                        outside_ok = false;
                        return;
                    }
                    block_uses_body = true;
                    if !promoted_vals.contains(&v) {
                        promoted_vals.push(v);
                    }
                }
            };
            for inst in &ir.blocks[b_idx].insts {
                inst.op.for_each_use(&ir.val_pool, &mut check_v);
            }
            ir.blocks[b_idx]
                .term
                .for_each_use(&ir.val_pool, &ir.br_tables, &mut check_v);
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

        // Budget check before mutating IR.
        let added_vals: usize = body
            .iter()
            .map(|&b| {
                ir.blocks[b as usize].params.len()
                    + ir.blocks[b as usize]
                        .insts
                        .iter()
                        .map(|ins| {
                            usize::from(ins.res.is_some())
                                + match ins.op {
                                    Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                                        rets.len as usize
                                    }
                                    _ => 0,
                                }
                        })
                        .sum::<usize>()
            })
            .sum();
        let est_guard_blocks = guard_reqs.len();
        let est_guard_vals = guard_reqs.len() * 6 + promoted_vals.len();
        if ir.blocks.len() + body.len() + est_guard_blocks > MAX_BLOCKS_PER_FN
            || ir.val_tys.len() + added_vals + est_guard_vals > MAX_IR_VALS_PER_FN
            || ir.val_pool.len() + 256 + (entry_args.len as usize) * (est_guard_blocks + 2)
                > MAX_VAL_POOL_PER_FN
        {
            continue;
        }

        // Promote escaping values to block params on `single_exit_bb` if needed.
        if !promoted_vals.is_empty() {
            let ex = single_exit_bb.unwrap();
            let orig_vals = ir.val_tys.len();
            let mut subst: Vec<Val> = (0..orig_vals as u32).map(Val).collect();
            for &v in &promoted_vals {
                let np = ir.push_val(ir.val_tys[v.0 as usize]);
                def_block.push(ex);
                def_op.push(None);
                ir.blocks[ex as usize].params.push(np);
                subst[v.0 as usize] = np;
                subst.push(np);
            }
            for &b_idx in &rewrite_blocks {
                let mut pool = std::mem::take(&mut ir.val_pool);
                for inst in &mut ir.blocks[b_idx].insts {
                    rewrite_op_uses(&mut inst.op, &mut pool, &subst);
                }
                rewrite_term_uses(&mut ir.blocks[b_idx].term, &mut pool, &ir.br_tables, &subst);
                ir.val_pool = pool;
            }
        }

        // Clone `body` into `fast_*` blocks with proven `LoadMem`s marked `checked: true`.
        let base_new_block = ir.blocks.len() as u32;
        let mut block_map: HashMap<u32, BlockId> = fx_map_cap(body.len());
        for (i, &old_b) in body.iter().enumerate() {
            block_map.insert(old_b, BlockId(base_new_block + i as u32));
        }
        let mut val_map: HashMap<Val, Val> = fx_map_cap(added_vals);
        let mut new_params_per_block: Vec<Vec<Val>> = Vec::with_capacity(body.len());
        for &old_b in body {
            let new_b = block_map[&old_b].0;
            let old_params = ir.blocks[old_b as usize].params.clone();
            let mut nparams = Vec::with_capacity(old_params.len());
            for p in old_params {
                let np = ir.push_val(ir.val_tys[p.0 as usize]);
                def_block.push(new_b);
                def_op.push(None);
                val_map.insert(p, np);
                nparams.push(np);
            }
            new_params_per_block.push(nparams);
            let mut old_defs = Vec::new();
            for ins in &ir.blocks[old_b as usize].insts {
                if let Some(r) = ins.res {
                    old_defs.push(r);
                }
                if let Op::Call { rets, .. } | Op::CallIndirect { rets, .. } = ins.op {
                    old_defs.extend_from_slice(ir.pool_slice(rets));
                }
            }
            for r in old_defs {
                let nr = ir.push_val(ir.val_tys[r.0 as usize]);
                def_block.push(new_b);
                def_op.push(None);
                val_map.insert(r, nr);
            }
        }

        let map_val = |v: Val| -> Val { val_map.get(&v).copied().unwrap_or(v) };
        let map_range = |ir: &mut IrFunc, r: ValRange, extra: &[Val]| -> Res<ValRange> {
            if r.len == 0 && extra.is_empty() {
                return Ok(ValRange::EMPTY);
            }
            let mut v = Vec::with_capacity((r.len as usize) + extra.len());
            for &x in ir.pool_slice(r) {
                v.push(map_val(x));
            }
            for &x in extra {
                v.push(map_val(x));
            }
            ir.push_pool(&v)
        };
        let append_range = |ir: &mut IrFunc, r: ValRange, extra: &[Val]| -> Res<ValRange> {
            if extra.is_empty() {
                return Ok(r);
            }
            let mut v = Vec::with_capacity((r.len as usize) + extra.len());
            v.extend_from_slice(ir.pool_slice(r));
            v.extend_from_slice(extra);
            ir.push_pool(&v)
        };

        let mut fast_blocks: Vec<Block> = Vec::with_capacity(body.len());
        for (bi_idx, &old_b) in body.iter().enumerate() {
            let old_insts = ir.blocks[old_b as usize].insts.clone();
            let old_term = ir.blocks[old_b as usize].term;
            let old_preds = ir.blocks[old_b as usize].preds;
            let mut fast_insts = Vec::with_capacity(old_insts.len());
            for (ii, mut inst) in old_insts.into_iter().enumerate() {
                if let Some(r) = inst.res {
                    inst.res = Some(val_map[&r]);
                }
                remap_op_uses_map(&mut inst.op, &val_map);
                match &mut inst.op {
                    Op::Call { args, rets, .. } | Op::CallIndirect { args, rets, .. } => {
                        *args = map_range(ir, *args, &[])?;
                        *rets = map_range(ir, *rets, &[])?;
                    }
                    Op::SlpWideChain { args, .. } | Op::SimdOuterLoop { args, .. } => {
                        *args = map_range(ir, *args, &[])?;
                    }
                    Op::LoadMem { checked, .. } if proven_loads.contains(&(old_b, ii)) => {
                        *checked = true;
                    }
                    _ => {}
                }
                if let Some(nr) = inst.res {
                    def_op[nr.0 as usize] = Some(inst.op);
                }
                fast_insts.push(inst);
            }

            let map_target = |t: BlockId| -> BlockId { block_map.get(&t.0).copied().unwrap_or(t) };
            let extra_for = |t: BlockId| -> &[Val] {
                if !promoted_vals.is_empty() && Some(t.0) == single_exit_bb {
                    &promoted_vals
                } else {
                    &[]
                }
            };
            let fast_term = match old_term {
                Term::Jump { target, args } => Term::Jump {
                    target: map_target(target),
                    args: map_range(ir, args, extra_for(target))?,
                },
                Term::BranchIf {
                    cond,
                    then_bb,
                    then_args,
                    else_bb,
                    else_args,
                } => Term::BranchIf {
                    cond: map_val(cond),
                    then_bb: map_target(then_bb),
                    then_args: map_range(ir, then_args, extra_for(then_bb))?,
                    else_bb: map_target(else_bb),
                    else_args: map_range(ir, else_args, extra_for(else_bb))?,
                },
                Term::CmpBranch {
                    kind,
                    a,
                    b,
                    then_bb,
                    then_args,
                    else_bb,
                    else_args,
                } => Term::CmpBranch {
                    kind,
                    a: map_val(a),
                    b: if matches!(kind, CmpBranchKind::I32Imm(..) | CmpBranchKind::I64Imm(..)) {
                        b
                    } else {
                        map_val(b)
                    },
                    then_bb: map_target(then_bb),
                    then_args: map_range(ir, then_args, extra_for(then_bb))?,
                    else_bb: map_target(else_bb),
                    else_args: map_range(ir, else_args, extra_for(else_bb))?,
                },
                Term::Return { vals } => Term::Return {
                    vals: map_range(ir, vals, &[])?,
                },
                Term::Unreachable => Term::Unreachable,
                _ => unreachable!("filtered out above"),
            };

            // Also append promoted values to slow-loop edges into `single_exit_bb`.
            if !promoted_vals.is_empty() {
                match ir.blocks[old_b as usize].term {
                    Term::Jump { target, args } if Some(target.0) == single_exit_bb => {
                        let na = append_range(ir, args, &promoted_vals)?;
                        if let Term::Jump { args, .. } = &mut ir.blocks[old_b as usize].term {
                            *args = na;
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
                        let new_then = if Some(then_bb.0) == single_exit_bb {
                            Some(append_range(ir, then_args, &promoted_vals)?)
                        } else {
                            None
                        };
                        let new_else = if Some(else_bb.0) == single_exit_bb {
                            Some(append_range(ir, else_args, &promoted_vals)?)
                        } else {
                            None
                        };
                        match &mut ir.blocks[old_b as usize].term {
                            Term::BranchIf {
                                then_args,
                                else_args,
                                ..
                            }
                            | Term::CmpBranch {
                                then_args,
                                else_args,
                                ..
                            } => {
                                if let Some(nt) = new_then {
                                    *then_args = nt;
                                }
                                if let Some(ne) = new_else {
                                    *else_args = ne;
                                }
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }

            let old_is_loop_header = ir.blocks[old_b as usize].is_loop_header;
            fast_blocks.push(Block {
                params: std::mem::take(&mut new_params_per_block[bi_idx]),
                insts: fast_insts,
                term: fast_term,
                preds: old_preds,
                is_loop_header: old_is_loop_header,
            });
        }
        let fast_hdr = block_map[&hdr];
        ir.blocks.extend(fast_blocks);

        // Build preheader guard chain checking `(u64)limit + (u64)inv_base + max_span <= MemByteLen(mem)`.
        type GuardCheck = ((u32, Val, Option<Val>), u64);
        let mut checks: Vec<GuardCheck> = guard_reqs.into_iter().collect();
        checks.sort_unstable_by_key(|&((mem, lim, base), span)| {
            (mem, lim.0, base.map_or(u32::MAX, |v| v.0), span)
        });
        let first_guard_bb = BlockId(ir.blocks.len() as u32);
        let entry_args_vec = ir.pool_slice(entry_args).to_vec();
        for (ci, ((mem, limit, inv_base), span)) in checks.iter().copied().enumerate() {
            let cur_bb = BlockId(first_guard_bb.0 + ci as u32);
            let is_last = ci + 1 == checks.len();
            let mut insts = Vec::with_capacity(6);

            let lim64 = ir.push_val(Ty::I64);
            def_block.push(cur_bb.0);
            def_op.push(Some(Op::I64ExtendI32U(limit)));
            insts.push(Inst {
                res: Some(lim64),
                op: Op::I64ExtendI32U(limit),
            });

            let mut end_v = lim64;
            if let Some(base) = inv_base {
                let base64 = ir.push_val(Ty::I64);
                def_block.push(cur_bb.0);
                def_op.push(Some(Op::I64ExtendI32U(base)));
                insts.push(Inst {
                    res: Some(base64),
                    op: Op::I64ExtendI32U(base),
                });
                let sum = ir.push_val(Ty::I64);
                let add_op = Op::I64Bin(IntBinOp::Add, end_v, base64);
                def_block.push(cur_bb.0);
                def_op.push(Some(add_op));
                insts.push(Inst {
                    res: Some(sum),
                    op: add_op,
                });
                end_v = sum;
            }
            if span != 0 {
                let with_span = ir.push_val(Ty::I64);
                let add_op = Op::I64BinImm(IntBinOp::Add, end_v, span as i32);
                def_block.push(cur_bb.0);
                def_op.push(Some(add_op));
                insts.push(Inst {
                    res: Some(with_span),
                    op: add_op,
                });
                end_v = with_span;
            }

            let mem_len = ir.push_val(Ty::I64);
            def_block.push(cur_bb.0);
            def_op.push(Some(Op::MemByteLen(mem)));
            insts.push(Inst {
                res: Some(mem_len),
                op: Op::MemByteLen(mem),
            });

            let (then_bb, then_args) = if is_last {
                (fast_hdr, ir.push_pool(&entry_args_vec)?)
            } else {
                (BlockId(cur_bb.0 + 1), ValRange::EMPTY)
            };
            let else_args = ir.push_pool(&entry_args_vec)?;
            ir.blocks.push(Block {
                params: Vec::new(),
                insts,
                term: Term::CmpBranch {
                    kind: CmpBranchKind::I64(CmpOp::LeU),
                    a: end_v,
                    b: mem_len,
                    then_bb,
                    then_args,
                    else_bb: BlockId(hdr),
                    else_args,
                },
                preds: 1,
                is_loop_header: false,
            });
        }

        // Redirect `pre -> hdr` to `pre -> first_guard_bb` (clearing edge args on `pre`).
        match &mut ir.blocks[pre as usize].term {
            Term::Jump { target, args } if target.0 == hdr => {
                *target = first_guard_bb;
                *args = ValRange::EMPTY;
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
                if then_bb.0 == hdr {
                    *then_bb = first_guard_bb;
                    *then_args = ValRange::EMPTY;
                } else if else_bb.0 == hdr {
                    *else_bb = first_guard_bb;
                    *else_args = ValRange::EMPTY;
                }
            }
            _ => unreachable!(),
        }

        versioned_blocks.insert(pre);
        for &b in body {
            versioned_blocks.insert(b);
        }
        for &ex in &outside_exits {
            versioned_blocks.insert(ex);
        }
        versioned_any = true;
        versioned_count += 1;
    }

    Ok(versioned_any)
}
