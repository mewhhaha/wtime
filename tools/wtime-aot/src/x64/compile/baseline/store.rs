//! Select Store kernels for optimization and reuse memory checks in other Store bodies.

use crate::x64::ir::{IrFunc, Op};
use crate::x64::module::CompileBudget;
use crate::x64::opt::{CfgDom, CfgScratch, PruneScratch, prune_early_block_params_with_scratch};

#[derive(Default)]
pub(super) struct Scratch {
    dom: CfgDom,
    cfg: CfgScratch,
    params: PruneScratch,
    checked_end: Vec<u64>,
    undo: Vec<(usize, u64)>,
    work: Vec<Visit>,
}

enum Visit {
    Enter(u32),
    Leave(usize),
}

impl Scratch {
    pub(super) fn prune(&mut self, ir: &mut IrFunc, budget: &CompileBudget) -> Result<(), String> {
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
        self.checked_end.clear();
        self.checked_end.resize(ir.val_tys.len(), 0);
        self.work.clear();
        self.undo.clear();
        self.work.push(Visit::Enter(0));
        while let Some(visit) = self.work.pop() {
            let block = match visit {
                Visit::Enter(b) => b,
                Visit::Leave(mark) => {
                    for (addr, old) in self.undo.drain(mark..).rev() {
                        self.checked_end[addr] = old;
                    }
                    continue;
                }
            };
            if block.is_multiple_of(256) {
                budget.check_deadline()?;
            }
            self.work.push(Visit::Leave(self.undo.len()));
            for (i, inst) in ir.blocks[block as usize].insts.iter_mut().enumerate() {
                if i & 4095 == 4095 {
                    budget.check_deadline()?;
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
        Ok(())
    }
}

/// Prefer nested loops close to Store entry points. A table can contain an
/// entire application, so follow direct calls only, in breadth-first order.
/// This is a compilation hint. Every other body still gets checked SSA code.
pub(super) fn select_kernels(
    bodies: &[wtime_validate::FunctionBody],
    module: &crate::x64::module::X64Module,
    budget: &CompileBudget,
) -> Result<Option<Vec<bool>>, String> {
    // The optimizer uses one bit per (function, global) pair even when
    // conservative about all calls. Keep that optional table within 8 MiB.
    let functions = module.imports.len() + bodies.len();
    if functions.saturating_mul(module.globals.len().div_ceil(64)) > 1 << 20 {
        return Ok(None);
    }

    // Inspect at most 1/32 of a large module. Allow one kernel in a small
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

    let mut next = 0;
    while let Some(&i) = queue.get(next) {
        next += 1;
        budget.check_deadline()?;
        let ops = &bodies[i].instructions;
        if ops.len() > remaining.min(MAX_BODY) {
            continue;
        }
        remaining -= ops.len();
        let nested = scan_body(ops, |func| enqueue(&mut queue, func));
        found_kernel |= nested;
        selected[i] = nested || ops.len() <= super::MAX_LEAF_INSTRUCTIONS;
    }
    Ok(found_kernel.then_some(selected))
}

/// Track the outer loop through blocks and ifs so sequential loops are
/// distinct from nested ones. The input is already fully validated.
fn scan_body(ops: &[wtime_validate::Instruction], mut visit: impl FnMut(usize)) -> bool {
    use wtime_validate::Immediate;
    let mut depth = 0;
    let mut outer = None;
    let mut nested = false;
    for ins in ops {
        match ins.opcode {
            0x02 | 0x04 | 0x1f => depth += 1,
            0x03 => {
                if outer.is_some() {
                    nested = true;
                } else {
                    outer = Some(depth);
                }
                depth += 1;
            }
            0x0b if depth > 0 => {
                depth -= 1;
                if outer == Some(depth) {
                    outer = None;
                }
            }
            0x10 | 0x12 => {
                if let Immediate::Index(func) = ins.immediate {
                    visit(func as usize);
                }
            }
            _ => {}
        }
    }
    nested
}
