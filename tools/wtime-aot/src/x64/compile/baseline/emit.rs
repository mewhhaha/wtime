//! Stack machine. Locals use their natural width and operand slots
//! use eight bytes. The pending suffix holds unmaterialized constants and local reads.
//! Only the last operand can be in RAX. Commit before local writes and edges.
//! The low 32 bits of an i32/f32 are significant. Addresses always zero extend.

mod memory;
mod vector;

use crate::x64::RodataConsts;
use crate::x64::asm::Xmm::Xmm0;
use crate::x64::asm::{
    Asm, Cond,
    Gp::{self, *},
    Label, Mem, RelocTarget,
};
use crate::x64::ir::Ty;
use crate::x64::module::{
    CompileBudget, MAX_FN_CODE_BYTES, MAX_FN_LOCAL_RODATA_BYTES, MAX_FRAME_BYTES, X64ConstVal,
    X64Module,
};
use crate::x64::regalloc::{
    AbiSlot, for_each_arg_slot, for_each_ret_slot, layout_rets_stack_bytes,
};
use crate::x64::{
    CtxLayout, HELPER_MEM_COPY, HELPER_MEM_FILL, HELPER_MEM_GROW, OFF_RET_SPILL_PTR,
    OFF_STACK_FLOOR, TRAP_CALL_STACK, TRAP_DIV_ZERO, TRAP_INDIRECT_CALL, TRAP_INT_OVERFLOW,
    TRAP_OOB, TRAP_TABLE_OOB, TRAP_UNREACHABLE,
};
use wtime_types::ValType;
use wtime_validate::{Immediate, Instruction};

#[derive(Clone, Copy)]
enum Top {
    Home,
    Register,
    Local(usize),
    Constant(u64),
}

// All four volatile registers are free between calls. Keep the interval
// analysis deliberately local: a temporary must start with a write, and all
// its accesses must be inside one straight-line region without a call.
const TEMPS: [Gp; 4] = [Rsi, Rdi, R8, R9];
const BIAS: i32 = 128;

#[derive(Clone, Copy)]
struct Local {
    disp: i32,
    wide: bool,
    vector: bool,
    accesses: u8,
    checked_epoch: u32,
    checked_end: i32,
    read: bool,
    temporary: bool,
    recycled: bool,
    last: u32,
    last_write: u32,
    // Depth of the sole definition, or MAX if a read can bypass it.
    def_depth: u32,
    constant: Option<u64>,
    reg: Option<Gp>,
}

impl Local {
    fn addr(self) -> Mem {
        Mem::base_disp(Rbp, self.disp)
    }

    fn load(self, a: &mut Asm, reg: Gp, wide: bool) {
        let wide = wide && self.wide;
        if let Some(src) = self.reg {
            a.mov_rr(wide, reg, src);
        } else {
            a.mov_rm(wide, reg, self.addr());
        }
    }
}

fn local_plan(
    params: &[ValType],
    locals: &[ValType],
    instructions: &[Instruction],
    budget: &CompileBudget,
) -> Result<(Vec<Local>, usize), String> {
    let mut bytes = 0;
    let mut plan: Vec<_> = params
        .iter()
        .chain(locals)
        .enumerate()
        .map(|(i, ty)| {
            let wide = matches!(ty, ValType::I64 | ValType::F64);
            let vector = *ty == ValType::V128;
            bytes += if vector {
                16
            } else if i < params.len() || wide {
                8
            } else {
                4
            };
            Local {
                disp: BIAS - bytes,
                wide,
                vector,
                accesses: 0,
                checked_epoch: 0,
                checked_end: 0,
                read: false,
                temporary: false,
                recycled: false,
                last: u32::MAX,
                last_write: 0,
                def_depth: u32::MAX,
                constant: None,
                reg: None,
            }
        })
        .collect();
    // A branch can only skip a definition by leaving its enclosing
    // block or if-arm. Remember when each currently active arm began.
    let mut scopes = vec![0];
    let mut start = 0;
    let mut loop_header = 0;
    let mut writes = Vec::new();
    for (i, ins) in instructions.iter().enumerate() {
        if i.is_multiple_of(4096) {
            budget.check_deadline()?;
        }
        let pc = i as u32;
        match (ins.opcode, &ins.immediate) {
            (op @ 0x20..=0x22, Immediate::Index(j)) => {
                let l = &mut plan[*j as usize];
                l.accesses = l.accesses.saturating_add(1);
                if l.last == u32::MAX {
                    l.temporary = op != 0x20;
                    if l.temporary {
                        l.def_depth = (scopes.len() - 1) as u32;
                        if bytes > 512 && *j as usize >= params.len() && !l.wide && !l.vector {
                            writes.push(*j as usize);
                            l.recycled = true;
                        }
                    }
                } else {
                    if l.last < start {
                        l.temporary = false;
                    }
                    if op != 0x20
                        || scopes
                            .get(l.def_depth as usize)
                            .is_none_or(|&from| from > l.last_write)
                    {
                        l.def_depth = u32::MAX;
                    }
                }
                if op == 0x20 {
                    // A read reached again through a loop backedge can outlive
                    // its lexical last use. Keep a permanent slot in that case.
                    if l.last_write < loop_header {
                        l.recycled = false;
                    }
                    l.read = true;
                } else {
                    l.last_write = pc;
                }
                l.last = pc;
            }
            (0..=5 | 0xb..=0x11 | 0x40 | 0xa8..=0xab | 0xae..=0xb1 | 0xfc00..=0xfc0b, _) => {
                if ins.opcode == 3 {
                    loop_header = pc;
                }
                match ins.opcode {
                    2..=4 => scopes.push(pc),
                    5 => *scopes.last_mut().unwrap() = pc,
                    0xb => {
                        scopes.pop();
                    }
                    _ => {}
                }
                start = pc + 1
            }
            _ => {}
        }
    }
    // Arrange frequent locals near RBP so that most accesses need just
    // a signed byte displacement. Parameters keep their ABI entry slots.
    if bytes > 256 {
        // Split the short-displacement window between common long-lived
        // locals and non-overlapping scalar intervals. Only reuse slots for
        // single definitions dominating every read. A write always commits
        // pending operands before overwriting their homes.
        let mut next = BIAS - params.len() as i32 * 8;
        let mut ends = [0u32; 32];
        let mut used = 0;
        for i in writes {
            let l = &mut plan[i];
            l.recycled &= l.read && l.def_depth != u32::MAX;
            if l.recycled {
                if let Some(slot) = ends.iter().position(|&end| end <= l.last_write) {
                    ends[slot] = l.last + 1;
                    used = used.max(slot + 1);
                    l.disp = next - 4 * (slot as i32 + 1);
                } else {
                    l.recycled = false;
                }
            }
        }
        next -= 4 * used as i32;
        let locals = &mut plan[params.len()..];
        let mut offsets = [0i32; 16];
        let width = |l: &Local| {
            if l.vector {
                16
            } else if l.wide {
                8
            } else {
                4
            }
        };
        let bucket = |l: &Local| usize::from(l.accesses.min(15));
        for l in locals.iter().filter(|l| !l.recycled) {
            offsets[bucket(l)] += width(l);
        }
        for pos in offsets.iter_mut().rev() {
            let end = next - *pos;
            *pos = next;
            next = end;
        }
        bytes = BIAS - next;
        for l in locals.iter_mut().filter(|l| !l.recycled) {
            let pos = &mut offsets[bucket(l)];
            *pos -= width(l);
            l.disp = *pos;
        }
    }
    Ok((plan, (bytes as usize).div_ceil(8)))
}

#[derive(Clone, Copy)]
struct Frame {
    base: usize,
    params: usize,
    results: usize,
    target: Label,
    otherwise: Option<Label>,
    is_loop: bool,
}

pub(super) struct Emitter<'a> {
    pub(super) a: Asm,
    m: &'a X64Module,
    layout: &'a CtxLayout,
    ro: &'a RodataConsts,
    // End positions of live two-word vectors. Only scalar values cross
    // block signatures and call boundaries as parameters or results.
    vectors: Vec<usize>,
    operands: OperandSlots,
    local_plan: Vec<Local>,
    busy_until: [u32; 4],
    height: usize,
    peak: usize,
    outgoing: i32,
    pending: Vec<Top>,
    control: Vec<Frame>,
    dead: usize,
    exit: Label,
    table_oob: Option<Label>,
    bad_call: Option<Label>,
    oob: Option<Label>,
    epoch: u32,
    unreachable: Option<Label>,
    pub(super) div_zero: Option<Label>,
    pub(super) overflow: Option<Label>,
    pub(super) comparison: Option<Cond>,
}

fn scalar(t: &ValType) -> bool {
    matches!(t, ValType::I32 | ValType::I64 | ValType::F32 | ValType::F64)
}

#[derive(Clone, Copy)]
struct OperandSlots {
    base: Gp,
    bias: i32,
}

impl OperandSlots {
    fn at(self, i: usize) -> Mem {
        Mem::base_disp(self.base, self.bias - 8 * (i as i32 + 1))
    }
}

fn slot(i: usize) -> Mem {
    Mem::base_disp(Rbp, BIAS - 8 * (i as i32 + 1))
}

pub(super) fn compile(
    body: &wtime_validate::FunctionBody,
    m: &X64Module,
    layout: &CtxLayout,
    ro: &RodataConsts,
    fi: usize,
    budget: &CompileBudget,
) -> Result<Option<Asm>, String> {
    let sig = m.func_type(fi).ok_or("x64: missing function signature")?;
    if !sig.params.iter().chain(&sig.results).all(scalar)
        || body
            .locals
            .iter()
            .any(|t| !scalar(t) && *t != ValType::V128)
    {
        return Ok(None);
    }
    let mut a = Asm::with_capacity(body.instructions.len().saturating_mul(9).min(1 << 20));
    layout.emit_tier_entry(&mut a, fi - m.imports.len());
    let early = a.new_label();
    let done = a.new_label();
    let exit = a.new_label();
    // Patch the two imm32 fields once the peak operand and outgoing argument
    // areas are known. Check before the first push, including the saved RBP.
    a.mov_rm(true, R11, Mem::base_disp(R15, OFF_STACK_FLOOR));
    a.add_ri(true, R11, MAX_FRAME_BYTES);
    let check = a.code.len() - 4;
    a.cmp_rr(true, Rsp, R11);
    a.jcc(Cond::B, early);
    a.push(Rbp);
    a.lea(true, Rbp, Mem::base_disp(Rsp, -BIAS));
    a.sub_ri(true, Rsp, MAX_FRAME_BYTES);
    let reserve = a.code.len() - 4;

    // Nested calls can overwrite the context field. Save our caller's
    // return pointer in a private slot between locals and stack operands.
    let (local_plan, saved) = local_plan(&sig.params, &body.locals, &body.instructions, budget)?;
    let spills = layout_rets_stack_bytes(sig.results.iter().copied().map(Ty::from_val))? > 0;
    // Beyond 32 words the operands no longer fit disp8 relative to RBP.
    // Use callee-saved RBX as a second base and restore it on every exit.
    let saved_rbx = saved + usize::from(spills);
    let separate = saved_rbx >= 32 && body.instructions.len() >= 64;
    let locals = saved_rbx + usize::from(separate);
    if locals > MAX_FRAME_BYTES as usize / 8 {
        return Ok(None);
    }
    if spills {
        a.mov_rm(true, R11, Mem::base_disp(R15, OFF_RET_SPILL_PTR));
        a.mov_mr(true, slot(saved), R11);
    }
    let operands = if separate {
        a.mov_mr(true, slot(saved_rbx), Rbx);
        a.lea(true, Rbx, Mem::base_disp(Rbp, -(locals as i32) * 8));
        OperandSlots {
            base: Rbx,
            bias: BIAS,
        }
    } else {
        OperandSlots {
            base: Rbp,
            bias: BIAS - (locals as i32) * 8,
        }
    };
    let mut e = Emitter {
        a,
        m,
        layout,
        ro,
        vectors: Vec::new(),
        operands,
        local_plan,
        busy_until: [0; 4],
        height: 0,
        peak: 0,
        outgoing: 0,
        pending: Vec::new(),
        dead: 0,
        control: vec![Frame {
            base: 0,
            params: 0,
            results: sig.results.len(),
            target: done,
            otherwise: None,
            is_loop: false,
        }],
        exit,
        table_oob: None,
        bad_call: None,
        oob: None,
        epoch: 0,
        unreachable: None,
        div_zero: None,
        overflow: None,
        comparison: None,
    };
    e.incoming(&sig.params)?;
    if body.locals.len() > 8 {
        e.a.lea(true, Rdi, slot(saved - 1));
        e.a.mov_ri32(Rcx, (saved - sig.params.len()) as u32);
        e.a.xor_rr(false, Rax, Rax);
        e.a.rep_stosq();
    } else {
        for i in sig.params.len()..saved {
            e.a.mov_mi32(true, slot(i), 0);
        }
    }
    for (pc, ins) in body.instructions.iter().enumerate() {
        if pc.is_multiple_of(1024) {
            budget.check_deadline()?;
        }
        if e.instruction(pc as u32, ins).is_none()
            || e.a.code.len() > MAX_FN_CODE_BYTES
            || e.a.local_rodata.len() > MAX_FN_LOCAL_RODATA_BYTES
        {
            return Ok(None);
        }
        e.peak = e.peak.max(e.height);
        if e.peak + locals > MAX_FRAME_BYTES as usize / 8 {
            return Ok(None);
        }
    }
    if !e.control.is_empty() || e.height != sig.results.len() {
        return Ok(None);
    }
    let bytes = (((locals + e.peak) * 8 + 15) & !15) as i32 + e.outgoing;
    if bytes > MAX_FRAME_BYTES {
        return Ok(None);
    }
    let a = &mut e.a;
    a.code[check..check + 4].copy_from_slice(&(bytes + 8).to_le_bytes());
    a.code[reserve..reserve + 4].copy_from_slice(&bytes.to_le_bytes());
    if spills {
        a.mov_rm(true, R10, slot(saved));
    }
    for_each_ret_slot(sig.results.iter().copied().map(Ty::from_val), |i, loc| {
        let src = operands.at(i);
        if let AbiSlot::Stack(off) = loc {
            let wide = matches!(sig.results[i], ValType::I64 | ValType::F64);
            a.mov_rm(wide, R11, src);
            a.mov_mr(wide, Mem::base_disp(R10, off), R11);
        } else {
            load_abi(a, sig.results[i], src, loc);
        }
    })?;
    a.xor_rr(false, R11, R11);
    a.bind(exit);
    if separate {
        a.mov_rm(true, Rbx, slot(saved_rbx));
    }
    a.lea(true, Rsp, Mem::base_disp(Rbp, BIAS));
    a.pop(Rbp);
    a.ret();
    a.bind(early);
    a.mov_ri32(R11, u32::from(TRAP_CALL_STACK));
    a.ret();
    for (label, code) in [
        (e.table_oob, TRAP_TABLE_OOB),
        (e.bad_call, TRAP_INDIRECT_CALL),
        (e.oob, TRAP_OOB),
        (e.unreachable, TRAP_UNREACHABLE),
        (e.div_zero, TRAP_DIV_ZERO),
        (e.overflow, TRAP_INT_OVERFLOW),
    ] {
        if let Some(l) = label {
            a.bind(l);
            a.mov_ri32(R11, u32::from(code));
            a.jmp(exit);
        }
    }
    if a.code.len() > MAX_FN_CODE_BYTES {
        return Ok(None);
    }
    budget.charge_code(a.code.len())?;
    budget.charge_rodata(a.local_rodata.len())?;
    a.finish_baseline_labels()?;
    Ok(Some(e.a))
}

fn load_abi(a: &mut Asm, t: ValType, src: Mem, loc: AbiSlot) {
    match loc {
        AbiSlot::Gp(g) => a.mov_rm(t == ValType::I64, g, src),
        AbiSlot::Xmm(x) if t == ValType::F32 => a.movss_xm(x, src),
        AbiSlot::Xmm(x) => a.movsd_xm(x, src),
        AbiSlot::Stack(off) => {
            a.mov_rm(matches!(t, ValType::I64 | ValType::F64), R11, src);
            a.mov_mr(true, Mem::base_disp(Rsp, off), R11);
        }
    }
}

fn save_abi(a: &mut Asm, t: ValType, dst: Mem, loc: AbiSlot) {
    match loc {
        AbiSlot::Gp(g) => a.mov_mr(true, dst, g),
        AbiSlot::Xmm(x) if t == ValType::F32 => a.movss_mx(dst, x),
        AbiSlot::Xmm(x) => a.movsd_mx(dst, x),
        AbiSlot::Stack(_) => unreachable!(),
    }
}

impl Emitter<'_> {
    fn incoming(&mut self, params: &[ValType]) -> Result<(), String> {
        for_each_arg_slot(params.iter().copied().map(Ty::from_val), |i, loc| {
            if let AbiSlot::Stack(off) = loc {
                let src = Mem::base_disp(Rbp, off + 16 + BIAS);
                self.a.mov_rm(true, R11, src);
                self.a.mov_mr(true, slot(i), R11);
            } else {
                save_abi(&mut self.a, params[i], slot(i), loc);
            }
        })?;
        Ok(())
    }

    fn store_constant(a: &mut Asm, dst: Mem, c: u64) {
        if let Ok(imm) = i32::try_from(c as i64) {
            a.mov_mi32(true, dst, imm);
        } else {
            a.mov_ri64(R11, c);
            a.mov_mr(true, dst, R11);
        }
    }

    fn flush(&mut self) {
        let start = self.height - self.pending.len();
        for (i, operand) in self.pending.drain(..).enumerate() {
            let dst = self.operands.at(start + i);
            match operand {
                Top::Home => {}
                Top::Register => self.a.mov_mr(true, dst, Rax),
                Top::Local(index) => {
                    let local = self.local_plan[index];
                    if let Some(reg) = local.reg {
                        self.a.mov_mr(local.wide, dst, reg);
                    } else {
                        local.load(&mut self.a, R11, true);
                        self.a.mov_mr(true, dst, R11);
                    }
                }
                Top::Constant(c) => Self::store_constant(&mut self.a, dst, c),
            }
        }
    }

    /// An x86-64 ALU immediate sign-extends from 32 bits.
    pub(super) fn take_imm(&mut self, wide: bool) -> Option<i32> {
        let Top::Constant(c) = *self.pending.last()? else {
            return None;
        };
        let imm = if wide {
            i32::try_from(c as i64).ok()?
        } else {
            c as i32
        };
        self.pending.pop();
        self.height -= 1;
        Some(imm)
    }

    pub(super) fn pop(&mut self, reg: Gp, wide: bool) {
        self.height -= 1;
        match self.pending.pop().unwrap_or(Top::Home) {
            Top::Register => self.a.mov_rr(wide, reg, Rax),
            Top::Home => self.a.mov_rm(wide, reg, self.operands.at(self.height)),
            Top::Local(i) => self.local_plan[i].load(&mut self.a, reg, wide),
            Top::Constant(c) if wide => self.a.mov_ri64(reg, c),
            Top::Constant(c) => self.a.mov_ri32(reg, c as u32),
        }
    }

    fn push(&mut self, value: Top) {
        if let Some(top @ Top::Register) = self.pending.last_mut() {
            self.a.mov_mr(true, self.operands.at(self.height - 1), Rax);
            *top = Top::Home;
        }
        self.pending.push(value);
        self.height += 1;
    }

    pub(super) fn result(&mut self) {
        debug_assert!(!matches!(self.pending.last(), Some(Top::Register)));
        self.pending.push(Top::Register);
        self.height += 1;
    }

    pub(super) fn propagate(&mut self) {
        self.a.test_rr(false, R11, R11);
        self.a.jcc(Cond::Ne, self.exit);
    }

    fn call(&mut self, index: u32, table: Option<u32>) -> Option<()> {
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
        // A pending register operand can alias an outgoing argument register.
        if self
            .pending
            .iter()
            .any(|op| matches!(op,Top::Local(i) if self.local_plan[*i].reg.is_some()))
        {
            self.flush();
        }
        // Marshal local.get arguments from their local homes. Only materialize
        // live operands below the argument list. R11 is the sole scratch here.
        let first = self.height - self.pending.len();
        self.height -= sig.params.len();
        let base = self.height;
        let bytes = for_each_arg_slot(sig.params.iter().copied().map(Ty::from_val), |i, loc| {
            let operand = (self.height + i)
                .checked_sub(first)
                .and_then(|j| self.pending.get(j))
                .copied()
                .unwrap_or(Top::Home);
            if let AbiSlot::Gp(reg) = loc {
                match operand {
                    Top::Constant(c) => {
                        if sig.params[i] == ValType::I32 {
                            self.a.mov_ri32(reg, c as u32);
                        } else {
                            self.a.mov_ri64(reg, c);
                        }
                        return;
                    }
                    Top::Register => {
                        self.a.mov_rr(sig.params[i] == ValType::I64, reg, Rax);
                        return;
                    }
                    _ => {}
                }
            }
            let dst = self.operands.at(base + i);
            let src = match operand {
                Top::Home => dst,
                Top::Local(j) => self.local_plan[j].addr(),
                Top::Register => {
                    self.a.mov_mr(true, dst, Rax);
                    dst
                }
                Top::Constant(c) => {
                    Self::store_constant(&mut self.a, dst, c);
                    dst
                }
            };
            load_abi(&mut self.a, sig.params[i], src, loc);
        })
        .ok()?;
        self.pending.truncate(self.height.saturating_sub(first));
        self.flush();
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

    fn branch(&mut self, depth: u32, when: Option<Cond>) -> Option<()> {
        let f = self.control[self.control.len() - 1 - depth as usize];
        let count = if f.is_loop { f.params } else { f.results };
        let src = self.height.checked_sub(count)?;
        if src == f.base || count == 0 {
            if let Some(c) = when {
                self.a.jcc(c, f.target);
            } else {
                self.a.jmp(f.target);
            }
        } else {
            if count > 1024 || self.a.code.len() > MAX_FN_CODE_BYTES {
                return None;
            }
            // Copy downward so overlapping branch arguments remain intact.
            let skip = self.a.new_label();
            if let Some(c) = when {
                self.a.jcc(c.invert(), skip);
            }
            for i in 0..count {
                self.a.mov_rm(true, R10, self.operands.at(src + i));
                self.a.mov_mr(true, self.operands.at(f.base + i), R10);
            }
            self.a.jmp(f.target);
            self.a.bind(skip);
        }
        Some(())
    }

    /// Consume an adjacent comparison in flags, without materializing a
    /// boolean. Flushing older stack operands emits flag-preserving moves.
    fn condition(&mut self) -> Cond {
        if let Some(cc) = self.comparison.take() {
            self.pending.pop();
            self.height -= 1;
            self.flush();
            cc
        } else {
            self.pop(Rax, false);
            self.flush();
            self.a.test_rr(false, Rax, Rax);
            Cond::Ne
        }
    }

    fn instruction(&mut self, pc: u32, ins: &Instruction) -> Option<()> {
        use Immediate::*;
        let op = ins.opcode;
        if !matches!(op, 4 | 0xd)
            && let Some(cc) = self.comparison.take()
        {
            self.a.setcc(cc, Rax);
            self.a.movzx_rr8(Rax, Rax);
        }
        if self.dead != 0 {
            match op {
                2..=4 => self.dead += 1,
                0x0b => self.dead -= 1,
                5 if self.dead == 1 => self.dead = 0,
                0x1f => return Option::None,
                _ => {}
            }
            if self.dead != 0 {
                return Some(());
            }
        }
        // A loop header, else arm or end can be reached without executing
        // earlier checks. Local writes invalidate just the affected value.
        if matches!(op, 3 | 5 | 0xb) {
            self.epoch = pc + 1;
        }
        match (op, &ins.immediate) {
            (0, _) => {
                let l = *self.unreachable.get_or_insert_with(|| self.a.new_label());
                self.a.jmp(l);
                self.dead = 1;
                self.pending.clear();
            }
            (1, _) => {}
            (2..=4, imm) => {
                let (params, results) = match *imm {
                    Block(-64) => (0, 0),
                    Block(-4..=-1) => (0, 1),
                    Block(idx) if idx >= 0 => {
                        let ty = self.m.module_types.get(idx as usize)?;
                        if !ty.params.iter().chain(&ty.results).all(scalar) {
                            return Option::None;
                        }
                        (ty.params.len(), ty.results.len())
                    }
                    _ => return Option::None,
                };
                let target = self.a.new_label();
                let otherwise = if op == 4 {
                    let cc = self.condition();
                    let l = self.a.new_label();
                    self.a.jcc(cc.invert(), l);
                    Some(l)
                } else {
                    self.flush();
                    Option::None
                };
                if op == 3 {
                    self.a.bind(target);
                }
                self.control.push(Frame {
                    base: self.height - params,
                    params,
                    results,
                    target,
                    otherwise,
                    is_loop: op == 3,
                });
            }
            (5, _) => {
                self.flush();
                let f = self.control.last_mut()?;
                self.a.jmp(f.target);
                self.a.bind(f.otherwise.take()?);
                self.height = f.base + f.params;
                let base = f.base;
                self.discard_vectors(base);
            }
            (0xb, _) => {
                self.flush();
                let f = self.control.pop()?;
                if let Some(l) = f.otherwise {
                    self.a.bind(l);
                }
                if !f.is_loop {
                    self.a.bind(f.target);
                }
                self.height = f.base + f.results;
                self.discard_vectors(f.base);
            }
            (0xc, Index(depth)) | (0xd, Index(depth)) => {
                if op == 0xd {
                    let cc = self.condition();
                    self.branch(*depth, Some(cc))?;
                } else {
                    self.flush();
                    self.branch(*depth, Option::None)?;
                    self.dead = 1;
                }
            }
            (0xe, BrTable(labels, default)) if labels.len() <= 64 => {
                self.pop(Rax, false);
                self.flush();
                for (i, &depth) in labels.iter().enumerate() {
                    self.a.cmp_ri(false, Rax, i as i32);
                    self.branch(depth, Some(Cond::E))?;
                }
                self.branch(*default, Option::None)?;
                self.dead = 1;
            }
            (0xf, _) => {
                self.flush();
                self.branch((self.control.len() - 1) as u32, Option::None)?;
                self.dead = 1;
            }
            (0x10, Index(fi)) => self.call(*fi, Option::None)?,
            (0x11, Pair(ty, table)) => self.call(*ty, Some(*table))?,
            (0x1a, _) if self.vectors.last() == Some(&self.height) => {
                self.vectors.pop();
                self.height -= 2;
            }
            (0x1a, _) => {
                self.height -= 1;
                self.pending.pop();
            }
            (0x1b | 0x1c, _) => {
                self.pop(Rcx, false);
                if self.vectors.last() == Some(&self.height) {
                    return Option::None;
                }
                self.pop(Rdx, true);
                self.pop(Rax, true);
                self.a.test_rr(false, Rcx, Rcx);
                self.a.cmovcc(Cond::E, true, Rax, Rdx);
                self.result();
            }
            (0x20..=0x22, Index(i)) if self.local_plan[*i as usize].vector => {
                let addr = self.local_plan[*i as usize].addr();
                if op == 0x20 {
                    self.a.movdqu_xm(Xmm0, addr);
                } else {
                    self.pop_vector(Xmm0)?;
                    self.a.movdqu_mx(addr, Xmm0);
                }
                if op != 0x21 {
                    self.push_vector();
                }
            }
            (0x20, Index(i)) => {
                let i = *i as usize;
                self.push(
                    self.local_plan[i]
                        .constant
                        .map_or(Top::Local(i), Top::Constant),
                );
            }
            (0x21 | 0x22, Index(i)) => {
                let i = *i as usize;
                self.local_plan[i].checked_end = 0;
                if !self.local_plan[i].read {
                    if op == 0x21 {
                        self.height -= 1;
                        self.pending.pop();
                    }
                    return Some(());
                }
                // All reads are dominated by this one write. Reuse an
                // immutable source home or rematerialize its constant.
                if self.local_plan[i].def_depth != u32::MAX {
                    let alias = match self.pending.last().copied() {
                        Some(Top::Constant(c)) => {
                            self.local_plan[i].constant = Some(c);
                            true
                        }
                        Some(Top::Local(src))
                            if !self.local_plan[src].recycled
                                && self.local_plan[src].reg.is_none()
                                && self.local_plan[src].last_write < pc =>
                        {
                            self.local_plan[i].disp = self.local_plan[src].disp;
                            true
                        }
                        _ => false,
                    };
                    if alias {
                        if op == 0x21 {
                            self.height -= 1;
                            self.pending.pop();
                        }
                        return Some(());
                    }
                }
                let local = &mut self.local_plan[i];
                if local.temporary {
                    // Choose a home at the first write only. Switching from
                    // memory at a later write could invalidate pending reads.
                    local.temporary = false;
                    if let Some(j) = self.busy_until.iter().position(|&end| end <= pc) {
                        local.reg = Some(TEMPS[j]);
                        self.busy_until[j] = local.last + 1;
                    }
                }
                let dst = *local;
                if let Some(reg) = dst.reg
                    && self.pending.len() <= 1
                {
                    self.pop(reg, dst.wide);
                    if op == 0x22 {
                        self.push(Top::Local(i));
                    }
                } else {
                    // A store only observes the low bits of its input.
                    // Keep a register result in place without mov eax,eax.
                    self.pop(Rax, true);
                    // Commit snapshots before modifying a local or reusing a register.
                    self.flush();
                    if let Some(reg) = dst.reg {
                        self.a.mov_rr(dst.wide, reg, Rax);
                    } else {
                        self.a.mov_mr(dst.wide, dst.addr(), Rax);
                    }
                    if op == 0x22 {
                        self.result();
                    }
                }
            }
            (0x23 | 0x24, Index(g)) => self.global(*g, op == 0x24)?,
            (
                0x28..=0x3e,
                MemArg {
                    memory: 0, offset, ..
                },
            ) => self.memory(op, *offset)?,
            (0x3f, Index(0)) => {
                self.flush();
                self.memory_len(Rax);
                self.a.shr_imm(true, Rax, self.layout.mem_page_size_log2);
                self.result();
            }
            (0x40, Index(0)) => {
                self.flush();
                self.pop(Rdi, false);
                self.a.call_reloc(RelocTarget::Helper(HELPER_MEM_GROW));
                self.result();
            }
            (0x41, I32(c)) => self.push(Top::Constant(u64::from(*c as u32))),
            (0x42, I64(c)) => self.push(Top::Constant(*c as u64)),
            (0x43, F32(c)) => self.push(Top::Constant(u64::from(*c))),
            (0x44, F64(c)) => self.push(Top::Constant(*c)),
            (0xfc0a, Pair(0, 0)) | (0xfc0b, Index(0)) => {
                self.flush();
                self.pop(Rdx, false);
                self.pop(Rsi, false);
                self.pop(Rdi, false);
                self.a.call_reloc(RelocTarget::Helper(if op == 0xfc0a {
                    HELPER_MEM_COPY
                } else {
                    HELPER_MEM_FILL
                }));
                self.propagate();
            }
            (0xa8..=0xab | 0xae..=0xb1 | 0xfc00..=0xfc07, _) => {
                self.flush();
                self.numeric(op)?;
            }
            (0xfd00..=0xfdff, imm) => self.vector(op, imm)?,
            _ => self.numeric(op)?,
        }
        Some(())
    }

    fn global(&mut self, g: u32, write: bool) -> Option<()> {
        let i = g as usize;
        let ty = self.m.globals[i].0;
        if !scalar(&ty) {
            return None;
        }
        if let Some(c) = self.m.global_consts[i] {
            self.push(Top::Constant(match c {
                X64ConstVal::I32(v) => u64::from(v as u32),
                X64ConstVal::I64(v) => v as u64,
                X64ConstVal::F32(v) => u64::from(v),
                X64ConstVal::F64(v) => v,
                _ => return None,
            }));
            return Some(());
        }
        let wide = matches!(ty, ValType::I64 | ValType::F64);
        if write {
            self.pop(Rax, wide);
        } else {
            self.flush();
        }
        let pinned = if self.layout.pinned_global == Some(g) {
            Some(R12)
        } else if self.layout.pinned_global_2 == Some(g) {
            Some(R13)
        } else {
            None
        };
        if let Some(reg) = pinned {
            if write {
                self.a.mov_rr(wide, reg, Rax);
            } else {
                self.a.mov_rr(wide, Rax, reg);
            }
        } else {
            let addr = Mem::base_disp(R15, self.layout.global_offs[i]);
            if write {
                self.a.mov_mr(wide, addr, Rax);
            } else {
                self.a.mov_rm(wide, Rax, addr);
            }
        }
        if !write {
            self.result();
        }
        Some(())
    }
}
