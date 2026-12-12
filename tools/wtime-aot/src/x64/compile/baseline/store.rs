//! Cross-block reuse of memory checks for single-memory Store functions.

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
