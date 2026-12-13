//! Select Store kernels for optimization and reuse expressions and memory checks in other Store bodies.

use crate::x64::ir::{
    CTX_FLAG_CLOBBERS_MEM_REGS, CTX_FLAG_TAIL_SWITCH, IntBinOp, IrFunc, Op, OptIrScratch, Val,
    optimize_ir_with_budget_and_scratch,
};
use crate::x64::module::{CompileBudget, X64Module};
use crate::x64::opt::{
    CfgDom, CfgScratch, PruneScratch, PureExpressions, prune_early_block_params_with_scratch,
};

#[derive(Default)]
pub(super) struct Scratch {
    dom: CfgDom,
    cfg: CfgScratch,
    params: PruneScratch,
    expressions: PureExpressions,
    address_adds: Vec<Option<(Val, i32)>>,
    checked_end: Vec<u64>,
    undo: Vec<(usize, u64)>,
    work: Vec<Visit>,
}

enum Visit {
    Enter(u32),
    Leave { checks: usize, expressions: usize },
}

impl Scratch {
    pub(super) fn prune(
        &mut self,
        ir: &mut IrFunc,
        module: &X64Module,
        budget: &CompileBudget,
        lowering: &mut OptIrScratch,
    ) -> Result<(), String> {
        prune_early_block_params_with_scratch(
            ir,
            Some(budget),
            &mut self.dom,
            &mut self.cfg,
            &mut self.params,
        )?;
        // Lowering already handles checks within one basic block.
        if ir.blocks.len() <= 1 {
            return Ok(());
        }
        // A successful access proves that the same SSA address is safe up to
        // its end offset. Memory can grow across a call but cannot shrink.
        // Reuse pruning's dominator tree and undo facts before visiting siblings.
        // Address additions are SSA definitions and need no rollback.
        let max_bytes = module.mem_max_bytes(0);
        let fold = module.memory64 && max_bytes < u64::MAX;
        let mut folded = false;
        if fold {
            self.address_adds.clear();
            self.address_adds.resize(ir.val_tys.len(), None);
        }
        self.expressions.reset();
        self.checked_end.clear();
        self.checked_end.resize(ir.val_tys.len(), 0);
        self.work.clear();
        self.undo.clear();
        self.work.push(Visit::Enter(0));
        while let Some(visit) = self.work.pop() {
            let block = match visit {
                Visit::Enter(b) => b,
                Visit::Leave {
                    checks,
                    expressions,
                } => {
                    self.expressions.leave(expressions);
                    for (addr, old) in self.undo.drain(checks..).rev() {
                        self.checked_end[addr] = old;
                    }
                    continue;
                }
            };
            if block.is_multiple_of(256) {
                budget.check_deadline()?;
            }
            // Canonicalize repeated address calculations before looking up
            // the checked range. Loads and stores still execute in order.
            let expressions = self.expressions.enter(ir, block, budget)?;
            self.work.push(Visit::Leave {
                checks: self.undo.len(),
                expressions,
            });
            for (i, inst) in ir.blocks[block as usize].insts.iter_mut().enumerate() {
                if i & 4095 == 4095 {
                    budget.check_deadline()?;
                }
                if fold {
                    match &mut inst.op {
                        Op::I64BinImm(IntBinOp::Add, base, k) if *k > 0 => {
                            if let Some(result) = inst.res {
                                self.address_adds[result.0 as usize] = Some((*base, *k));
                            }
                        }
                        Op::Load { addr, offset, .. } | Op::Store { addr, offset, .. } => {
                            if let Some((base, k)) = self.address_adds[addr.0 as usize]
                                && let Some(displacement) = crate::x64::opt::memory64_displacement(
                                    max_bytes,
                                    self.checked_end[base.0 as usize],
                                    k,
                                    *offset,
                                )
                            {
                                *addr = base;
                                *offset = displacement;
                                folded = true;
                            }
                        }
                        _ => {}
                    }
                }
                let (addr, end, checked) = match &mut inst.op {
                    Op::BoundsCheck { addr, end_off, .. } => (*addr, Some(*end_off), None),
                    Op::Load {
                        addr,
                        offset,
                        kind,
                        checked,
                    } => (*addr, offset.checked_add(kind.bytes()), Some(checked)),
                    Op::Store {
                        addr,
                        offset,
                        kind,
                        checked,
                        ..
                    } => (*addr, offset.checked_add(kind.bytes()), Some(checked)),
                    _ => continue,
                };
                let Some(end) = end else { continue };
                let key = addr.0 as usize;
                let prev = self.checked_end[key];
                if end > prev {
                    self.undo.push((key, prev));
                    self.checked_end[key] = end;
                } else if let Some(flag) = checked {
                    *flag = true;
                }
            }
            self.work.extend(
                self.dom
                    .dom_children(block)
                    .iter()
                    .copied()
                    .map(Visit::Enter),
            );
        }
        if folded {
            // Drop address adds whose last use was folded.
            optimize_ir_with_budget_and_scratch(ir, Some(budget), lowering)?;
        }
        Ok(())
    }
}

/// A normal Store call restores its own context before returning. Only
/// imports and functions with tail calls can return in another instance.
/// Conservatively assume all callees can clobber memory registers. If the
/// optional summary cannot be built, lowering restores context on every call.
pub(super) fn context_flags(
    bodies: &[wtime_validate::FunctionBody],
    imports: usize,
    workers: usize,
    budget: &CompileBudget,
) -> Option<std::sync::Arc<[u8]>> {
    let both = CTX_FLAG_CLOBBERS_MEM_REGS | CTX_FLAG_TAIL_SWITCH;
    super::super::parallel_try_map(imports + bodies.len(), workers, |fi| {
        let Some(i) = fi.checked_sub(imports) else {
            return Some(both);
        };
        for chunk in bodies[i].instructions.chunks(4096) {
            budget.check_deadline().ok()?;
            if chunk
                .iter()
                .any(|op| matches!(op.opcode, 0x12 | 0x13 | 0x15))
            {
                return Some(both);
            }
        }
        Some(CTX_FLAG_CLOBBERS_MEM_REGS)
    })
    .map(Into::into)
}

/// Prefer loops close to Store entry points, following direct calls first.
/// Spend any remaining budget on small loops reachable through tables.
/// This is a compilation hint. Every other body still gets checked SSA code.
pub(super) fn select_kernels(
    bodies: &[wtime_validate::FunctionBody],
    module: &X64Module,
    budget: &CompileBudget,
) -> Result<Option<Vec<bool>>, String> {
    // The optimizer uses one bit per (function, global) pair even when
    // conservative about all calls. Keep that optional table within 8 MiB.
    let functions = module.imports.len() + bodies.len();
    if functions.saturating_mul(module.globals.len().div_ceil(64)) > 1 << 20 {
        return Ok(None);
    }

    // Budget at most 1/32 of a large module. Allow one kernel in a small
    // module, and keep giant initializers off the optimizing path.
    const MAX_BODY: usize = 8192;
    let total: usize = bodies.iter().map(|b| b.instructions.len()).sum();
    let mut remaining = (total / 32).clamp(MAX_BODY, 128 * 1024);
    let mut visited = vec![false; bodies.len()];
    // Bound the number of tiny helpers that can be lowered serially
    // before scheduling the workers. Each definition enters the queue once.
    const MAX_CANDIDATES: usize = 1024;
    let mut queue = Vec::new();
    let mut selected = vec![false; bodies.len()];
    let mut found_kernel = false;
    let mut enqueue = |queue: &mut Vec<usize>, func: usize| {
        if queue.len() < MAX_CANDIDATES
            && let Some(i) = func.checked_sub(module.imports.len())
            && let Some(seen) = visited.get_mut(i)
            && !*seen
        {
            *seen = true;
            queue.push(i);
        }
    };
    for &(_, func) in &module.exported_funcs {
        enqueue(&mut queue, func);
    }
    if let Some(start) = module.start {
        enqueue(&mut queue, start as usize);
    }

    // If the whole module fits, a loop reached through a table deserves
    // the same consideration as one reached from a direct call.
    let indirect_limit = if total <= remaining {
        MAX_BODY
    } else {
        super::MAX_LEAF_INSTRUCTIONS
    };
    let mut next = 0;
    let mut candidates = bodies.iter().enumerate();
    while remaining > 0 {
        if next == queue.len() {
            if queue.len() == MAX_CANDIDATES || module.table_lens.is_empty() {
                break;
            }
            let Some((i, body)) = candidates.next() else {
                break;
            };
            if i.is_multiple_of(256) {
                budget.check_deadline()?;
            }
            if body.instructions.len() <= indirect_limit
                && body.instructions.iter().any(|op| op.opcode == 0x03)
            {
                enqueue(&mut queue, module.imports.len() + i);
            }
            continue;
        }
        let i = queue[next];
        next += 1;
        budget.check_deadline()?;
        let ops = &bodies[i].instructions;
        if ops.len() > remaining.min(MAX_BODY) {
            continue;
        }
        remaining -= ops.len();
        let mut has_loop = false;
        for ins in ops {
            match ins.opcode {
                0x03 => has_loop = true,
                0x10 | 0x12 => {
                    if let wtime_validate::Immediate::Index(func) = ins.immediate {
                        enqueue(&mut queue, func as usize);
                    }
                }
                _ => {}
            }
        }
        found_kernel |= has_loop;
        selected[i] = has_loop || ops.len() <= super::MAX_LEAF_INSTRUCTIONS;
    }
    Ok(found_kernel.then_some(selected))
}
