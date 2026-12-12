//! Vectors occupy two consecutive stack words. Materialize them before
//! scalar expressions and calls so those may freely reuse XMM registers.
use super::Emitter;
use crate::x64::asm::{
    Gp::Rax,
    RelocTarget,
    Xmm::{self, Xmm0, Xmm1, Xmm2},
};
use crate::x64::{lower::TargetIsa, simd_lower};
use wtime_validate::Immediate;

impl Emitter<'_> {
    pub(super) fn discard_vectors(&mut self, base: usize) {
        while self.vectors.last().is_some_and(|&end| end > base) {
            self.vectors.pop();
        }
    }

    pub(super) fn push_vector(&mut self) {
        self.flush();
        self.height += 2;
        self.vectors.push(self.height);
        self.a.movdqu_mx(self.operands.at(self.height - 1), Xmm0);
    }

    pub(super) fn pop_vector(&mut self, dst: Xmm) -> Option<()> {
        if self.vectors.pop()? != self.height || !self.pending.is_empty() {
            return None;
        }
        self.a.movdqu_xm(dst, self.operands.at(self.height - 1));
        self.height -= 2;
        Some(())
    }

    pub(super) fn vector(&mut self, op: u16, imm: &Immediate) -> Option<()> {
        // Use the shared SSE lowering on every target.
        let isa = TargetIsa::default();
        match (op, imm) {
            (
                0xfd00 | 0xfd0b,
                Immediate::MemArg {
                    memory: 0, offset, ..
                },
            ) => {
                if op == 0xfd0b {
                    self.pop_vector(Xmm0)?;
                }
                let addr = self.memory_address(*offset, 16, &[])?;
                if op == 0xfd0b {
                    self.a.movdqu_mx(addr, Xmm0);
                    return Some(());
                }
                self.a.movdqu_xm(Xmm0, addr);
            }
            (0xfd0c, Immediate::Bytes(bytes)) => {
                let off = self.a.add_local_rodata(16, bytes);
                self.a.movdqu_rip(Xmm0, RelocTarget::LocalRodata(off));
            }
            (0xfd11 | 0xfd13, _) => {
                self.pop(Rax, false);
                self.a.movd_xr(Xmm0, Rax);
                self.a.pshufd(Xmm0, Xmm0, 0);
            }
            (0xfd1b | 0xfd1f | 0xfd1d, Immediate::Index(lane)) => {
                self.pop_vector(Xmm0)?;
                if op == 0xfd1d {
                    self.a.pextrq(Rax, Xmm0, *lane as u8);
                } else {
                    self.a.pextrd(Rax, Xmm0, *lane as u8);
                }
                self.result();
                return Some(());
            }
            (0xfd1c | 0xfd20, Immediate::Index(lane)) => {
                self.pop(Rax, false);
                self.pop_vector(Xmm0)?;
                self.a.pinsrd(Xmm0, Rax, *lane as u8);
            }
            (0xfd52, _) => {
                self.pop_vector(Xmm2)?;
                self.pop_vector(Xmm1)?;
                self.pop_vector(Xmm0)?;
                simd_lower::emit_v128_bitselect(&mut self.a, Xmm0, Xmm0, Xmm1, false, Xmm2, isa);
            }
            (0xfd53 | 0xfd63 | 0xfd64 | 0xfd83 | 0xfd84 | 0xfda3 | 0xfda4 | 0xfdc3 | 0xfdc4, _) => {
                self.pop_vector(Xmm0)?;
                simd_lower::emit_v128_to_i32(&mut self.a, op, Rax, Xmm0, isa).ok()?;
                self.result();
                return Some(());
            }
            (0xfdab..=0xfdad, _) => {
                self.pop(Rax, false);
                self.pop_vector(Xmm1)?;
                simd_lower::emit_v128_shift(&mut self.a, op, Xmm0, Xmm1, Rax, isa).ok()?;
            }
            (0xfd68 | 0xfde3 | 0xfdf8..=0xfdfb, _) => {
                self.pop_vector(Xmm1)?;
                simd_lower::emit_v128_un_full(&mut self.a, op, Xmm0, Xmm1, self.ro, isa).ok()?;
            }
            (
                0xfd23..=0xfd4c
                | 0xfd4e..=0xfd51
                | 0xfdae
                | 0xfdb1
                | 0xfdb5
                | 0xfdb7
                | 0xfde4..=0xfde7,
                _,
            ) => {
                self.pop_vector(Xmm2)?;
                self.pop_vector(Xmm1)?;
                simd_lower::emit_v128_bin(&mut self.a, op, Xmm0, Xmm1, Xmm2).ok()?;
            }
            _ => return None,
        }
        self.push_vector();
        Some(())
    }
}
