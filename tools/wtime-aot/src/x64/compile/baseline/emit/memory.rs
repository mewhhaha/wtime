//! Scalar and vector memory accesses share the same effective-address checks.
use super::Op;
use super::{Emitter, Top};
use crate::x64::asm::{
    Cond,
    Gp::{self, *},
    Mem,
};

fn access_size(op: u16) -> u64 {
    match op {
        0x28 | 0x2a | 0x34 | 0x35 | 0x36 | 0x38 | 0x3e => 4,
        0x29 | 0x2b | 0x37 | 0x39 => 8,
        0x2c | 0x2d | 0x30 | 0x31 | 0x3a | 0x3c => 1,
        _ => 2,
    }
}

// A later field read may extend a check across pure operations and
// other scalar loads (all fail with the same OOB trap). Stop at stores,
// changes to the address local, control flow and any other possible trap.
// The original 32 consecutive field reads fit this bounded window.
fn load_end(mut end: i32, base: usize, rest: &[Op]) -> i32 {
    let mut address = false;
    for op in rest.iter().take(96) {
        match op.opcode {
            0x28..=0x35 if address => {
                let Ok(next) = i32::try_from(u64::from(op.arg) + access_size(op.opcode)) else {
                    break;
                };
                end = end.max(next);
            }
            0x21 | 0x22 if op.arg as usize == base => break,
            0x1a..=0x1c
            | 0x20..=0x23
            | 0x28..=0x35
            | 0x41..=0x6c
            | 0x71..=0x7e
            | 0x83..=0xa7
            | 0xac
            | 0xad
            | 0xb2..=0xc4 => {}
            _ => break,
        }
        address = op.opcode == 0x20 && op.arg as usize == base;
    }
    end
}

impl Emitter<'_> {
    pub(super) fn memory_len(&mut self, reg: Gp) {
        if let Some(bytes) = self.layout.fixed_mem_bytes {
            self.a.mov_ri64(reg, bytes);
        } else {
            self.a.mov_rr(true, reg, R13);
        }
    }

    pub(super) fn memory(&mut self, op: u16, offset: u64, rest: &[Op]) -> Option<()> {
        let size = access_size(op);
        if op >= 0x36 {
            // MOV to memory accepts a byte or a sign-extended imm32.
            if size != 2
                && let Some(imm) = self.take_imm(size == 8)
            {
                let mem = self.memory_address(offset, size, &[])?;
                if size == 1 {
                    self.a.mov_mi8(mem, imm as u8);
                } else {
                    self.a.mov_mi32(size == 8, mem, imm);
                }
            } else {
                let src = self.pop_rhs(size == 8);
                let mem = self.memory_address(offset, size, &[])?;
                match size {
                    1 => self.a.mov_mr8(mem, src),
                    2 => self.a.mov_mr16(mem, src),
                    _ => self.a.mov_mr(size == 8, mem, src),
                }
            }
            return Some(());
        }
        let mem = self.memory_address(offset, size, rest)?;
        match op {
            0x28..=0x2b | 0x35 => self.a.mov_rm(size == 8, Rax, mem),
            0x2c | 0x30 => self.a.movsx_rm8(op == 0x30, Rax, mem),
            0x2d | 0x31 => self.a.movzx_rm8(false, Rax, mem),
            0x2e | 0x32 => self.a.movsx_rm16(op == 0x32, Rax, mem),
            0x2f | 0x33 => self.a.movzx_rm16(false, Rax, mem),
            0x34 => self.a.movsxd_rm(Rax, mem),
            _ => return None,
        }
        self.result();
        Some(())
    }

    pub(super) fn memory_address(&mut self, offset: u64, size: u64, loads: &[Op]) -> Option<Mem> {
        let mut end = i32::try_from(offset.checked_add(size)?).ok()?;
        // A constant load or store within the declared minimum requires
        // neither an address register nor a run-time check.
        if let Some(&Top::Constant(c)) = self.pending.last() {
            let addr = u64::from(c as u32) + offset;
            if addr + size <= self.layout.mem_min_bytes
                && let Ok(disp) = i32::try_from(addr)
            {
                self.pending.pop();
                self.height -= 1;
                return Some(Mem::base_disp(R14, disp));
            }
        }
        let source = self.pending.last().copied();
        // Register-backed memory32 locals are written through a 32-bit
        // destination, so the high half is already clear.
        let index = if let Some(Top::Local(i)) = source
            && let Some(reg) = self.local_plan[i].reg
        {
            self.pending.pop();
            self.height -= 1;
            reg
        } else {
            self.pop(Rax, false);
            Rax
        };
        let mem = Mem::indexed(R14, index, 1, offset as i32);
        // The layout enables fault recovery only for guarded memory32.
        // The index is zero extended and end fits a signed 32-bit displacement.
        if self.layout.use_guard_pages {
            return Some(mem);
        }
        if let Some(Top::Local(i)) = source {
            let local = &mut self.local_plan[i];
            if local.checked_epoch == self.epoch && local.checked_end >= end {
                return Some(mem);
            }
            end = load_end(end, i, loads);
            // On fallthrough this local covers [0, end). Wasm memory can
            // grow across calls but the accessible prefix never shrinks.
            local.checked_epoch = self.epoch;
            local.checked_end = end;
        }
        // memory32 address plus a positive i32 end cannot overflow u64.
        // Larger static offsets and memory64 use the full lowering pipeline.
        let trap = *self.oob.get_or_insert_with(|| self.a.new_label());
        if let Some(cap) = self.layout.fixed_mem_bytes {
            if cap < end as u64 {
                self.a.jmp(trap);
            } else if let Ok(limit) = u32::try_from(cap - end as u64) {
                self.a.cmp_ri(false, index, limit as i32);
                self.a.jcc(Cond::A, trap);
            }
        } else {
            self.a.lea(true, R11, Mem::base_disp(index, end));
            self.a.cmp_rr(true, R11, R13);
            self.a.jcc(Cond::A, trap);
        }
        Some(mem)
    }
}
