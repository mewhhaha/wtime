//! Keep the upper halves of invariant byte-mask operands live in short native loops.

use crate::x64::ir::{ByteMaskCombine, CmpBranchKind, Inst, IntBinOp, IrFunc, Op, Term};
use crate::x64::module::CompileBudget;
use crate::x64::opt::CfgDom;
use crate::x64::regalloc::{AllocResult, Loc};
use std::collections::HashMap;

// Plan in-place expansion of the upper lanes on entries to a short,
// integer-only cycle. A side path may clobber the upper lanes and will then
// rebuild them on its edge back. The lower halves remain the original SSA
// values throughout, with their ordinary register allocation and ABI.
#[derive(Default)]
pub(super) struct WideMaskPlan {
    pub(super) ready: Vec<bool>,
    pub(super) seed: Vec<u16>,
}

pub(super) fn reuse_wide_mask_registers(
    ir: &IrFunc,
    alloc: &AllocResult,
    budget: Option<&CompileBudget>,
) -> Result<WideMaskPlan, String> {
    if !ir.blocks.iter().any(|block| block.is_loop_header) {
        return Ok(WideMaskPlan::default());
    }
    let masks: Vec<_> = alloc
        .block_order
        .iter()
        .filter_map(|&id| {
            let mut masks = ir.blocks[id as usize]
                .insts
                .iter()
                .filter_map(|inst| match inst.op {
                    Op::Avx2ByteMask32 {
                        combine,
                        vec_a,
                        vec_b,
                        ..
                    } => Some((
                        vec_a,
                        if combine == ByteMaskCombine::None {
                            vec_a
                        } else {
                            vec_b
                        },
                    )),
                    _ => None,
                });
            let (a, b) = masks.next()?;
            if masks.next().is_some() {
                return None;
            }
            let (Loc::Xmm(x), Loc::Xmm(y)) = (alloc.locs[a.0 as usize], alloc.locs[b.0 as usize])
            else {
                return None;
            };
            if x.id() >= 14 || y.id() >= 14 {
                return None;
            }
            Some((id, a, b, (1 << x.id()) | (1 << y.id())))
        })
        .collect();
    if masks.is_empty() {
        return Ok(WideMaskPlan::default());
    }
    let dom = CfgDom::compute_with_budget(ir, budget)?;
    let mut defs = vec![None; ir.val_tys.len()];
    for &id in &alloc.block_order {
        let bb = &ir.blocks[id as usize];
        for &param in &bb.params {
            defs[param.0 as usize] = Some(id);
        }
        for inst in &bb.insts {
            if let Some(res) = inst.res {
                defs[res.0 as usize] = Some(id);
            }
        }
    }
    let safe_edges = |id| {
        matches!(
            ir.blocks[id as usize].term,
            Term::Jump { .. }
                | Term::BranchIf { .. }
                | Term::CmpBranch {
                    kind: CmpBranchKind::I32(_)
                        | CmpBranchKind::I32Imm(..)
                        | CmpBranchKind::I64(_)
                        | CmpBranchKind::I64Imm(..),
                    ..
                }
        ) && dom.succs(id).iter().all(|&target| {
            ir.blocks[target as usize]
                .params
                .iter()
                .all(|param| ir.val_tys[param.0 as usize].is_gp())
        })
    };
    let mut plan = WideMaskPlan {
        ready: vec![false; ir.blocks.len()],
        seed: vec![0; ir.blocks.len()],
    };
    for (body, a, b, regs) in masks {
        if let Some(budget) = budget {
            budget.check_deadline()?;
        }
        let (Some(a_def), Some(b_def)) = (defs[a.0 as usize], defs[b.0 as usize]) else {
            continue;
        };
        let [head] = dom.preds(body) else { continue };
        let head = *head;
        if head == body || !ir.blocks[head as usize].is_loop_header {
            continue;
        }
        let latch = dom
            .succs(body)
            .iter()
            .copied()
            .find(|&next| next == head || (next != body && dom.succs(next).contains(&head)));
        let Some(latch) = latch else { continue };
        let cycle = [head, body, latch];
        if cycle.contains(&0) || cycle.contains(&a_def) || cycle.contains(&b_def) {
            continue;
        }
        // The mask operation uses only the reserved SIMD scratch registers.
        // Integer operations and integer edge moves preserve the other YMM registers.
        if !cycle.iter().all(|&id| {
            safe_edges(id)
                && ir.blocks[id as usize]
                    .insts
                    .iter()
                    .all(|inst| match inst.op {
                        Op::I32Bin(op, ..)
                        | Op::I32BinImm(op, ..)
                        | Op::I64Bin(op, ..)
                        | Op::I64BinImm(op, ..) => matches!(
                            op,
                            IntBinOp::Add
                                | IntBinOp::Sub
                                | IntBinOp::And
                                | IntBinOp::Or
                                | IntBinOp::Xor
                        ),
                        Op::ConstI32(_) | Op::ConstI64(_) | Op::Avx2ByteMask32 { .. } => true,
                        _ => false,
                    })
        }) {
            continue;
        }
        // Seed all entries, including retries from an inner candidate loop.
        let entries: Vec<_> = cycle
            .iter()
            .flat_map(|&id| dom.preds(id))
            .copied()
            .filter(|id| !cycle.contains(id))
            .collect();
        if entries.is_empty()
            || entries.iter().any(|&entry| {
                !safe_edges(entry) || !dom.dominates(a_def, entry) || !dom.dominates(b_def, entry)
            })
        {
            continue;
        }
        plan.ready[body as usize] = true;
        for entry in entries {
            plan.seed[entry as usize] |= regs;
        }
    }
    Ok(plan)
}

// Keep the latch-to-guard edge as fallthrough when the loop's adjacent body and
// latch form a short trace. The guard can branch directly back into this trace.
pub(super) fn bottom_guard_order(
    ir: &IrFunc,
    original: &[u32],
    wide: &[bool],
) -> Option<(Vec<u32>, HashMap<u32, Term>)> {
    if !wide.iter().any(|&ready| ready) {
        return None;
    }
    let mut guard_after_latch = HashMap::new();
    let mut guards = HashMap::new();
    for (index, pair) in original.windows(2).enumerate() {
        let [body_id, latch_id] = [pair[0], pair[1]];
        if !wide[body_id as usize] {
            continue;
        }
        let body = &ir.blocks[body_id as usize];
        let latch = &ir.blocks[latch_id as usize];
        let reaches = |term: Term, id| match term {
            Term::Jump { target, .. } => target.0 == id,
            Term::BranchIf {
                then_bb, else_bb, ..
            }
            | Term::CmpBranch {
                then_bb, else_bb, ..
            } => then_bb.0 == id || else_bb.0 == id,
            _ => false,
        };
        if body.preds != 1 || body.is_loop_header || !reaches(body.term, latch_id) {
            continue;
        }
        let latch_targets = match latch.term {
            Term::Jump { target, .. } => [target.0, target.0],
            Term::BranchIf {
                then_bb, else_bb, ..
            }
            | Term::CmpBranch {
                then_bb, else_bb, ..
            } => [then_bb.0, else_bb.0],
            _ => continue,
        };
        for guard_id in latch_targets {
            let guard = &ir.blocks[guard_id as usize];
            if guards.contains_key(&guard_id)
                || guard_id == 0
                || !guard.is_loop_header
                || !original[..index].contains(&guard_id)
            {
                continue;
            }
            let [
                Inst {
                    res: Some(result),
                    op: Op::I32BinImm(IntBinOp::Add | IntBinOp::Sub, _, _),
                },
            ] = guard.insts.as_slice()
            else {
                continue;
            };
            let Term::CmpBranch {
                kind: CmpBranchKind::I32(kind),
                a,
                b,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } = guard.term
            else {
                continue;
            };
            if *result != a && *result != b {
                continue;
            }
            if then_bb.0 == body_id && else_bb.0 != latch_id && else_bb.0 != body_id {
                guards.insert(guard_id, guard.term);
            } else if else_bb.0 == body_id && then_bb.0 != latch_id && then_bb.0 != body_id {
                guards.insert(
                    guard_id,
                    Term::CmpBranch {
                        kind: CmpBranchKind::I32(kind.invert_int()),
                        a,
                        b,
                        then_bb: else_bb,
                        then_args: else_args,
                        else_bb: then_bb,
                        else_args: then_args,
                    },
                );
            } else {
                continue;
            }
            guard_after_latch.insert(latch_id, guard_id);
            break;
        }
    }
    if guards.is_empty() {
        return None;
    }
    let mut order = Vec::with_capacity(original.len());
    for &id in original {
        if !guards.contains_key(&id) {
            order.push(id);
        }
        if let Some(&next) = guard_after_latch.get(&id) {
            order.push(next);
        }
    }
    debug_assert_eq!(order.len(), original.len());
    Some((order, guards))
}
