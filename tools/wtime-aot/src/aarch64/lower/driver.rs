//! Function lowering, frame setup, and startup code placement.

use super::gc::{elided_gc_null_checks, outline_fixed_alloc_blocks};
use super::moves::{MoveLoc, emit_parallel_moves};
use super::{
    CTX_REG, ColdCode, Fragment, FragmentOffset, LowerA64, SFP1, SGP1, SGP2, SGP3, StartupCode,
    emit_load_off, emit_store_off,
};
use crate::aarch64::asm::{A64Asm, Cond, Label, Reg};
use crate::aarch64::regalloc::{A64AbiSlot, A64AllocResult, A64Loc, layout_args};
use crate::x64::ir::{Inst, IntBinOp, IrFunc, Op, Ty};
use crate::x64::module::{CompileBudget, X64Module};
use crate::x64::{
    CtxLayout, NativeStartupFunction, OFF_RET_SPILL_PTR, OFF_STACK_FLOOR, OFF_STORE_PTR,
    STORE_OFF_RET_SPILL_PTR, TRAP_CALL_STACK,
};
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};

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
    let mut l = LowerA64 {
        outline_blocks: outline_fixed_alloc_blocks(ir, alloc, layout, module),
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
        epilogue_ok: None,
        epilogue_trap: None,
        restore_ctx_stub: None,
        edge_tramps: Vec::new(),
        edge_tramp_cache: HashMap::new(),
        cur_bb: 0,
        cur_inst: 0,
        elided_gc_null_checks: elided_gc_null_checks(ir, budget)?,
        val_upper32_zero: None,
        live_flags: None,
    };

    for &bid in &alloc.block_order {
        if let Some(code) = trap_block_codes[bid as usize] {
            l.bb_labels[bid as usize] = l.trap_label(code);
        }
    }

    // 1. Prologue: wrap-proof prospective stack overflow floor check (elided for zero-frame leaf
    //    functions that make no calls and never adjust SP) + allocate frame + save FP/LR + callee-saved regs.
    if l.alloc.has_calls || l.alloc.frame_size > 0 {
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
        if l.alloc.frame_size > 0 {
            l.asm
                .add_i32_checked(true, SGP1, SGP1, l.alloc.frame_size, SGP3);
        }
        l.asm.mov_r(true, SGP2, Reg::SP);
        l.asm.cmp_r(true, SGP2, SGP1);
        l.asm.b_cond(Cond::Lo, stack_lbl);
    }

    if l.alloc.frame_size > 0 {
        l.asm
            .add_i32_checked(true, Reg::SP, Reg::SP, -l.alloc.frame_size, SGP3);
    }
    if l.alloc.has_calls {
        let fp_lr_off = l.alloc.saved_fp_lr_off;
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
        l.asm
            .add_i32_checked(true, Reg::FP, Reg::SP, fp_lr_off, SGP3);
    }
    {
        let mut gp_off = l.alloc.saved_gp_base;
        let mut regs = l.alloc.used_callee_gp.iter().rev().copied();
        while let Some(low) = regs.next() {
            if gp_off <= 504
                && let Some(high) = regs.next()
            {
                l.asm.stp_x(low, high, Reg::SP, gp_off);
                gp_off += 16;
            } else {
                emit_store_off(&mut l.asm, Ty::I64, Some(low), None, Reg::SP, gp_off, SGP3);
                gp_off += 8;
            }
        }
        let fps = &l.alloc.used_callee_fp;
        let mut fi = 0usize;
        while fi < fps.len() {
            let off = l.alloc.saved_fp_base + (fi as i32) * 16;
            if fi + 1 < fps.len() && (off & 15) == 0 && (-1024..=1008).contains(&off) {
                l.asm.stp_q(fps[fi], fps[fi + 1], Reg::SP, off);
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
            A64AbiSlot::Stack(off) => MoveLoc::Stack(l.alloc.frame_size + off),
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
    for (fragment, bid) in order {
        if fragment != l.asm.fragment {
            let ep = l.epilogue_ok_lbl();
            l.asm.bind(ep);
            l.emit_epilogue_body();
            l.finish_restore_ctx_stub();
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
        if bid != 0 && l.ir.blocks[bid as usize].is_loop_header {
            while (l.asm.pos() & 15) != 0 {
                l.asm.nop();
            }
        }
        let block_start = l.asm.pos();
        l.asm.bind(l.bb_labels[bid as usize]);
        if l.layout.is_store && l.ir.blocks[bid as usize].is_loop_header {
            let resume = l.asm.new_label();
            let trap = l.epilogue_trap_lbl();
            l.asm.ldr_uimm(
                true,
                SGP1,
                CTX_REG,
                crate::x64::OFF_STORE_INTERRUPT_WORD as u32,
            );
            l.asm.ldr_uimm(false, SGP1, SGP1, 0);
            l.asm.cbz(false, SGP1, resume);
            l.asm.b(trap);
            l.asm.bind(resume);
        }
        l.cur_bb = bid;
        l.live_flags = None;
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
            l.emit_inst(inst.res, inst.op, bc_guard_covered)?;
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
    for (lbl, target_bb, args) in tramps {
        l.asm.bind(lbl);
        l.emit_edge_moves(target_bb, args);
        l.asm.b(l.bb_labels[target_bb as usize]);
    }

    // 4. Emit epilogues & cold trap stubs.
    if !split && let Some(ep) = l.epilogue_ok {
        l.asm.bind(ep);
        l.emit_epilogue_body();
    }
    if l.epilogue_trap.is_some() || l.trap_prop.is_some() || !l.trap_stubs.is_empty() {
        let ep_trap = l.epilogue_trap_lbl();
        for (code, lbl) in l.trap_stubs.iter().copied() {
            l.asm.bind(lbl);
            l.asm.mov_imm32(SGP1, u32::from(code));
            l.asm.b(ep_trap);
        }
        if let Some(lbl) = l.trap_prop {
            l.asm.bind(lbl);
        }
        l.asm.bind(ep_trap);
        l.emit_epilogue_body();
    }
    l.finish_restore_ctx_stub();
    // The prologue trap runs before the frame exists; explicit Trap(CALL_STACK)
    // instructions still need the regular framed trap epilogue.
    if let Some(lbl) = l.stack_check_trap {
        l.asm.bind(lbl);
        l.asm.mov_imm32(SGP1, u32::from(TRAP_CALL_STACK));
        l.asm.ret();
    }

    let (asm, cold) = l.asm.finish()?;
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
