//! Marshal direct and indirect calls using the shared x64 ABI.
use super::{Emitter, Op, TEMPS, Top, load_abi, save_abi, scalar};
use crate::x64::OFF_RET_SPILL_PTR;
use crate::x64::asm::{Gp::*, Mem, RelocTarget};
use crate::x64::ir::Ty;
use crate::x64::regalloc::{
    AbiSlot, CALL_GP_ARGS, for_each_arg_slot, for_each_ret_slot, layout_rets_stack_bytes,
};
use wtime_types::ValType;

impl Emitter<'_> {
    pub(super) fn call(
        &mut self,
        index: u32,
        table: Option<u32>,
        pc: u32,
        rest: &[Op],
    ) -> Option<()> {
        let (sig, indirect) = if let Some(table) = table {
            let ci = self.layout.ci_tables[*self.m.ci_index.get(&(table, index))?];
            if ci.dyn_table_desc_off >= 0 || ci.is_call_ref {
                return None;
            }
            // Argument marshaling below uses R11 for overflow slots, leaving R10 intact.
            self.pop(R10, ci.table_is64);
            (self.m.module_types.get(index as usize)?, Some(ci))
        } else {
            (self.m.func_type(index as usize)?, None)
        };
        if !sig.params.iter().chain(&sig.results).all(scalar) {
            return None;
        }
        let bytes = self.marshal_args(&sig.params)?;
        let base = self.height;
        let ret_bytes =
            layout_rets_stack_bytes(sig.results.iter().copied().map(Ty::from_val)).ok()?;
        self.outgoing = self.outgoing.max(bytes.checked_add(ret_bytes)?);
        if ret_bytes != 0 {
            self.a.lea(true, R11, Mem::base_disp(Rsp, bytes));
            self.a
                .mov_mr(true, Mem::base_disp(R15, OFF_RET_SPILL_PTR), R11);
        }
        if let Some(ci) = indirect {
            let toob = *self.table_oob.get_or_insert_with(|| self.a.new_label());
            let bad = *self.bad_call.get_or_insert_with(|| self.a.new_label());
            crate::x64::lower::emit_static_dispatch(&mut self.a, ci, toob, bad, false, false);
        } else {
            self.a.call_reloc(RelocTarget::Func(index));
        }
        self.propagate();
        // A single integer result already occupies the top-of-stack register.
        if matches!(sig.results.as_slice(), [ValType::I32 | ValType::I64]) {
            self.result();
            return Some(());
        }
        if self.bind_results(&sig.results, pc, rest, bytes) {
            return Some(());
        }
        for_each_ret_slot(sig.results.iter().copied().map(Ty::from_val), |i, loc| {
            let dst = self.operands.at(base + i);
            if let AbiSlot::Stack(off) = loc {
                let wide = matches!(sig.results[i], ValType::I64 | ValType::F64);
                self.a.mov_rm(wide, R11, Mem::base_disp(Rsp, bytes + off));
                self.a.mov_mr(wide, dst, R11);
            } else {
                save_abi(&mut self.a, sig.results[i], dst, loc);
            }
        })
        .ok()?;
        self.height += sig.results.len();
        Some(())
    }

    fn marshal_args(&mut self, params: &[ValType]) -> Option<i32> {
        let first = self.height - self.pending.len();
        self.height -= params.len();
        let base = self.height;
        // Spill only volatile locals that can be clobbered during argument
        // setup. Counting FP arguments as possible GP writes is conservative.
        for (i, operand) in self.pending.iter_mut().enumerate() {
            if let Top::Local(index) = *operand
                && let Some(reg) = self.local_plan[index].reg
                && TEMPS.contains(&reg)
                && (first + i < base
                    || CALL_GP_ARGS[..(first + i - base).min(CALL_GP_ARGS.len())].contains(&reg))
            {
                self.a.mov_mr(
                    self.local_plan[index].wide,
                    self.operands.at(first + i),
                    reg,
                );
                *operand = Top::Home;
            }
        }
        let bytes = for_each_arg_slot(params.iter().copied().map(Ty::from_val), |i, loc| {
            let operand = (self.height + i)
                .checked_sub(first)
                .and_then(|j| self.pending.get(j))
                .copied()
                .unwrap_or(Top::Home);
            // R11 is the only scratch register. R10 holds the indirect
            // call index and Rax may still hold a pending argument.
            let ty = params[i];
            let reg = match operand {
                Top::Home => None,
                Top::Local(j) => self.local_plan[j].reg,
                Top::Register => Some(Rax),
                Top::Constant(c) => match loc {
                    AbiSlot::Gp(g) => {
                        if ty == ValType::I32 {
                            self.a.mov_ri32(g, c as u32);
                        } else {
                            self.a.mov_ri64(g, c);
                        }
                        return;
                    }
                    AbiSlot::Xmm(x) if c == 0 => {
                        self.a.pxor(x, x);
                        return;
                    }
                    AbiSlot::Xmm(_) => {
                        self.a.mov_ri64(R11, c);
                        Some(R11)
                    }
                    AbiSlot::Stack(off) => {
                        Self::store_constant(&mut self.a, Mem::base_disp(Rsp, off), c);
                        return;
                    }
                },
            };
            if let Some(src) = reg {
                match loc {
                    AbiSlot::Gp(g) => self.a.mov_rr(ty == ValType::I64, g, src),
                    AbiSlot::Xmm(x) if ty == ValType::F32 => self.a.movd_xr(x, src),
                    AbiSlot::Xmm(x) => self.a.movq_xr(x, src),
                    AbiSlot::Stack(off) => self.a.mov_mr(true, Mem::base_disp(Rsp, off), src),
                }
                return;
            }
            let src = match operand {
                Top::Local(j) => self.local_plan[j].addr(),
                _ => self.operands.at(base + i),
            };
            load_abi(&mut self.a, ty, src, loc);
        })
        .ok()?;
        self.pending.truncate(self.height.saturating_sub(first));
        self.flush();
        Some(bytes)
    }

    // Consume a complete run of local.set in Wasm stack order. Holding
    // the locations, rather than the values, avoids an operand-stack
    // round trip. Even repeated destinations observe the last assignment.
    fn bind_results(&mut self, results: &[ValType], pc: u32, rest: &[Op], stack: i32) -> bool {
        const MAX_BINDINGS: usize = 32;
        let n = results.len();
        if n == 0 || n > MAX_BINDINGS || rest.len() < n {
            return false;
        }
        let sets = &rest[..n];
        if !sets
            .iter()
            .all(|op| op.opcode == 0x21 && self.local_plan[op.arg as usize].reg.is_none())
        {
            return false;
        }
        let mut slots = [AbiSlot::Gp(Rax); MAX_BINDINGS];
        if for_each_ret_slot(results.iter().copied().map(Ty::from_val), |i, loc| {
            slots[i] = loc
        })
        .is_err()
        {
            return false;
        }
        for (set, &src) in sets.iter().zip(slots[..n].iter().rev()) {
            let l = &mut self.local_plan[set.arg as usize];
            l.checked_end = 0;
            if !l.read {
                continue;
            }
            let temporary = std::mem::take(&mut l.temporary);
            match src {
                AbiSlot::Gp(g) => {
                    // A single-definition temporary can keep its own result
                    // register. No move here may overwrite another result.
                    if temporary
                        && l.def_depth != u32::MAX
                        && let Some(j) = TEMPS.iter().position(|&reg| reg == g)
                    {
                        if !l.wide {
                            self.a.mov_rr(false, g, g);
                        }
                        self.busy_until[j] = l.last + 1;
                        l.reg = Some(g);
                    } else {
                        self.a.mov_mr(l.wide, l.addr(), g);
                    }
                }
                AbiSlot::Xmm(x) if l.wide => self.a.movsd_mx(l.addr(), x),
                AbiSlot::Xmm(x) => self.a.movss_mx(l.addr(), x),
                AbiSlot::Stack(off) => {
                    self.a.mov_rm(l.wide, R11, Mem::base_disp(Rsp, stack + off));
                    self.a.mov_mr(l.wide, l.addr(), R11);
                }
            }
        }
        self.peak = self.peak.max(self.height + n);
        self.resume_at = pc + 1 + n as u32;
        true
    }
}
