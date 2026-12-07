//! Function lowering, frame setup, and startup code placement.

use super::gc::{
    GcAllocBatchAction, MIN_NON_LOOP_FIXED_SITES, compute_gc_alloc_batches, elided_gc_null_checks,
    outline_fixed_alloc_blocks,
};
use super::moves::{MoveLoc, emit_parallel_moves};
use super::{
    CTX_REG, ColdCode, Fragment, FragmentEhRange, FragmentOffset, LowerA64, SFP1, SGP1, SGP2, SGP3,
    StartupCode, emit_load_off, emit_store_off,
};
use crate::aarch64::asm::{A64Asm, Cond, Label, Reg};
use crate::aarch64::regalloc::{A64AbiSlot, A64AllocResult, A64Loc, layout_args};
use crate::x64::dwarf::{FnDebugInfo, UnwindAction};
use crate::x64::ir::{Inst, IntBinOp, IrFunc, Op, Ty};
use crate::x64::module::{CompileBudget, X64Module};
use crate::x64::{
    CtxLayout, NativeStartupFunction, OFF_RET_SPILL_PTR, OFF_STACK_FLOOR, OFF_STORE_PTR,
    STORE_OFF_RET_SPILL_PTR, TRAP_CALL_STACK,
};
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};

/// Exact epilogue instruction offsets recorded for DWARF `.eh_frame` CFI transitions.
#[derive(Clone, Copy, Debug)]
pub(super) struct EpilogueCfi {
    /// Offset immediately before `ldp x29, x30` / `ldr x29; ldr x30` when `alloc.has_calls`.
    pub pre_fp_lr_restore: Option<u32>,
    /// Offset immediately after restoring callee-saved registers and `x29`/`x30`, before `add sp`.
    pub post_reg_restore: u32,
    /// Optional intermediate `(code_off, remaining_cfa_offset)` inside a 2-instruction `add sp`.
    pub mid_sp_restore: Option<(u32, u32)>,
    /// Offset immediately after `add sp, sp, #frame_size`, right before `ret`.
    pub post_sp_restore: u32,
}

#[derive(Clone, Copy)]
struct FragmentLabel {
    fragment: Fragment,
    local: Label,
    nonlocal: bool,
    offset: Option<usize>,
}

#[derive(Default)]
struct SplitAssembly {
    inactive: A64Asm,
    labels: Vec<FragmentLabel>,
    branches: Vec<(FragmentOffset, Label)>,
    jump_tables: Vec<(FragmentOffset, Vec<Label>)>,
}

/// Keep each fragment's own assembler so ordinary local fixups and loop
/// alignment are independent of the final distance between the fragments.
pub(super) struct FunctionAssembly {
    pub(super) active: A64Asm,
    fragment: Fragment,
    split: Option<SplitAssembly>,
}

impl Deref for FunctionAssembly {
    type Target = A64Asm;

    fn deref(&self) -> &A64Asm {
        &self.active
    }
}

impl DerefMut for FunctionAssembly {
    fn deref_mut(&mut self) -> &mut A64Asm {
        &mut self.active
    }
}

impl FunctionAssembly {
    fn asm_mut(&mut self, fragment: Fragment) -> &mut A64Asm {
        if fragment == self.fragment {
            &mut self.active
        } else {
            &mut self.split.as_mut().unwrap().inactive
        }
    }

    fn start_cold(&mut self) {
        let split = self.split.as_mut().expect("function has cold code");
        std::mem::swap(&mut self.active, &mut split.inactive);
        self.fragment = Fragment::Cold;
    }

    pub(super) fn new_label(&mut self) -> Label {
        self.make_label(self.fragment, false)
    }

    pub(super) fn label_in(&mut self, fragment: Fragment) -> Label {
        self.make_label(fragment, true)
    }

    fn make_label(&mut self, fragment: Fragment, nonlocal: bool) -> Label {
        if self.split.is_none() {
            return self.active.new_label();
        }
        let local = self.asm_mut(fragment).new_label();
        let labels = &mut self.split.as_mut().unwrap().labels;
        let label = Label(labels.len());
        labels.push(FragmentLabel {
            fragment,
            local,
            nonlocal,
            offset: None,
        });
        label
    }

    pub(super) fn bind(&mut self, label: Label) {
        let offset = self.pos();
        let local = if let Some(split) = &mut self.split {
            let placed = &mut split.labels[label.0];
            assert!(placed.fragment == self.fragment);
            placed.offset = Some(offset);
            placed.local
        } else {
            label
        };
        self.deref_mut().bind(local);
    }

    pub(super) fn b(&mut self, label: Label) {
        if let Some(split) = &self.split {
            let target = split.labels[label.0];
            if target.fragment != self.fragment {
                let from = FragmentOffset {
                    fragment: self.fragment,
                    offset: self.pos(),
                };
                self.split.as_mut().unwrap().branches.push((from, label));
                // Reserve ADRP + ADD + BR for destinations beyond the B range.
                // Cross-fragment targets are block entries or shared stubs,
                // where X24 is scratch and carries no live value.
                self.emit(0x9000_0000 | u32::from(SGP3.id()));
                self.add_imm(true, SGP3, SGP3, 0);
                self.br(SGP3);
                return;
            }
            self.deref_mut().b(target.local);
        } else {
            self.active.b(label);
        }
    }

    fn branch_if(&mut self, label: Label, emit: impl FnOnce(&mut A64Asm, Label, bool)) {
        if let Some(split) = &self.split {
            let target = split.labels[label.0];
            if target.nonlocal {
                // A short inverse branch skips over the full-range transfer.
                let skip = self.deref_mut().new_label();
                emit(self, skip, true);
                self.b(label);
                self.deref_mut().bind(skip);
            } else {
                debug_assert!(target.fragment == self.fragment);
                emit(self, target.local, false);
            }
        } else {
            emit(&mut self.active, label, false);
        }
    }

    pub(super) fn b_cond(&mut self, cond: Cond, label: Label) {
        self.branch_if(label, |asm, target, invert| {
            asm.b_cond(if invert { cond.invert() } else { cond }, target);
        });
    }

    pub(super) fn cbz(&mut self, is64: bool, reg: Reg, label: Label) {
        self.branch_if(label, |asm, target, invert| {
            if invert {
                asm.cbnz(is64, reg, target);
            } else {
                asm.cbz(is64, reg, target);
            }
        });
    }

    pub(super) fn cbnz(&mut self, is64: bool, reg: Reg, label: Label) {
        self.branch_if(label, |asm, target, invert| {
            if invert {
                asm.cbz(is64, reg, target);
            } else {
                asm.cbnz(is64, reg, target);
            }
        });
    }

    pub(super) fn add_jump_table(&mut self, targets: Vec<Label>) -> u32 {
        if self.split.is_none() {
            return self.active.add_jump_table(targets);
        }
        let offset = self.add_local_rodata(4, &vec![0; targets.len() * 4]);
        let table = FragmentOffset {
            fragment: self.fragment,
            offset: offset as usize,
        };
        self.split
            .as_mut()
            .unwrap()
            .jump_tables
            .push((table, targets));
        offset
    }

    fn finish(mut self) -> Result<(A64Asm, Option<ColdCode>), String> {
        self.active.finish()?;
        if let Some(mut split) = self.split {
            debug_assert!(self.fragment == Fragment::Cold);
            split.inactive.finish()?;
            let resolve = |label: Label| {
                let bound = split.labels[label.0];
                Ok::<_, String>(FragmentOffset {
                    fragment: bound.fragment,
                    offset: bound
                        .offset
                        .ok_or_else(|| format!("aarch64: unbound startup label {}", label.0))?,
                })
            };
            let branches = split
                .branches
                .into_iter()
                .map(|(from, to)| Ok((from, resolve(to)?)))
                .collect::<Result<_, String>>()?;
            let jump_tables = split
                .jump_tables
                .into_iter()
                .map(|(table, targets)| {
                    let targets = targets.into_iter().map(resolve).collect::<Result<_, _>>()?;
                    Ok((table, targets))
                })
                .collect::<Result<_, String>>()?;
            Ok((
                split.inactive,
                Some(ColdCode {
                    asm: self.active,
                    branches,
                    jump_tables,
                    entry_eh_ranges: Vec::new(),
                    eh_ranges: Vec::new(),
                }),
            ))
        } else {
            Ok((self.active, None))
        }
    }
}

/// Lowers a single verified `IrFunc` + `A64AllocResult` into AArch64 machine code.
pub fn lower_ir_to_aarch64(
    ir: &IrFunc,
    alloc: &A64AllocResult,
    layout: &CtxLayout,
    module: &X64Module,
) -> Result<A64Asm, String> {
    lower_ir_to_aarch64_with_budget(ir, alloc, layout, module, None)
}

pub(in crate::aarch64) fn lower_ir_to_aarch64_with_budget(
    ir: &IrFunc,
    alloc: &A64AllocResult,
    layout: &CtxLayout,
    module: &X64Module,
    budget: Option<&CompileBudget>,
) -> Result<A64Asm, String> {
    lower_ir_to_aarch64_with_startup(ir, alloc, layout, module, budget, None)
}

pub(in crate::aarch64) fn lower_ir_to_aarch64_with_startup(
    ir: &IrFunc,
    alloc: &A64AllocResult,
    layout: &CtxLayout,
    module: &X64Module,
    budget: Option<&CompileBudget>,
    startup: Option<(Option<&NativeStartupFunction>, &mut StartupCode)>,
) -> Result<A64Asm, String> {
    let packed_order = startup
        .as_ref()
        .and_then(|(placement, _)| *placement)
        .map(|placement| placement.order(&alloc.block_order))
        .transpose()?;
    let (entry_blocks, cold_blocks) = packed_order
        .as_ref()
        .map_or((alloc.block_order.as_slice(), &[][..]), |(order, hot)| {
            order.split_at(*hot)
        });
    let split = !cold_blocks.is_empty();
    let mut asm = FunctionAssembly {
        active: A64Asm::new(),
        fragment: Fragment::Entry,
        split: split.then(SplitAssembly::default),
    };
    let mut bb_labels = vec![Label(0); ir.blocks.len()];
    for (fragment, blocks) in [
        (Fragment::Entry, entry_blocks),
        (Fragment::Cold, cold_blocks),
    ] {
        for &bid in blocks {
            bb_labels[bid as usize] = asm.label_in(fragment);
        }
    }
    // A pure trap block can use the stub as its label. Keep the entry and any
    // Store loop interrupt poll in the normal block stream.
    let trap_block_codes: Vec<Option<u8>> = ir
        .blocks
        .iter()
        .enumerate()
        .map(|(bid, bb)| match bb.insts.as_slice() {
            [
                Inst {
                    op: Op::Trap(code), ..
                },
            ] if bid != 0 && !(layout.is_store && bb.is_loop_header) => Some(*code),
            _ => None,
        })
        .collect();
    let is_cold =
        layout.is_store && ir.uses_gc && module.is_squid_cold(ir.func_index - module.imports.len());
    let mut batches = Vec::new();
    if layout.is_store
        && ir.uses_gc
        && !is_cold
        && !alloc.optimize_for_size
        && alloc.safepoints.len() >= MIN_NON_LOOP_FIXED_SITES
    {
        batches.resize_with(ir.blocks.len(), Vec::new);
        for (i, &bid) in alloc.block_order.iter().enumerate() {
            if let Some(b) = budget
                && (i & 63) == 0
            {
                b.check_deadline()?;
            }
            batches[bid as usize] =
                compute_gc_alloc_batches(&ir.blocks[bid as usize], bid, module, alloc);
        }
    }
    let outline_blocks = outline_fixed_alloc_blocks(ir, alloc, layout, module, &batches);
    let mut used_callee_gp = alloc.used_callee_gp.clone();
    let mut saved_gp_base = alloc.saved_gp_base;
    let mut saved_fp_lr_off = alloc.saved_fp_lr_off;
    let mut frame_size = alloc.frame_size;
    let mut hoisted_int_reg = None;
    if let Some(cand) = pick_hoisted_interrupt_ptr_reg(ir, layout, alloc) {
        let saved_fp_end = alloc.saved_fp_base + (alloc.used_callee_fp.len() as i32) * 16;
        debug_assert_eq!(saved_fp_end & 15, 0);
        let prev_gp_bytes = (used_callee_gp.len() as i32) * 8;
        let prev_gp_end = (saved_fp_end + prev_gp_bytes + 15) & !15;
        debug_assert_eq!(alloc.saved_gp_base, prev_gp_end - prev_gp_bytes);
        debug_assert_eq!(
            alloc.saved_fp_lr_off,
            if alloc.has_calls { prev_gp_end } else { 0 }
        );
        debug_assert_eq!(
            alloc.frame_size,
            if alloc.has_calls {
                prev_gp_end + 16
            } else {
                prev_gp_end
            }
        );

        let mut next_gp = used_callee_gp.clone();
        next_gp.push(cand);
        next_gp.sort_unstable_by_key(|r| r.0);
        let gp_bytes = (next_gp.len() as i32) * 8;
        let next_gp_end = (saved_fp_end + gp_bytes + 15) & !15;
        let next_gp_base = next_gp_end - gp_bytes;
        let (next_fp_lr_off, next_frame_size) = if alloc.has_calls {
            (next_gp_end, next_gp_end + 16)
        } else {
            (0, next_gp_end)
        };
        if next_frame_size <= crate::x64::module::MAX_FRAME_BYTES {
            used_callee_gp = next_gp;
            saved_gp_base = next_gp_base;
            saved_fp_lr_off = next_fp_lr_off;
            frame_size = next_frame_size;
            hoisted_int_reg = Some(cand);
        }
    }
    let mut pushed_callee_mask = 0u8;
    for &r in &used_callee_gp {
        if (19..=23).contains(&r.0) {
            pushed_callee_mask |= 1u8 << (r.0 - 19);
        }
    }
    let mut l = LowerA64 {
        is_cold,
        outline_blocks,
        cur_gc_alloc_action: GcAllocBatchAction::Normal,
        used_callee_gp,
        saved_gp_base,
        saved_fp_lr_off,
        frame_size,
        pushed_callee_mask,
        hoisted_int_reg,
        ir,
        alloc,
        layout,
        module,
        asm,
        bb_labels,
        trap_block_codes: &trap_block_codes,
        trap_stubs: Vec::new(),
        stack_check_trap: None,
        trap_prop: None,
        trap_interrupt: None,
        trap_out_of_fuel: None,
        epilogue_ok: None,
        epilogue_trap: None,
        restore_ctx_stub: None,
        edge_tramps: Vec::new(),
        edge_tramp_cache: HashMap::new(),
        gc_alloc_stubs: Vec::new(),
        fuel_yield_stubs: Vec::new(),
        bump_helpers: HashMap::new(),
        bump_helper_order: Vec::new(),
        card_mark_stubs: Vec::new(),
        known_young: Vec::new(),
        young_trail: Vec::new(),
        cur_bb: 0,
        cur_inst: 0,
        elided_gc_null_checks: elided_gc_null_checks(ir, module, budget)?,
        val_is_i31: if ir.uses_gc && layout.is_store {
            let mut flags = vec![false; ir.val_tys.len()];
            for bb in &ir.blocks {
                for inst in &bb.insts {
                    if let Some(r) = inst.res {
                        match inst.op {
                            Op::RefI31(_) | Op::GcConstI31(_) | Op::ExternConstI31(_) => {
                                flags[r.0 as usize] = true;
                            }
                            Op::Copy(src) if flags[src.0 as usize] => {
                                flags[r.0 as usize] = true;
                            }
                            _ => {}
                        }
                    }
                }
            }
            flags
        } else {
            Vec::new()
        },
        val_upper32_zero: None,
        val_const_i32: None,
        live_flags: None,
    };

    for &bid in &alloc.block_order {
        if let Some(code) = trap_block_codes[bid as usize] {
            l.bb_labels[bid as usize] = l.trap_label(code);
        }
    }

    // 1. Prologue: wrap-proof prospective stack overflow floor check (elided for zero-frame leaf
    //    functions that make no calls and never adjust SP) + allocate frame + save FP/LR + callee-saved regs.
    if l.alloc.has_calls || l.frame_size > 0 {
        let stack_lbl = l.asm.label_in(Fragment::Cold);
        l.stack_check_trap = Some(stack_lbl);
        emit_load_off(
            &mut l.asm,
            Ty::I64,
            Some(SGP1),
            None,
            CTX_REG,
            OFF_STACK_FLOOR,
            SGP3,
        );
        if l.frame_size > 0 {
            l.asm.add_i32_checked(true, SGP1, SGP1, l.frame_size, SGP3);
        }
        l.asm.mov_r(true, SGP2, Reg::SP);
        l.asm.cmp_r(true, SGP2, SGP1);
        l.asm.b_cond(Cond::Lo, stack_lbl);
    }

    let mut dbg_actions: Vec<UnwindAction> = Vec::new();
    if l.frame_size > 0 {
        l.asm
            .add_i32_checked(true, Reg::SP, Reg::SP, -l.frame_size, SGP3);
        if layout.debug_info {
            dbg_actions.push(UnwindAction::DefCfaOffset {
                code_off: l.asm.pos() as u32,
                cfa_offset: l.frame_size as u32,
            });
        }
    }
    // Standalone/Cdylib targets maintain a private guest stack scrubbed on teardown via
    // `OFF_GUEST_STACK_LOW_WATER`; `StoreCdylib` executes directly on the host thread stack
    // (while still applying full Spectre v1 bounds-index clamping and speculation barriers).
    if layout.spectre_mitigations && !layout.is_store {
        l.asm.mov_r(true, SGP1, Reg::SP);
        emit_load_off(
            &mut l.asm,
            Ty::I64,
            Some(SGP2),
            None,
            CTX_REG,
            crate::x64::OFF_GUEST_STACK_LOW_WATER,
            SGP3,
        );
        l.asm.cmp_r(true, SGP1, SGP2);
        l.asm.csel(true, SGP2, SGP1, SGP2, Cond::Lo);
        emit_store_off(
            &mut l.asm,
            Ty::I64,
            Some(SGP2),
            None,
            CTX_REG,
            crate::x64::OFF_GUEST_STACK_LOW_WATER,
            SGP3,
        );
    }
    if l.alloc.has_calls {
        let fp_lr_off = l.saved_fp_lr_off;
        if (fp_lr_off & 7) == 0 && (-512..=504).contains(&fp_lr_off) {
            l.asm.stp_x(Reg::FP, Reg::LR, Reg::SP, fp_lr_off);
        } else {
            emit_store_off(
                &mut l.asm,
                Ty::I64,
                Some(Reg::FP),
                None,
                Reg::SP,
                fp_lr_off,
                SGP3,
            );
            emit_store_off(
                &mut l.asm,
                Ty::I64,
                Some(Reg::LR),
                None,
                Reg::SP,
                fp_lr_off + 8,
                SGP3,
            );
        }
        if layout.debug_info {
            let off = l.asm.pos() as u32;
            let fp_neg = (l.frame_size - fp_lr_off) as u32;
            let lr_neg = (l.frame_size - (fp_lr_off + 8)) as u32;
            dbg_actions.push(UnwindAction::SaveReg {
                code_off: off,
                dwarf_reg: 29,
                neg_offset: fp_neg,
            });
            dbg_actions.push(UnwindAction::SaveReg {
                code_off: off,
                dwarf_reg: 30,
                neg_offset: lr_neg,
            });
        }
        l.asm
            .add_i32_checked(true, Reg::FP, Reg::SP, fp_lr_off, SGP3);
        if layout.debug_info {
            dbg_actions.push(UnwindAction::DefCfa {
                code_off: l.asm.pos() as u32,
                dwarf_reg: 29,
                cfa_offset: (l.frame_size - fp_lr_off) as u32,
            });
        }
    }
    {
        let mut gp_off = l.saved_gp_base;
        let mut regs = l.used_callee_gp.iter().rev().copied();
        while let Some(low) = regs.next() {
            if gp_off <= 504
                && let Some(high) = regs.next()
            {
                l.asm.stp_x(low, high, Reg::SP, gp_off);
                if layout.debug_info {
                    let off = l.asm.pos() as u32;
                    dbg_actions.push(UnwindAction::SaveReg {
                        code_off: off,
                        dwarf_reg: low.id(),
                        neg_offset: (l.frame_size - gp_off) as u32,
                    });
                    dbg_actions.push(UnwindAction::SaveReg {
                        code_off: off,
                        dwarf_reg: high.id(),
                        neg_offset: (l.frame_size - (gp_off + 8)) as u32,
                    });
                }
                gp_off += 16;
            } else {
                emit_store_off(&mut l.asm, Ty::I64, Some(low), None, Reg::SP, gp_off, SGP3);
                if layout.debug_info {
                    dbg_actions.push(UnwindAction::SaveReg {
                        code_off: l.asm.pos() as u32,
                        dwarf_reg: low.id(),
                        neg_offset: (l.frame_size - gp_off) as u32,
                    });
                }
                gp_off += 8;
            }
        }
        let fps = &l.alloc.used_callee_fp;
        let mut fi = 0usize;
        while fi < fps.len() {
            let off = l.alloc.saved_fp_base + (fi as i32) * 16;
            if fi + 1 < fps.len() && (off & 15) == 0 && (-1024..=1008).contains(&off) {
                l.asm.stp_q(fps[fi], fps[fi + 1], Reg::SP, off);
                if layout.debug_info {
                    let pos = l.asm.pos() as u32;
                    dbg_actions.push(UnwindAction::SaveReg {
                        code_off: pos,
                        dwarf_reg: 64 + fps[fi].id(),
                        neg_offset: (l.frame_size - off) as u32,
                    });
                    dbg_actions.push(UnwindAction::SaveReg {
                        code_off: pos,
                        dwarf_reg: 64 + fps[fi + 1].id(),
                        neg_offset: (l.frame_size - (off + 16)) as u32,
                    });
                }
                fi += 2;
            } else {
                emit_store_off(
                    &mut l.asm,
                    Ty::V128,
                    None,
                    Some(fps[fi]),
                    Reg::SP,
                    off,
                    SGP3,
                );
                if layout.debug_info {
                    dbg_actions.push(UnwindAction::SaveReg {
                        code_off: l.asm.pos() as u32,
                        dwarf_reg: 64 + fps[fi].id(),
                        neg_offset: (l.frame_size - off) as u32,
                    });
                }
                fi += 1;
            }
        }
    }
    if let Some(mem) = alloc.cached_host_ro {
        let off = layout.mem_desc_off(mem);
        emit_load_off(
            &mut l.asm,
            Ty::I64,
            Some(Reg::X22),
            None,
            CTX_REG,
            off,
            SGP3,
        );
        emit_load_off(
            &mut l.asm,
            Ty::I64,
            Some(Reg::X23),
            None,
            CTX_REG,
            off + 8,
            SGP3,
        );
    }
    if let Some(reg) = l.hoisted_int_reg {
        l.asm.ldr_uimm(
            true,
            reg,
            CTX_REG,
            crate::x64::OFF_STORE_INTERRUPT_WORD as u32,
        );
    }
    if layout.store_context_restore == crate::x64::StoreContextRestore::Shared
        && alloc.store_saved_ctx_off.is_some()
    {
        l.save_ctx_slot();
    }
    if let Some(saved_off) = l.alloc.saved_ret_ptr_off {
        if l.layout.is_store {
            emit_load_off(
                &mut l.asm,
                Ty::I64,
                Some(SGP1),
                None,
                CTX_REG,
                OFF_STORE_PTR,
                SGP3,
            );
            emit_load_off(
                &mut l.asm,
                Ty::I64,
                Some(SGP1),
                None,
                SGP1,
                STORE_OFF_RET_SPILL_PTR,
                SGP3,
            );
        } else {
            emit_load_off(
                &mut l.asm,
                Ty::I64,
                Some(SGP1),
                None,
                CTX_REG,
                OFF_RET_SPILL_PTR,
                SGP3,
            );
        }
        emit_store_off(
            &mut l.asm,
            Ty::I64,
            Some(SGP1),
            None,
            Reg::SP,
            saved_off,
            SGP3,
        );
    }

    // Marshal incoming arguments from ABI registers & caller overflow stack area into assigned locs.
    let param_tys: Vec<Ty> = ir
        .params
        .iter()
        .map(|&pv| ir.val_tys[pv.0 as usize])
        .collect();
    let param_layout = layout_args(&param_tys)?;
    let mut overflow = Vec::new();
    let mut param_moves = Vec::with_capacity(ir.params.len());
    for ((&pv, &ty), slot) in ir.params.iter().zip(&param_tys).zip(param_layout.slots) {
        let src = match slot {
            A64AbiSlot::Gp(r) => MoveLoc::Gp(r),
            A64AbiSlot::Fp(v) => MoveLoc::Fp(v),
            A64AbiSlot::Stack(off) if l.layout.is_store => {
                overflow.push((pv, ty, off));
                continue;
            }
            A64AbiSlot::Stack(off) => MoveLoc::Stack(l.frame_size + off),
        };
        param_moves.push((MoveLoc::from(l.loc(pv)), src, ty));
    }
    emit_parallel_moves(&mut l.asm, &param_moves);
    if !overflow.is_empty() {
        l.asm.ldr_uimm(true, SGP2, CTX_REG, OFF_STORE_PTR as u32);
        l.asm
            .ldr_uimm(true, SGP2, SGP2, crate::x64::STORE_OFF_ARG_SPILL_PTR as u32);
        for (pv, ty, off) in overflow {
            if ty.is_gp() {
                emit_load_off(&mut l.asm, ty, Some(SGP1), None, SGP2, off, SGP3);
                l.gp_commit(pv, SGP1);
            } else {
                emit_load_off(&mut l.asm, ty, None, Some(SFP1), SGP2, off, SGP3);
                l.fp_commit(pv, SFP1);
            }
        }
    }

    let prologue_end_off = l.asm.pos() as u32;
    if l.layout.consume_fuel && !ir.blocks[0].is_loop_header {
        let entry_cost = (ir.blocks[0].insts.len() as u32).clamp(1, i32::MAX as u32);
        l.emit_fuel_check(0, entry_cost);
    }

    // Count value uses once so adjacent single-use `mul` + `add`/`sub` fuse into `madd`/`msub`!
    let mut use_cnt = vec![0u32; ir.val_tys.len()];
    for &bid in &l.alloc.block_order {
        let bb = &ir.blocks[bid as usize];
        for inst in &bb.insts {
            inst.op.for_each_use(&ir.val_pool, |v| {
                use_cnt[v.0 as usize] = use_cnt[v.0 as usize].saturating_add(1);
            });
        }
        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
            use_cnt[v.0 as usize] = use_cnt[v.0 as usize].saturating_add(1);
        });
    }

    let mut ranges_by_id = startup
        .as_ref()
        .map(|_| vec![(Fragment::Entry, 0..0); ir.blocks.len()]);
    let order = entry_blocks
        .iter()
        .map(|&bid| (Fragment::Entry, bid))
        .chain(cold_blocks.iter().map(|&bid| (Fragment::Cold, bid)));
    let mut emitted = order
        .clone()
        .filter(|&(_, bid)| trap_block_codes[bid as usize].is_none())
        .peekable();
    let mut entry_epilogue_cfi: Option<EpilogueCfi> = None;
    for (fragment, bid) in order {
        if fragment != l.asm.fragment {
            l.flush_gc_stubs()?;
            l.finish_restore_ctx_stub();
            let ep = l.epilogue_ok_lbl();
            l.asm.bind(ep);
            entry_epilogue_cfi = Some(l.emit_epilogue_body());
            l.asm.start_cold();
        }
        if trap_block_codes[bid as usize].is_some() {
            if let Some(ranges) = &mut ranges_by_id {
                let at = l.asm.pos();
                ranges[bid as usize] = (fragment, at..at);
            }
            continue;
        }
        let emitted_block = emitted.next();
        debug_assert!(emitted_block.is_some_and(|block| block == (fragment, bid)));
        // A successor in the other fragment always needs an explicit branch.
        let next_bb = emitted
            .peek()
            .filter(|&&(next, _)| next == fragment)
            .map(|&(_, next)| next);
        if !l.alloc.optimize_for_size && bid != 0 && l.ir.blocks[bid as usize].is_loop_header {
            while (l.asm.pos() & 15) != 0 {
                l.asm.nop();
            }
        }
        let block_start = l.asm.pos();
        l.asm.bind(l.bb_labels[bid as usize]);
        if l.layout.is_store && l.ir.blocks[bid as usize].is_loop_header {
            let trap_int = l.trap_interrupt_lbl();
            if let Some(reg) = l.hoisted_int_reg {
                l.asm.ldr_uimm(false, SGP1, reg, 0);
            } else {
                l.asm.ldr_uimm(
                    true,
                    SGP1,
                    CTX_REG,
                    crate::x64::OFF_STORE_INTERRUPT_WORD as u32,
                );
                l.asm.ldr_uimm(false, SGP1, SGP1, 0);
            }
            l.asm.cbnz(false, SGP1, trap_int);
        }
        if l.layout.consume_fuel && l.ir.blocks[bid as usize].is_loop_header {
            let loop_cost =
                (l.ir.blocks[bid as usize].insts.len() as u32).clamp(1, i32::MAX as u32);
            l.emit_fuel_check(bid, loop_cost);
        }
        let gc_alloc_batch = if let Some(batch) = batches.get_mut(bid as usize) {
            std::mem::take(batch)
        } else if l.ir.uses_gc {
            compute_gc_alloc_batches(&l.ir.blocks[bid as usize], bid, l.module, l.alloc)
        } else {
            Vec::new()
        };
        l.cur_bb = bid;
        l.live_flags = None;
        l.clear_known_young();
        let bb = &l.ir.blocks[bid as usize];
        let mut ii = 0usize;
        while ii < bb.insts.len() {
            l.cur_inst = ii as u32;
            let inst = &bb.insts[ii];
            // Try `madd`/`msub` fusion: `tmp = x * y` (single use) followed by `z + tmp`, `tmp + z`, or `z - tmp`.
            if ii + 1 < bb.insts.len()
                && let Some(tmp) = inst.res
                && use_cnt[tmp.0 as usize] == 1
                && let Some((is64, x, y)) = match inst.op {
                    Op::I32Bin(IntBinOp::Mul, x, y) => Some((false, x, y)),
                    Op::I64Bin(IntBinOp::Mul, x, y) => Some((true, x, y)),
                    _ => None,
                }
            {
                let next = &bb.insts[ii + 1];
                let fused = match (is64, next.op) {
                    (false, Op::I32Bin(IntBinOp::Add, a, b))
                    | (true, Op::I64Bin(IntBinOp::Add, a, b)) => {
                        if a == tmp {
                            Some((false, b))
                        } else if b == tmp {
                            Some((false, a))
                        } else {
                            None
                        }
                    }
                    (false, Op::I32Bin(IntBinOp::Sub, a, b))
                    | (true, Op::I64Bin(IntBinOp::Sub, a, b))
                        if b == tmp =>
                    {
                        Some((true, a))
                    }
                    _ => None,
                };
                if let Some((is_sub, z)) = fused
                    && let Some(res_val) = next.res
                    && match l.loc(z) {
                        A64Loc::Gp(_) | A64Loc::Remat(_) | A64Loc::RematAddr { .. } => true,
                        A64Loc::Spill(off) => {
                            let max_uimm = if is64 { 4095 * 8 } else { 4095 * 4 };
                            let mask = if is64 { 7 } else { 3 };
                            off >= 0 && (off as u32 & mask) == 0 && (off as u32) <= max_uimm
                        }
                        A64Loc::Fp(_) => false,
                    }
                {
                    let xr = l.gp_read(x, SGP1);
                    let yr = l.gp_read(y, SGP2);
                    let zr = l.gp_read(z, SGP3);
                    let d = l.gp_write_reg(res_val);
                    if is_sub {
                        l.asm.msub(is64, d, xr, yr, zr);
                    } else {
                        l.asm.madd(is64, d, xr, yr, zr);
                    }
                    l.gp_commit(res_val, d);
                    ii += 2;
                    continue;
                }
            }
            let bc_guard_covered = match inst.op {
                Op::BoundsCheck {
                    addr,
                    end_off,
                    for_bulk: false,
                } if layout.use_guard_pages && !layout.memory64 => {
                    crate::x64::lower::bounds_check_covered_by_subsequent_mem_op(
                        &bb.insts,
                        ii + 1,
                        addr,
                        end_off,
                    )
                }
                _ => false,
            };
            l.cur_gc_alloc_action = gc_alloc_batch
                .get(ii)
                .copied()
                .unwrap_or(GcAllocBatchAction::Normal);
            l.emit_inst(inst.res, inst.op, bc_guard_covered)?;
            l.cur_gc_alloc_action = GcAllocBatchAction::Normal;
            if matches!(inst.op, Op::Trap(_)) {
                break;
            }
            ii += 1;
        }
        if ii == bb.insts.len() {
            l.cur_inst = u32::MAX;
            l.emit_term(bb.term, next_bb)?;
        }
        if let Some(ranges) = &mut ranges_by_id {
            ranges[bid as usize] = (fragment, block_start..l.asm.pos());
        }
    }

    // 3. Emit deferred cold edge-copy trampolines.
    let tramps = std::mem::take(&mut l.edge_tramps);
    for (lbl, target_bb, args, pgo_edge) in tramps {
        l.asm.bind(lbl);
        if let Some(edge_id) = pgo_edge {
            l.emit_pgo_edge_inc(edge_id)?;
        }
        l.emit_edge_moves(target_bb, args);
        l.asm.b(l.bb_labels[target_bb as usize]);
    }

    // 3b. Emit cold out-of-line GC collect stubs, per-function bump helpers, card-mark stubs,
    //     and shared context-restore stub BEFORE trap stubs/epilogues so all framed helpers stay
    //     inside the framed region and any newly requested `TRAP_ALLOC_FAILED` label is bound below.
    l.flush_gc_stubs()?;
    l.finish_restore_ctx_stub();

    // 4. Emit epilogues & cold trap stubs.
    let has_trap_epilogue = l.epilogue_trap.is_some()
        || l.trap_prop.is_some()
        || l.trap_interrupt.is_some()
        || l.trap_out_of_fuel.is_some()
        || !l.trap_stubs.is_empty();
    let share_ok_trap_epilogue =
        !split && l.alloc.optimize_for_size && l.epilogue_ok.is_some() && has_trap_epilogue;
    if !split
        && !share_ok_trap_epilogue
        && let Some(ep) = l.epilogue_ok
    {
        l.asm.bind(ep);
        let _ = l.emit_epilogue_body();
    }
    let mut cold_epilogue_cfi: Option<EpilogueCfi> = None;
    if has_trap_epilogue {
        let ep_trap = l.epilogue_trap_lbl();
        let n_traps = l.trap_stubs.len();
        for (idx, (code, lbl)) in l.trap_stubs.iter().copied().enumerate() {
            l.asm.bind(lbl);
            l.asm.mov_imm32(SGP1, u32::from(code));
            if idx + 1 < n_traps || l.trap_out_of_fuel.is_some() {
                l.asm.b(ep_trap);
            }
        }
        if let Some(lbl) = l.trap_out_of_fuel {
            l.asm.bind(lbl);
            l.asm.mov_imm32(SGP1, crate::x64::TRAP_OUT_OF_FUEL);
        }
        if let Some(lbl) = l.trap_interrupt {
            l.asm.bind(lbl);
        }
        if let Some(lbl) = l.trap_prop {
            l.asm.bind(lbl);
        }
        if share_ok_trap_epilogue && let Some(ep) = l.epilogue_ok {
            l.asm.bind(ep);
        }
        l.asm.bind(ep_trap);
        let ep_cfi = l.emit_epilogue_body();
        if split {
            cold_epilogue_cfi = Some(ep_cfi);
        }
    }
    // The prologue trap runs before the frame exists; explicit Trap(CALL_STACK)
    // instructions still need the regular framed trap epilogue.
    let mut cold_stack_trap_off: Option<u32> = None;
    if let Some(lbl) = l.stack_check_trap {
        l.asm.bind(lbl);
        if layout.debug_info {
            let pos = l.asm.pos() as u32;
            if split {
                cold_stack_trap_off = Some(pos);
            } else {
                dbg_actions.push(UnwindAction::DefCfa {
                    code_off: pos,
                    dwarf_reg: 31,
                    cfa_offset: 0,
                });
            }
        }
        l.asm.mov_imm32(SGP1, u32::from(TRAP_CALL_STACK));
        l.asm.ret();
    }

    let frame_size = l.frame_size;
    let has_frame_rules = l.frame_size > 0 || l.alloc.has_calls;
    let (mut asm, mut cold) = l.asm.finish()?;
    if layout.debug_info {
        if let Some(ref mut cold_code) = cold {
            let cold_base_actions: Vec<UnwindAction> = dbg_actions
                .iter()
                .copied()
                .map(|mut act| {
                    *act.code_off_mut() = 0;
                    act
                })
                .collect();
            let cold_len = cold_code.asm.code.len() as u32;
            cold_code.eh_ranges = build_fragment_eh_ranges(
                cold_base_actions.clone(),
                0,
                frame_size,
                has_frame_rules,
                cold_epilogue_cfi,
                cold_stack_trap_off,
                cold_len,
            );
            cold_code.entry_eh_ranges = build_fragment_eh_ranges(
                dbg_actions.clone(),
                prologue_end_off,
                frame_size,
                has_frame_rules,
                entry_epilogue_cfi,
                None,
                asm.code.len() as u32,
            );
            cold_code.asm.debug_info = Some(FnDebugInfo {
                unwind_actions: cold_base_actions,
                prologue_end_off: 0,
            });
        }
        asm.debug_info = Some(FnDebugInfo {
            unwind_actions: dbg_actions,
            prologue_end_off,
        });
    }
    if let (Some((_, output)), Some(ranges)) = (startup, ranges_by_id) {
        output.blocks = alloc
            .block_order
            .iter()
            .map(|&bid| ranges[bid as usize].clone())
            .collect();
        output.cold = cold;
    }
    Ok(asm)
}

/// Builds contiguous, non-overlapping `.eh_frame` FDE ranges for an AArch64 fragment so that:
/// 1. The framed body switches `CFA` to `sp + frame_size` immediately BEFORE `ldp x29, x30`
///    overwrites caller `x29`.
/// 2. The post-restore epilogue tail starts a fresh FDE immediately AFTER `ldp x29, x30` and
///    callee-saved restores (resetting `x29`/`x30`/callee-saved rules to CIE initial in-register
///    rules) and updates `CFA` from `sp + frame_size` down to `sp + 0` across `add sp` before `ret`.
/// 3. Any trailing pre-frame stack-limit trap stub (`mov w16, #TRAP_CALL_STACK; ret`) gets its
///    own FDE with pure CIE entry rules (`CFA = sp + 0`, no saved `x29`/`x30` slot rules).
fn build_fragment_eh_ranges(
    mut base_actions: Vec<UnwindAction>,
    prologue_end_off: u32,
    frame_size: i32,
    has_frame_rules: bool,
    epilogue: Option<EpilogueCfi>,
    stack_trap_off: Option<u32>,
    code_len: u32,
) -> Vec<FragmentEhRange> {
    if code_len == 0 {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    let framed_region_end = stack_trap_off.unwrap_or(code_len).min(code_len);

    if has_frame_rules && let Some(ep) = epilogue {
        let split_off = ep.post_reg_restore.min(framed_region_end);
        if split_off > 0 {
            if let Some(pre_fp_lr) = ep.pre_fp_lr_restore {
                base_actions.push(UnwindAction::DefCfa {
                    code_off: pre_fp_lr.min(split_off),
                    dwarf_reg: 31,
                    cfa_offset: frame_size as u32,
                });
            }
            ranges.push(FragmentEhRange {
                start_off: 0,
                end_off: split_off,
                info: Some(FnDebugInfo {
                    unwind_actions: base_actions,
                    prologue_end_off,
                }),
            });
        }
        if split_off < framed_region_end {
            let mut ep_actions = Vec::new();
            if frame_size > 0 {
                let fs = frame_size as u32;
                let tail_len = framed_region_end - split_off;
                if ep.post_sp_restore > split_off {
                    ep_actions.push(UnwindAction::DefCfaOffset {
                        code_off: 0,
                        cfa_offset: fs,
                    });
                    if let Some((mid_off, rem)) = ep.mid_sp_restore
                        && mid_off > split_off
                        && mid_off < ep.post_sp_restore
                    {
                        ep_actions.push(UnwindAction::DefCfaOffset {
                            code_off: (mid_off - split_off).min(tail_len),
                            cfa_offset: rem,
                        });
                    }
                    ep_actions.push(UnwindAction::DefCfaOffset {
                        code_off: (ep.post_sp_restore - split_off).min(tail_len),
                        cfa_offset: 0,
                    });
                }
            }
            let info = (!ep_actions.is_empty()).then_some(FnDebugInfo {
                unwind_actions: ep_actions,
                prologue_end_off: 0,
            });
            ranges.push(FragmentEhRange {
                start_off: split_off,
                end_off: framed_region_end,
                info,
            });
        }
    } else if framed_region_end > 0 {
        let info = (!base_actions.is_empty() || prologue_end_off > 0).then_some(FnDebugInfo {
            unwind_actions: base_actions,
            prologue_end_off,
        });
        ranges.push(FragmentEhRange {
            start_off: 0,
            end_off: framed_region_end,
            info,
        });
    }

    if let Some(st_off) = stack_trap_off
        && st_off < code_len
    {
        ranges.push(FragmentEhRange {
            start_off: st_off,
            end_off: code_len,
            info: None,
        });
    }

    ranges
}

/// Picks an unused callee-saved GP register from `X23..=X19` to hold
/// `[CTX_REG + OFF_STORE_INTERRUPT_WORD]` across all loop headers in a
/// `StoreCdylib` function, reducing each loop cancellation poll to a single
/// `ldr w16, [x_int_ptr]; cbnz w16, trap_interrupt`.
///
/// Because `X19..=X23` are preserved across all Wasm calls, host trampolines,
/// and runtime/GC helpers (and saved/restored in the function prologue/epilogue
/// without being marked live in `SafepointPlan.live_callee_mask`), this remains
/// sound even when the function contains calls and GC safepoints.
fn pick_hoisted_interrupt_ptr_reg(
    ir: &IrFunc,
    layout: &CtxLayout,
    alloc: &A64AllocResult,
) -> Option<Reg> {
    if !layout.is_store
        || !alloc
            .block_order
            .iter()
            .any(|&bid| ir.blocks[bid as usize].is_loop_header)
    {
        return None;
    }
    let mut used_mask = 0u32;
    for &r in &alloc.used_callee_gp {
        used_mask |= 1u32 << r.id();
    }
    if alloc.cached_host_ro.is_some() {
        used_mask |= (1u32 << Reg::X22.id()) | (1u32 << Reg::X23.id());
    }
    for loc in &alloc.locs {
        match *loc {
            A64Loc::Gp(r) => used_mask |= 1u32 << r.id(),
            A64Loc::RematAddr { base_reg, .. } => used_mask |= 1u32 << base_reg.id(),
            _ => {}
        }
    }
    [Reg::X23, Reg::X22, Reg::X21, Reg::X20, Reg::X19]
        .into_iter()
        .find(|&cand| (used_mask & (1u32 << cand.id())) == 0)
}
