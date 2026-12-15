//! Linear memory, tables, globals, atomics, and memory operand folding.

use super::arith::cmp_to_cond;
use super::moves::{MoveLoc, emit_fp_load, emit_fp_store, emit_parallel_moves};
use super::{Lower, SCRATCH_FP1, SCRATCH_FP2, SCRATCH_GP1, SCRATCH_GP2};
use crate::x64::asm::{Cond, Gp, Mem, RelocTarget};
use crate::x64::ir::{
    AtomicRmwOp, AtomicWidth, ByteMaskCombine, CmpBranchKind, FloatBinOp, IntBinOp, LoadKind, Op,
    StoreKind, Term, Ty, Val,
};
use crate::x64::regalloc::{HOST_RO_BASE, HOST_RO_LEN, Loc, RematConst};
use crate::x64::{
    HELPER_ATOMIC_NOTIFY, HELPER_ATOMIC_WAIT, HELPER_EXTRA_MEM_COPY, HELPER_EXTRA_MEM_FILL,
    HELPER_EXTRA_MEM_GROW, HELPER_MEM_COPY, HELPER_MEM_FILL, HELPER_MEM_GROW, HELPER_MEM_INIT,
    HELPER_TABLE_COPY, HELPER_TABLE_FILL, HELPER_TABLE_GROW, HELPER_TABLE_INIT, OFF_MEM_LEN,
    OFF_MEM_RESERVE_BYTES, OFF_SCRATCH_TMP, OFF_STORE_MEM_DESCS, OFF_STORE_TABLE_DESCS,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum StoreAddrScratch {
    /// `mem` does not reference `SCRATCH_GP1`.
    None,
    /// `SCRATCH_GP1` holds a wide byte offset relative to `R14` (memory 0 base).
    Mem0OffsetInSgp1,
    /// `SCRATCH_GP1` holds an absolute host pointer (extra memory `1..N`).
    AbsPtrInSgp1,
}

impl<'a> Lower<'a> {
    pub(super) fn emit_speculation_barrier(&mut self) {
        if self.layout.spectre_mitigations {
            self.asm.lfence();
        }
    }

    /// Emits a bounds check for a linear-memory 0 access `[addr + offset .. addr + offset + access_bytes)`.
    ///
    /// When `spectre_mitigations` is enabled and the minimum guaranteed linear-memory size covers
    /// `access_bytes`, this uses branchless Speculative Load Hardening (`cmp + jae + sbb + and`)
    /// instead of a pipeline-draining `lfence`, returning `(clamped_addr_reg, effective_offset)`
    /// whose speculative address always lands strictly within `[R14 .. R14 + mem_min_bytes)`.
    /// Modules starting with 0 pages (`mem_min_bytes < access_bytes`) fall back to `lfence`.
    pub(super) fn emit_bounds_check_for_access(
        &mut self,
        addr: Gp,
        offset: u64,
        access_bytes: u64,
    ) -> (Gp, u64) {
        if !self.layout.spectre_mitigations || (self.layout.is_store && self.module.memory_shared) {
            self.emit_bounds_check(addr, offset.saturating_add(access_bytes));
            return (addr, offset);
        }
        let oob = self.trap_oob_lbl();
        let Some(end_off) = offset.checked_add(access_bytes) else {
            self.asm.jmp(oob);
            return (addr, offset);
        };
        // Case 1: Fixed-size memory (`min == max`) with static `offset <= i32::MAX`.
        if let Some(cap) = self.layout.fixed_mem_bytes {
            if end_off > cap {
                self.asm.jmp(oob);
                return (addr, offset);
            }
            if access_bytes >= 1 && offset <= i32::MAX as u64 {
                let limit_plus_1 = cap - (end_off - 1);
                if let Ok(imm32) = i32::try_from(limit_plus_1) {
                    self.asm.cmp_ri(true, addr, imm32);
                } else {
                    self.asm.mov_ri64(SCRATCH_GP1, limit_plus_1);
                    self.asm.cmp_rr(true, addr, SCRATCH_GP1);
                }
                self.asm.jcc(Cond::Ae, oob);
                self.asm.sbb_rr(true, SCRATCH_GP1, SCRATCH_GP1);
                if addr != SCRATCH_GP2 {
                    self.asm.mov_rr(self.layout.memory64, SCRATCH_GP2, addr);
                } else if !self.layout.memory64 {
                    self.asm.mov_rr(false, SCRATCH_GP2, SCRATCH_GP2);
                }
                self.asm.and_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                return (SCRATCH_GP2, offset);
            }
            self.emit_bounds_check(addr, end_off);
            return (addr, offset);
        }
        // Case 2: Dynamic memory where `[R14 + offset .. R14 + offset + access_bytes)` is
        // statically guaranteed in-bounds (`end_off <= mem_min_bytes`) and `offset <= i32::MAX`.
        if access_bytes >= 1
            && end_off <= self.layout.mem_min_bytes
            && offset <= i32::MAX as u64
            && let Ok(neg_adj) = i32::try_from(-((end_off - 1) as i64))
        {
            if neg_adj == 0 {
                self.asm.cmp_rr(true, addr, Gp::R13);
            } else {
                self.asm
                    .lea(true, SCRATCH_GP1, Mem::base_disp(Gp::R13, neg_adj));
                self.asm.cmp_rr(true, addr, SCRATCH_GP1);
            }
            self.asm.jcc(Cond::Ae, oob);
            self.asm.sbb_rr(true, SCRATCH_GP1, SCRATCH_GP1);
            if addr != SCRATCH_GP2 {
                self.asm.mov_rr(self.layout.memory64, SCRATCH_GP2, addr);
            } else if !self.layout.memory64 {
                self.asm.mov_rr(false, SCRATCH_GP2, SCRATCH_GP2);
            }
            self.asm.and_rr(true, SCRATCH_GP2, SCRATCH_GP1);
            return (SCRATCH_GP2, offset);
        }
        // Case 3: Dynamic memory with `mem_min_bytes >= access_bytes` (large offset > mem_min_bytes):
        // check and branchlessly clamp the full effective byte offset `eff = addr + offset` to `0`.
        if access_bytes >= 1 && self.layout.mem_min_bytes >= access_bytes {
            if addr != SCRATCH_GP2 {
                self.asm.mov_rr(self.layout.memory64, SCRATCH_GP2, addr);
            } else if !self.layout.memory64 {
                self.asm.mov_rr(false, SCRATCH_GP2, SCRATCH_GP2);
            }
            if offset != 0 {
                if let Ok(imm) = i32::try_from(offset) {
                    self.asm.add_ri(true, SCRATCH_GP2, imm);
                } else {
                    self.asm.mov_ri64(SCRATCH_GP1, offset);
                    self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                }
                if self.layout.memory64 || offset > u32::MAX as u64 {
                    self.asm.jcc(Cond::B, oob);
                    self.asm.sbb_rr(true, SCRATCH_GP1, SCRATCH_GP1);
                    self.asm.not(true, SCRATCH_GP1);
                    self.asm.and_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                }
            }
            let adj = (access_bytes - 1) as i32;
            if adj == 0 {
                self.asm.cmp_rr(true, SCRATCH_GP2, Gp::R13);
            } else {
                self.asm
                    .lea(true, SCRATCH_GP1, Mem::base_disp(Gp::R13, -adj));
                self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
            }
            self.asm.jcc(Cond::Ae, oob);
            self.asm.sbb_rr(true, SCRATCH_GP1, SCRATCH_GP1);
            self.asm.and_rr(true, SCRATCH_GP2, SCRATCH_GP1);
            return (SCRATCH_GP2, 0);
        }
        // Case 4: `min_pages == 0` (memory may be empty/NULL) — fall back to `lfence`.
        self.emit_bounds_check(addr, end_off);
        (addr, offset)
    }

    /// Checks an extra-memory access and returns an x64 memory operand for it.
    pub(super) fn emit_extra_mem_addr_checked(&mut self, mem: u32, addr: Val, offset: u64) -> Mem {
        let ar = self.gp_read(addr, SCRATCH_GP2);
        let index = if ar == SCRATCH_GP2 || self.is_upper32_zero(addr) {
            ar
        } else {
            self.asm.mov_rr(false, SCRATCH_GP2, ar);
            SCRATCH_GP2
        };
        let cached = self.alloc.cached_host_ro == Some(mem);
        match i32::try_from(offset) {
            Ok(disp) => {
                let base = if cached {
                    HOST_RO_BASE
                } else {
                    let desc_off = self.layout.mem_desc_off(mem);
                    self.asm
                        .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, desc_off));
                    SCRATCH_GP1
                };
                Mem::indexed(base, index, 1, disp)
            }
            Err(_) => {
                if index != SCRATCH_GP2 {
                    self.asm.mov_rr(false, SCRATCH_GP2, index);
                }
                self.asm.mov_ri64(SCRATCH_GP1, offset);
                self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                let base = if cached {
                    HOST_RO_BASE
                } else {
                    let desc_off = self.layout.mem_desc_off(mem);
                    self.asm
                        .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, desc_off));
                    SCRATCH_GP1
                };
                Mem::indexed(base, SCRATCH_GP2, 1, 0)
            }
        }
    }

    pub(super) fn emit_extra_mem_addr(
        &mut self,
        mem: u32,
        addr: Val,
        offset: u64,
        access_bytes: u64,
    ) -> Mem {
        let is64 = self.layout.mem_is64(mem);
        let ar = self.gp_read(addr, SCRATCH_GP2);
        let oob = self.trap_oob_lbl();
        if self.layout.is_store {
            if !is64 || ar != SCRATCH_GP2 {
                self.asm.mov_rr(is64, SCRATCH_GP2, ar);
            }
            if offset != 0 {
                if let Ok(imm) = i32::try_from(offset) {
                    self.asm.add_ri(true, SCRATCH_GP2, imm);
                } else {
                    self.asm.mov_ri64(SCRATCH_GP1, offset);
                    self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                }
                if is64 || offset > u32::MAX as u64 {
                    self.asm.jcc(Cond::B, oob);
                }
            }
            self.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(Gp::R15, OFF_STORE_MEM_DESCS),
            );
            self.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(SCRATCH_GP1, (mem as i32) * 8),
            );
            if access_bytes > 0 {
                self.asm.add_ri(true, SCRATCH_GP2, access_bytes as i32);
                if is64 || offset.saturating_add(access_bytes) > u32::MAX as u64 {
                    self.asm.jcc(Cond::B, oob);
                }
            }
            self.asm
                .cmp_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 8));
            self.asm.jcc(Cond::A, oob);
            self.emit_speculation_barrier();
            if access_bytes > 0 {
                self.asm.sub_ri(true, SCRATCH_GP2, access_bytes as i32);
            }
            self.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP1, 0));
            return Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 1, 0);
        }
        let desc_off = self.layout.mem_desc_off(mem);
        if self.layout.spectre_mitigations && self.layout.mem_min_bytes_idx(mem) >= access_bytes {
            if !is64 || ar != SCRATCH_GP2 {
                self.asm.mov_rr(is64, SCRATCH_GP2, ar);
            }
            if offset != 0 {
                if let Ok(imm) = i32::try_from(offset) {
                    self.asm.add_ri(true, SCRATCH_GP2, imm);
                } else {
                    self.asm.mov_ri64(SCRATCH_GP1, offset);
                    self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                }
                if is64 || offset > u32::MAX as u64 {
                    self.asm.jcc(Cond::B, oob);
                    self.asm.sbb_rr(true, SCRATCH_GP1, SCRATCH_GP1);
                    self.asm.not(true, SCRATCH_GP1);
                    self.asm.and_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                }
            }
            // `SCRATCH_GP1 = mem_len - (access_bytes - 1)` (cannot underflow: `mem_len >= access_bytes`).
            self.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, desc_off + 8));
            let adj = (access_bytes - 1) as i32;
            if adj != 0 {
                self.asm.sub_ri(true, SCRATCH_GP1, adj);
            }
            self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
            self.asm.jcc(Cond::Ae, oob);
            self.asm.sbb_rr(true, SCRATCH_GP1, SCRATCH_GP1);
            self.asm.and_rr(true, SCRATCH_GP2, SCRATCH_GP1);
            self.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, desc_off));
            return Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 1, 0);
        }

        // Compare the last byte against the actual byte length. Memory32 addresses
        // must be zero-extended, since this check also covers bindings of 4 GiB.
        let index = if is64 || ar == SCRATCH_GP2 || self.is_upper32_zero(addr) {
            ar
        } else {
            self.asm.mov_rr(false, SCRATCH_GP2, ar);
            SCRATCH_GP2
        };
        let Some(last_off) = offset.checked_add(access_bytes - 1) else {
            self.asm.jmp(oob);
            return Mem::base(SCRATCH_GP1);
        };
        let disp = i32::try_from(offset);
        // Keep a wide offset in the index register after checking it, then use
        // a small negative displacement to address the first byte of the access.
        let last = if last_off == 0 {
            index
        } else {
            let last = if disp.is_ok() {
                SCRATCH_GP1
            } else {
                SCRATCH_GP2
            };
            let may_wrap = is64 || last_off > u64::MAX - u64::from(u32::MAX);
            if let Ok(imm) = i32::try_from(last_off) {
                if may_wrap {
                    self.asm.mov_rr(true, last, index);
                    self.asm.add_ri(true, last, imm);
                } else {
                    self.asm.lea(true, last, Mem::base_disp(index, imm));
                }
            } else {
                self.asm.mov_ri64(SCRATCH_GP1, last_off);
                self.asm.add_rr(true, SCRATCH_GP1, index);
                if last != SCRATCH_GP1 {
                    self.asm.mov_rr(true, last, SCRATCH_GP1);
                }
            }
            if may_wrap {
                self.asm.jcc(Cond::B, oob);
            }
            last
        };
        let cached = self.alloc.cached_host_ro == Some(mem);
        if cached {
            self.asm.cmp_rr(true, last, HOST_RO_LEN);
        } else {
            self.asm
                .cmp_rm(true, last, Mem::base_disp(Gp::R15, desc_off + 8));
        }
        self.asm.jcc(Cond::Ae, oob);
        self.emit_speculation_barrier();
        let base = if cached {
            HOST_RO_BASE
        } else {
            self.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, desc_off));
            SCRATCH_GP1
        };
        match disp {
            Ok(disp) => Mem::indexed(base, index, 1, disp),
            Err(_) => Mem::indexed(base, last, 1, 1 - access_bytes as i32),
        }
    }

    fn emit_extra_mem_ptr(&mut self, mem: u32, addr: Val, offset: u64, access_bytes: u64) {
        let address = self.emit_extra_mem_addr(mem, addr, offset, access_bytes);
        self.asm.lea(true, SCRATCH_GP1, address);
    }

    fn emit_bounds_check(&mut self, addr: Gp, end_off: u64) {
        self.emit_bounds_check_maybe_barrier(addr, end_off, true);
    }

    fn emit_bounds_check_maybe_barrier(&mut self, addr: Gp, end_off: u64, with_barrier: bool) {
        let oob = self.trap_oob_lbl();
        if let Some(cap) = self.layout.fixed_mem_bytes {
            // Fixed-size memory (`min == max`): works identically for Wasm32 and memory64!
            if end_off > cap {
                self.asm.jmp(oob);
                return;
            }
            let max_addr = cap - end_off;
            if let Ok(imm32) = i32::try_from(max_addr) {
                self.asm.cmp_ri(true, addr, imm32);
            } else {
                self.asm.mov_ri64(SCRATCH_GP1, max_addr);
                self.asm.cmp_rr(true, addr, SCRATCH_GP1);
            }
            self.asm.jcc(Cond::A, oob);
            if with_barrier {
                self.emit_speculation_barrier();
            }
            return;
        }
        if end_off == 0 {
            self.asm.cmp_rr(true, addr, Gp::R13);
            if self.layout.is_store && self.module.memory_shared {
                let lbl_ok = self.asm.new_label();
                self.asm.jcc(Cond::Be, lbl_ok);
                self.asm.mov_rm(
                    true,
                    Gp::R13,
                    Mem::base_disp(Gp::R15, OFF_MEM_RESERVE_BYTES),
                );
                self.asm.mov_rm(true, Gp::R13, Mem::base_disp(Gp::R13, 8));
                self.asm.cmp_rr(true, addr, Gp::R13);
                self.asm.jcc(Cond::A, oob);
                self.asm.bind(lbl_ok);
            } else {
                self.asm.jcc(Cond::A, oob);
            }
            if with_barrier {
                self.emit_speculation_barrier();
            }
            return;
        }
        if self.layout.memory64 {
            // Fast 1-branch wrap-proof check when `mem_min_bytes >= end_off` (so `R13 - end_off`
            // can never underflow, because linear memory never shrinks): `addr <=u (R13 - end_off)`!
            if !self.module.memory_shared
                && end_off <= self.layout.mem_min_bytes
                && let Ok(neg_disp) = i32::try_from(-(end_off as i64))
            {
                self.asm
                    .lea(true, SCRATCH_GP1, Mem::base_disp(Gp::R13, neg_disp));
                self.asm.cmp_rr(true, addr, SCRATCH_GP1);
                self.asm.jcc(Cond::A, oob);
                if with_barrier {
                    self.emit_speculation_barrier();
                }
                return;
            }
            // Wrap-proof 64-bit unsigned addition: CF=1 (Cond::B) => overflow trap!
            if let Ok(disp) = i32::try_from(end_off) {
                self.asm.mov_rr(true, SCRATCH_GP1, addr);
                self.asm.add_ri(true, SCRATCH_GP1, disp);
            } else {
                self.asm.mov_ri64(SCRATCH_GP1, end_off);
                self.asm.add_rr(true, SCRATCH_GP1, addr);
            }
            self.asm.jcc(Cond::B, oob);
            self.asm.cmp_rr(true, SCRATCH_GP1, Gp::R13);
            if self.layout.is_store && self.module.memory_shared {
                let lbl_ok = self.asm.new_label();
                self.asm.jcc(Cond::Be, lbl_ok);
                self.asm.mov_rm(
                    true,
                    Gp::R13,
                    Mem::base_disp(Gp::R15, OFF_MEM_RESERVE_BYTES),
                );
                self.asm.mov_rm(true, Gp::R13, Mem::base_disp(Gp::R13, 8));
                self.asm.cmp_rr(true, SCRATCH_GP1, Gp::R13);
                self.asm.jcc(Cond::A, oob);
                self.asm.bind(lbl_ok);
            } else {
                self.asm.jcc(Cond::A, oob);
            }
            if with_barrier {
                self.emit_speculation_barrier();
            }
            return;
        }
        if let Ok(disp) = i32::try_from(end_off) {
            self.asm.lea(true, SCRATCH_GP1, Mem::base_disp(addr, disp));
        } else {
            self.asm.mov_ri64(SCRATCH_GP1, end_off);
            self.asm.add_rr(true, SCRATCH_GP1, addr);
        }
        self.asm.cmp_rr(true, SCRATCH_GP1, Gp::R13);
        if self.layout.is_store && self.module.memory_shared {
            let lbl_ok = self.asm.new_label();
            self.asm.jcc(Cond::Be, lbl_ok);
            self.asm.mov_rm(
                true,
                Gp::R13,
                Mem::base_disp(Gp::R15, OFF_MEM_RESERVE_BYTES),
            );
            self.asm.mov_rm(true, Gp::R13, Mem::base_disp(Gp::R13, 8));
            self.asm.cmp_rr(true, SCRATCH_GP1, Gp::R13);
            self.asm.jcc(Cond::A, oob);
            self.asm.bind(lbl_ok);
        } else {
            self.asm.jcc(Cond::A, oob);
        }
        if with_barrier {
            self.emit_speculation_barrier();
        }
    }

    pub(super) fn mem_addr(&mut self, addr: Gp, offset: u64) -> Mem {
        if let Ok(disp) = i32::try_from(offset) {
            Mem::indexed(Gp::R14, addr, 1, disp)
        } else {
            // offset > i32::MAX: compute `r11 = addr + offset` (64-bit).
            self.asm.mov_ri64(SCRATCH_GP1, offset);
            self.asm.add_rr(true, SCRATCH_GP1, addr);
            Mem::indexed(Gp::R14, SCRATCH_GP1, 1, 0)
        }
    }

    fn emit_load_from_mem(&mut self, r: Val, kind: LoadKind, mem: Mem) {
        if kind.ty().is_fp() {
            let d = self.fp_write_reg(r);
            match kind {
                LoadKind::V128 if self.isa.has_avx2 => {
                    self.asm.vmovdqu_xm(d, mem);
                }
                LoadKind::F32 | LoadKind::F64 | LoadKind::V128 => {
                    emit_fp_load(&mut self.asm, d, mem, kind.ty());
                }
                LoadKind::V128Load8x8S if self.isa.has_avx2 => self.asm.vpmovsxbw_xm(d, mem),
                LoadKind::V128Load8x8U if self.isa.has_avx2 => self.asm.vpmovzxbw_xm(d, mem),
                LoadKind::V128Load16x4S if self.isa.has_avx2 => self.asm.vpmovsxwd_xm(d, mem),
                LoadKind::V128Load16x4U if self.isa.has_avx2 => self.asm.vpmovzxwd_xm(d, mem),
                LoadKind::V128Load32x2S if self.isa.has_avx2 => self.asm.vpmovsxdq_xm(d, mem),
                LoadKind::V128Load32x2U if self.isa.has_avx2 => self.asm.vpmovzxdq_xm(d, mem),
                LoadKind::V128Load8Splat if self.isa.has_avx2 => self.asm.vpbroadcastb_xm(d, mem),
                LoadKind::V128Load16Splat if self.isa.has_avx2 => self.asm.vpbroadcastw_xm(d, mem),
                LoadKind::V128Load32Splat if self.isa.has_avx2 => self.asm.vbroadcastss_xm(d, mem),
                LoadKind::V128Load64Splat if self.isa.has_avx2 => self.asm.vmovddup_xm(d, mem),
                LoadKind::V128Load8x8S => self.asm.pmovsxbw_xm(d, mem),
                LoadKind::V128Load8x8U => self.asm.pmovzxbw_xm(d, mem),
                LoadKind::V128Load16x4S => self.asm.pmovsxwd_xm(d, mem),
                LoadKind::V128Load16x4U => self.asm.pmovzxwd_xm(d, mem),
                LoadKind::V128Load32x2S => self.asm.pmovsxdq_xm(d, mem),
                LoadKind::V128Load32x2U => self.asm.pmovzxdq_xm(d, mem),
                LoadKind::V128Load8Splat => {
                    self.asm.movzx_rm8(false, SCRATCH_GP1, mem);
                    self.asm.movd_xr(d, SCRATCH_GP1);
                    self.asm.punpcklbw(d, d);
                    self.asm.punpcklwd(d, d);
                    self.asm.punpckldq(d, d);
                    self.asm.punpcklqdq(d, d);
                }
                LoadKind::V128Load16Splat => {
                    self.asm.movzx_rm16(false, SCRATCH_GP1, mem);
                    self.asm.movd_xr(d, SCRATCH_GP1);
                    self.asm.punpcklwd(d, d);
                    self.asm.punpckldq(d, d);
                    self.asm.punpcklqdq(d, d);
                }
                LoadKind::V128Load32Splat => {
                    self.asm.movss_xm(d, mem);
                    self.asm.pshufd(d, d, 0);
                }
                LoadKind::V128Load64Splat => {
                    self.asm.movddup_xm(d, mem);
                }
                LoadKind::V128Load32Zero => {
                    self.asm.movss_xm(d, mem);
                }
                LoadKind::V128Load64Zero => {
                    self.asm.movsd_xm(d, mem);
                }
                _ => unreachable!(),
            }
            self.fp_commit(r, d);
        } else {
            let d = self.gp_write_reg(r);
            match kind {
                LoadKind::I32 | LoadKind::I64Load32U => self.asm.mov_rm(false, d, mem),
                LoadKind::I64 => self.asm.mov_rm(true, d, mem),
                LoadKind::I32Load8S => self.asm.movsx_rm8(false, d, mem),
                LoadKind::I32Load8U | LoadKind::I64Load8U => self.asm.movzx_rm8(false, d, mem),
                LoadKind::I32Load16S => self.asm.movsx_rm16(false, d, mem),
                LoadKind::I32Load16U | LoadKind::I64Load16U => self.asm.movzx_rm16(false, d, mem),
                LoadKind::I64Load8S => self.asm.movsx_rm8(true, d, mem),
                LoadKind::I64Load16S => self.asm.movsx_rm16(true, d, mem),
                LoadKind::I64Load32S => self.asm.movsxd_rm(d, mem),
                _ => unreachable!(),
            }
            self.gp_commit(r, d);
        }
    }

    fn emit_store_to_mem(
        &mut self,
        kind: StoreKind,
        val: Val,
        mem: Mem,
        addr_scratch: StoreAddrScratch,
    ) {
        match kind {
            StoreKind::F32 => {
                if let Loc::Remat(RematConst::F32(bits)) = self.loc(val) {
                    self.asm.mov_mi32(false, mem, bits as i32);
                } else {
                    let vr = self.fp_read(val, SCRATCH_FP1);
                    emit_fp_store(&mut self.asm, mem, vr, Ty::F32);
                }
            }
            StoreKind::F64 => {
                if let Loc::Remat(RematConst::F64(bits)) = self.loc(val)
                    && let Ok(imm32) = i32::try_from(bits as i64)
                {
                    self.asm.mov_mi32(true, mem, imm32);
                } else {
                    let vr = self.fp_read(val, SCRATCH_FP1);
                    emit_fp_store(&mut self.asm, mem, vr, Ty::F64);
                }
            }
            StoreKind::V128 => {
                let vr = self.fp_read(val, SCRATCH_FP1);
                if self.isa.has_avx2 {
                    self.asm.vmovdqu_mx(mem, vr);
                } else {
                    emit_fp_store(&mut self.asm, mem, vr, Ty::V128);
                }
            }
            StoreKind::I8 | StoreKind::I16 | StoreKind::I32 | StoreKind::I64 => {
                match (kind, self.loc(val)) {
                    (StoreKind::I8, Loc::Remat(RematConst::I32(c))) => {
                        self.asm.mov_mi8(mem, c as u8);
                        return;
                    }
                    (StoreKind::I8, Loc::Remat(RematConst::I64(c))) => {
                        self.asm.mov_mi8(mem, c as u8);
                        return;
                    }
                    (StoreKind::I32, Loc::Remat(RematConst::I32(c))) => {
                        self.asm.mov_mi32(false, mem, c);
                        return;
                    }
                    (StoreKind::I32, Loc::Remat(RematConst::I64(c))) => {
                        self.asm.mov_mi32(false, mem, c as i32);
                        return;
                    }
                    (StoreKind::I64, Loc::Remat(RematConst::I64(c)))
                        if i32::try_from(c).is_ok() =>
                    {
                        self.asm.mov_mi32(true, mem, c as i32);
                        return;
                    }
                    _ => {}
                }
                let (mem, vr) = if addr_scratch != StoreAddrScratch::None
                    && !matches!(self.loc(val), Loc::Gp(_))
                {
                    self.asm.mov_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    let vr = self.gp_read(val, SCRATCH_GP1);
                    let relocated = match addr_scratch {
                        StoreAddrScratch::Mem0OffsetInSgp1 => {
                            Mem::indexed(Gp::R14, SCRATCH_GP2, 1, 0)
                        }
                        StoreAddrScratch::AbsPtrInSgp1 => Mem::base(SCRATCH_GP2),
                        StoreAddrScratch::None => unreachable!(),
                    };
                    (relocated, vr)
                } else {
                    let vr = self.gp_read(val, SCRATCH_GP1);
                    (mem, vr)
                };
                match kind {
                    StoreKind::I8 => self.asm.mov_mr8(mem, vr),
                    StoreKind::I16 => self.asm.mov_mr16(mem, vr),
                    StoreKind::I32 => self.asm.mov_mr(false, mem, vr),
                    StoreKind::I64 => self.asm.mov_mr(true, mem, vr),
                    _ => unreachable!(),
                }
            }
        }
    }

    /// Computes a validated, naturally-aligned host pointer into `SCRATCH_GP1 (R11)` for Wasm
    /// Threads atomic memory operations. Checks address overflow -> natural alignment -> bounds
    /// in exact Wasm Threads specification precedence. Clobbers ONLY `SCRATCH_GP1` and `SCRATCH_GP2`.
    fn emit_atomic_ea(&mut self, mem: u32, addr: Val, offset: u64, width: u32) {
        let is64 = self.module.mem_is_64(mem);
        let trap_oob = self.trap_oob_lbl();
        let ar = self.gp_read(addr, SCRATCH_GP1);
        if is64 {
            if ar != SCRATCH_GP1 {
                self.asm.mov_rr(true, SCRATCH_GP1, ar);
            }
        } else {
            self.asm.mov_rr(false, SCRATCH_GP1, ar);
        }
        if offset != 0 {
            if let Ok(imm) = i32::try_from(offset) {
                self.asm.add_ri(true, SCRATCH_GP1, imm);
            } else {
                self.asm.mov_ri64(SCRATCH_GP2, offset);
                self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
            }
            if is64 || offset > u32::MAX as u64 {
                self.asm.jcc(Cond::B, trap_oob);
            }
        }
        if width > 1 {
            let trap_unaligned = self.trap_unaligned_lbl();
            self.asm.test_ri(false, SCRATCH_GP1, (width - 1) as i32);
            self.asm.jcc(Cond::Ne, trap_unaligned);
        }
        self.asm.mov_rr(true, SCRATCH_GP2, SCRATCH_GP1);
        self.asm.add_ri(true, SCRATCH_GP2, width as i32);
        if is64 {
            self.asm.jcc(Cond::B, trap_oob);
        }
        if self.layout.is_store {
            if mem == 0 {
                self.asm.mov_rm(
                    true,
                    SCRATCH_GP1,
                    Mem::base_disp(Gp::R15, OFF_MEM_RESERVE_BYTES),
                );
                if self.module.memory_shared {
                    self.asm
                        .mov_rm(true, Gp::R13, Mem::base_disp(SCRATCH_GP1, 8));
                }
            } else {
                self.asm.mov_rm(
                    true,
                    SCRATCH_GP1,
                    Mem::base_disp(Gp::R15, OFF_STORE_MEM_DESCS),
                );
                self.asm.mov_rm(
                    true,
                    SCRATCH_GP1,
                    Mem::base_disp(SCRATCH_GP1, (mem as i32) * 8),
                );
            }
            self.asm
                .cmp_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 8));
            self.asm.jcc(Cond::A, trap_oob);
            if self.layout.spectre_mitigations {
                self.asm.lfence();
            }
            self.asm.sub_ri(true, SCRATCH_GP2, width as i32);
            self.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP1, 0));
            self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
            return;
        }
        if mem == 0 {
            self.asm
                .cmp_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, OFF_MEM_LEN));
        } else {
            let desc_off = self.layout.mem_desc_off(mem);
            self.asm
                .cmp_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, desc_off + 8));
        }
        self.asm.jcc(Cond::A, trap_oob);
        if self.layout.spectre_mitigations {
            self.asm.lfence();
        }
        if mem == 0 {
            self.asm.add_rr(true, SCRATCH_GP1, Gp::R14);
        } else {
            let desc_off = self.layout.mem_desc_off(mem);
            self.asm
                .add_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, desc_off));
        }
    }

    pub(super) fn emit_memory_inst(
        &mut self,
        res: Option<Val>,
        op: Op,
        bounds_check_guard_covered: bool,
    ) -> Result<(), String> {
        match op {
            Op::GlobalGet(g) => {
                let r = res.unwrap();
                let ty = self.ty(r);
                if self.layout.pinned_global == Some(g) {
                    let d = self.gp_write_reg(r);
                    self.asm.mov_rr(ty == Ty::I64, d, Gp::R12);
                    self.gp_commit(r, d);
                } else if self.layout.pinned_global_2 == Some(g) {
                    let d = self.gp_write_reg(r);
                    self.asm.mov_rr(ty == Ty::I64, d, Gp::R13);
                    self.gp_commit(r, d);
                } else {
                    let off = self.layout.global_offs[g as usize];
                    let mem = if self.layout.is_store && g < self.layout.imported_global_count {
                        self.asm
                            .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, off));
                        Mem::base(SCRATCH_GP2)
                    } else {
                        Mem::base_disp(Gp::R15, off)
                    };
                    if ty.is_fp() {
                        let d = self.fp_write_reg(r);
                        emit_fp_load(&mut self.asm, d, mem, ty);
                        self.fp_commit(r, d);
                    } else {
                        let d = self.gp_write_reg(r);
                        self.asm.mov_rm(ty == Ty::I64, d, mem);
                        self.gp_commit(r, d);
                    }
                }
            }
            Op::GlobalSet(g, v) => {
                let ty = self.ty(v);
                if self.layout.pinned_global == Some(g) {
                    let vr = self.gp_read(v, Gp::R12);
                    if vr != Gp::R12 {
                        self.asm.mov_rr(ty == Ty::I64, Gp::R12, vr);
                    }
                } else if self.layout.pinned_global_2 == Some(g) {
                    let vr = self.gp_read(v, Gp::R13);
                    if vr != Gp::R13 {
                        self.asm.mov_rr(ty == Ty::I64, Gp::R13, vr);
                    }
                } else {
                    let off = self.layout.global_offs[g as usize];
                    let mem = if self.layout.is_store && g < self.layout.imported_global_count {
                        self.asm
                            .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, off));
                        Mem::base(SCRATCH_GP2)
                    } else {
                        Mem::base_disp(Gp::R15, off)
                    };
                    match self.loc(v) {
                        Loc::Remat(RematConst::I32(c)) => {
                            self.asm.mov_mi32(false, mem, c);
                        }
                        Loc::Remat(RematConst::I64(c)) if i32::try_from(c).is_ok() => {
                            self.asm.mov_mi32(true, mem, c as i32);
                        }
                        Loc::Remat(RematConst::F32(bits)) => {
                            self.asm.mov_mi32(false, mem, bits as i32);
                        }
                        Loc::Remat(RematConst::F64(bits)) if i32::try_from(bits as i64).is_ok() => {
                            self.asm.mov_mi32(true, mem, bits as i64 as i32);
                        }
                        _ if ty.is_fp() => {
                            let vr = self.fp_read(v, SCRATCH_FP1);
                            emit_fp_store(&mut self.asm, mem, vr, ty);
                        }
                        _ => {
                            let vr = self.gp_read(v, SCRATCH_GP1);
                            self.asm.mov_mr(ty == Ty::I64, mem, vr);
                        }
                    }
                }
            }
            Op::TableGet { table, idx } => {
                let r = res.unwrap();
                let t64 = self.layout.table_is_64(table);
                let ir = self.gp_read(idx, SCRATCH_GP2);
                let toob = self.trap_table_oob_lbl();
                if self.layout.is_store {
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(Gp::R15, OFF_STORE_TABLE_DESCS),
                    );
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(SCRATCH_GP1, (table as i32) * 8),
                    );
                    if t64 {
                        self.asm
                            .mov_rm(false, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP1, 8));
                        self.asm.cmp_rr(true, ir, SCRATCH_GP1);
                        self.asm.jcc(Cond::Ae, toob);
                        self.emit_speculation_barrier();
                        self.asm.mov_rr(false, SCRATCH_GP2, ir);
                        self.asm.mov_rm(
                            true,
                            SCRATCH_GP1,
                            Mem::base_disp(Gp::R15, OFF_STORE_TABLE_DESCS),
                        );
                        self.asm.mov_rm(
                            true,
                            SCRATCH_GP1,
                            Mem::base_disp(SCRATCH_GP1, (table as i32) * 8),
                        );
                        self.asm
                            .mov_rm(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP1, 0));
                    } else {
                        self.asm.cmp_rm(false, ir, Mem::base_disp(SCRATCH_GP1, 8));
                        self.asm.jcc(Cond::Ae, toob);
                        self.emit_speculation_barrier();
                        self.asm.mov_rr(false, SCRATCH_GP2, ir);
                        self.asm
                            .mov_rm(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP1, 0));
                    }
                    let d = self.gp_write_reg(r);
                    self.asm
                        .mov_rm(true, d, Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 8, 0));
                    self.gp_commit(r, d);
                } else if let Some(&(toff, tlen)) = self.layout.extern_tables.get(&table) {
                    if tlen == 0 {
                        self.asm.jmp(toob);
                        return Ok(());
                    }
                    if t64 {
                        self.asm.mov_ri32(SCRATCH_GP1, tlen);
                        self.asm.cmp_rr(true, ir, SCRATCH_GP1);
                    } else {
                        self.asm.cmp_ri(false, ir, tlen as i32);
                    }
                    self.asm.jcc(Cond::Ae, toob);
                    let eff_ir = if self.layout.spectre_mitigations {
                        self.asm.sbb_rr(true, SCRATCH_GP1, SCRATCH_GP1);
                        if ir != SCRATCH_GP2 {
                            self.asm.mov_rr(t64, SCRATCH_GP2, ir);
                        } else if !t64 {
                            self.asm.mov_rr(false, SCRATCH_GP2, SCRATCH_GP2);
                        }
                        self.asm.and_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                        SCRATCH_GP2
                    } else {
                        ir
                    };
                    let d = self.gp_write_reg(r);
                    self.asm
                        .mov_rm(true, d, Mem::indexed(Gp::R15, eff_ir, 8, toff));
                    self.gp_commit(r, d);
                } else {
                    let (desc_off, min_len, _) = self.layout.dyn_tables[&table];
                    if t64 {
                        self.asm
                            .mov_rm(false, SCRATCH_GP1, Mem::base_disp(Gp::R15, desc_off + 8));
                        self.asm.cmp_rr(true, ir, SCRATCH_GP1);
                    } else {
                        self.asm
                            .cmp_rm(false, ir, Mem::base_disp(Gp::R15, desc_off + 8));
                    }
                    self.asm.jcc(Cond::Ae, toob);
                    if self.layout.spectre_mitigations && min_len >= 1 {
                        self.asm.sbb_rr(true, SCRATCH_GP1, SCRATCH_GP1);
                        self.asm.mov_rr(false, SCRATCH_GP2, ir);
                        self.asm.and_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    } else {
                        self.emit_speculation_barrier();
                        self.asm.mov_rr(false, SCRATCH_GP2, ir);
                    }
                    self.asm
                        .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, desc_off));
                    let d = self.gp_write_reg(r);
                    self.asm
                        .mov_rm(true, d, Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 8, 0));
                    self.gp_commit(r, d);
                }
            }
            Op::TableSet { table, idx, val } => {
                let t64 = self.layout.table_is_64(table);
                let ir = self.gp_read(idx, SCRATCH_GP2);
                let toob = self.trap_table_oob_lbl();
                if self.layout.is_store {
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(Gp::R15, OFF_STORE_TABLE_DESCS),
                    );
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(SCRATCH_GP1, (table as i32) * 8),
                    );
                    if t64 {
                        self.asm
                            .mov_rm(false, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP1, 8));
                        self.asm.cmp_rr(true, ir, SCRATCH_GP1);
                        self.asm.jcc(Cond::Ae, toob);
                        self.emit_speculation_barrier();
                        self.asm.mov_rr(false, SCRATCH_GP2, ir);
                        self.asm.shl_imm(true, SCRATCH_GP2, 3);
                        self.asm.mov_rm(
                            true,
                            SCRATCH_GP1,
                            Mem::base_disp(Gp::R15, OFF_STORE_TABLE_DESCS),
                        );
                        self.asm.mov_rm(
                            true,
                            SCRATCH_GP1,
                            Mem::base_disp(SCRATCH_GP1, (table as i32) * 8),
                        );
                        self.asm
                            .add_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 0));
                    } else {
                        self.asm.cmp_rm(false, ir, Mem::base_disp(SCRATCH_GP1, 8));
                        self.asm.jcc(Cond::Ae, toob);
                        self.emit_speculation_barrier();
                        self.asm.mov_rr(false, SCRATCH_GP2, ir);
                        self.asm.shl_imm(true, SCRATCH_GP2, 3);
                        self.asm
                            .add_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 0));
                    }
                    let vr = self.gp_read(val, SCRATCH_GP1);
                    self.asm.mov_mr(true, Mem::base(SCRATCH_GP2), vr);
                } else if let Some(&(toff, tlen)) = self.layout.extern_tables.get(&table) {
                    if tlen == 0 {
                        self.asm.jmp(toob);
                        return Ok(());
                    }
                    if t64 {
                        self.asm.mov_ri32(SCRATCH_GP1, tlen);
                        self.asm.cmp_rr(true, ir, SCRATCH_GP1);
                    } else {
                        self.asm.cmp_ri(false, ir, tlen as i32);
                    }
                    self.asm.jcc(Cond::Ae, toob);
                    let eff_ir = if self.layout.spectre_mitigations {
                        self.asm.sbb_rr(true, SCRATCH_GP1, SCRATCH_GP1);
                        if ir != SCRATCH_GP2 {
                            self.asm.mov_rr(t64, SCRATCH_GP2, ir);
                        } else if !t64 {
                            self.asm.mov_rr(false, SCRATCH_GP2, SCRATCH_GP2);
                        }
                        self.asm.and_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                        SCRATCH_GP2
                    } else {
                        ir
                    };
                    let vr = self.gp_read(val, SCRATCH_GP1);
                    self.asm
                        .mov_mr(true, Mem::indexed(Gp::R15, eff_ir, 8, toff), vr);
                } else {
                    let (desc_off, min_len, _) = self.layout.dyn_tables[&table];
                    if t64 {
                        self.asm
                            .mov_rm(false, SCRATCH_GP1, Mem::base_disp(Gp::R15, desc_off + 8));
                        self.asm.cmp_rr(true, ir, SCRATCH_GP1);
                    } else {
                        self.asm
                            .cmp_rm(false, ir, Mem::base_disp(Gp::R15, desc_off + 8));
                    }
                    self.asm.jcc(Cond::Ae, toob);
                    if self.layout.spectre_mitigations && min_len >= 1 {
                        self.asm.sbb_rr(true, SCRATCH_GP1, SCRATCH_GP1);
                        self.asm.mov_rr(false, SCRATCH_GP2, ir);
                        self.asm.and_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    } else {
                        self.emit_speculation_barrier();
                        self.asm.mov_rr(false, SCRATCH_GP2, ir);
                    }
                    self.asm.shl_imm(true, SCRATCH_GP2, 3);
                    self.asm
                        .add_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, desc_off));
                    let vr = self.gp_read(val, SCRATCH_GP1);
                    self.asm.mov_mr(true, Mem::base(SCRATCH_GP2), vr);
                }
            }
            Op::BoundsCheck {
                addr,
                end_off,
                for_bulk,
            } => {
                // Under `--spectre-mitigations`, every surviving `Load`/`Store` still emits its
                // own branchless SLH clamp, while `Op::BoundsCheck { for_bulk: false }` may be
                // the sole surviving trap for a DCE'd load. Emit the exact OOB branch without a
                // speculation barrier (since `BoundsCheck` performs no memory access itself).
                let guard_covers = !for_bulk
                    && self.layout.use_guard_pages
                    && !self.layout.memory64
                    && bounds_check_guard_covered;
                if !guard_covers {
                    let ar = self.gp_read(addr, SCRATCH_GP2);
                    self.emit_bounds_check_maybe_barrier(ar, end_off, for_bulk);
                }
            }
            Op::Load {
                kind,
                addr,
                offset,
                checked,
            } => {
                let r = res.unwrap();
                let ar = self.gp_read(addr, SCRATCH_GP2);
                let guard_ok = self.layout.use_guard_pages
                    && !self.layout.memory64
                    && offset <= u32::MAX as u64;
                let (eff_ar, eff_off) =
                    if self.layout.spectre_mitigations || (!checked && !guard_ok) {
                        self.emit_bounds_check_for_access(ar, offset, kind.bytes())
                    } else {
                        (ar, offset)
                    };
                let mem = self.mem_addr(eff_ar, eff_off);
                self.emit_load_from_mem(r, kind, mem);
            }
            Op::LoadScaled {
                kind,
                addr,
                scale,
                offset,
            } => {
                let r = res.unwrap();
                let ar = self.gp_read(addr, SCRATCH_GP2);
                let mem = Mem::indexed(Gp::R14, ar, scale, offset as i32);
                self.emit_load_from_mem(r, kind, mem);
            }
            Op::Store {
                kind,
                addr,
                val,
                offset,
                checked,
            } => {
                let ar = self.gp_read(addr, SCRATCH_GP2);
                let guard_ok = self.layout.use_guard_pages
                    && !self.layout.memory64
                    && offset <= u32::MAX as u64;
                let (eff_ar, eff_off) =
                    if self.layout.spectre_mitigations || (!checked && !guard_ok) {
                        self.emit_bounds_check_for_access(ar, offset, kind.bytes())
                    } else {
                        (ar, offset)
                    };
                // Careful: if `eff_off > i32::MAX`, `mem_addr` uses `SCRATCH_GP1`, so read `val` cleanly!
                let mem = self.mem_addr(eff_ar, eff_off);
                self.emit_store_to_mem(
                    kind,
                    val,
                    mem,
                    if eff_off > i32::MAX as u64 {
                        StoreAddrScratch::Mem0OffsetInSgp1
                    } else {
                        StoreAddrScratch::None
                    },
                );
            }
            Op::StoreScaled {
                kind,
                addr,
                val,
                scale,
                offset,
            } => {
                let ar = self.gp_read(addr, SCRATCH_GP2);
                let mem = Mem::indexed(Gp::R14, ar, scale, offset as i32);
                self.emit_store_to_mem(kind, val, mem, StoreAddrScratch::None);
            }
            Op::V128LoadLane {
                width,
                addr,
                vec,
                offset,
                lane,
                checked,
            } => {
                let r = res.unwrap();
                let ar = self.gp_read(addr, SCRATCH_GP2);
                let guard_ok = self.layout.use_guard_pages
                    && !self.layout.memory64
                    && offset <= u32::MAX as u64;
                let (eff_ar, eff_off) =
                    if self.layout.spectre_mitigations || (!checked && !guard_ok) {
                        self.emit_bounds_check_for_access(ar, offset, u64::from(width))
                    } else {
                        (ar, offset)
                    };
                let mem = self.mem_addr(eff_ar, eff_off);
                let vr = self.fp_read_low16(vec, SCRATCH_FP1);
                let d = self.fp_write_low16(r);
                self.asm.movaps_rr(d, vr);
                match width {
                    1 => self.asm.pinsrb_xm(d, mem, lane),
                    2 => self.asm.pinsrw_xm(d, mem, lane),
                    4 => self.asm.pinsrd_xm(d, mem, lane),
                    8 => self.asm.pinsrq_xm(d, mem, lane),
                    _ => unreachable!(),
                }
                self.fp_commit(r, d);
            }
            Op::V128StoreLane {
                width,
                addr,
                vec,
                offset,
                lane,
                checked,
            } => {
                let ar = self.gp_read(addr, SCRATCH_GP2);
                let guard_ok = self.layout.use_guard_pages
                    && !self.layout.memory64
                    && offset <= u32::MAX as u64;
                let (eff_ar, eff_off) =
                    if self.layout.spectre_mitigations || (!checked && !guard_ok) {
                        self.emit_bounds_check_for_access(ar, offset, u64::from(width))
                    } else {
                        (ar, offset)
                    };
                let mem = self.mem_addr(eff_ar, eff_off);
                let vr = self.fp_read_low16(vec, SCRATCH_FP1);
                match width {
                    1 => self.asm.pextrb_mx(mem, vr, lane),
                    2 => self.asm.pextrw_mx(mem, vr, lane),
                    4 => self.asm.pextrd_mx(mem, vr, lane),
                    8 => self.asm.pextrq_mx(mem, vr, lane),
                    _ => unreachable!(),
                }
            }
            Op::MemSize => {
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                let ps_log2 = self.layout.mem_page_size_log2;
                if self.layout.is_store {
                    self.asm.mov_rm(
                        true,
                        Gp::R13,
                        Mem::base_disp(Gp::R15, OFF_MEM_RESERVE_BYTES),
                    );
                    self.asm.mov_rm(true, Gp::R13, Mem::base_disp(Gp::R13, 8));
                    self.asm
                        .mov_rr(self.layout.memory64 || ps_log2 != 0, d, Gp::R13);
                    if ps_log2 != 0 {
                        self.asm.shr_imm(true, d, ps_log2);
                    }
                } else if let Some(cap) = self.layout.fixed_mem_bytes {
                    let pages = cap >> ps_log2;
                    if self.layout.memory64 {
                        self.asm.mov_ri64(d, pages);
                    } else {
                        self.asm.mov_ri32(d, pages as u32);
                    }
                } else {
                    self.asm
                        .mov_rr(self.layout.memory64 || ps_log2 != 0, d, Gp::R13);
                    if ps_log2 != 0 {
                        self.asm.shr_imm(true, d, ps_log2);
                    }
                }
                self.gp_commit(r, d);
            }
            Op::MemGrow(delta) => {
                let r = res.unwrap();
                let dr = self.gp_read(delta, Gp::Rdi);
                if dr != Gp::Rdi {
                    self.asm.mov_rr(self.layout.memory64, Gp::Rdi, dr);
                }
                self.asm.call_reloc(RelocTarget::Helper(HELPER_MEM_GROW));
                self.gp_commit(r, Gp::Rax);
            }
            Op::MemCopy { dst, src, len } => {
                let aty = if self.layout.memory64 {
                    Ty::I64
                } else {
                    Ty::I32
                };
                let moves = [
                    (MoveLoc::Gp(Gp::Rdi), MoveLoc::from(self.loc(dst)), aty),
                    (MoveLoc::Gp(Gp::Rsi), MoveLoc::from(self.loc(src)), aty),
                    (MoveLoc::Gp(Gp::Rdx), MoveLoc::from(self.loc(len)), aty),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                self.asm.call_reloc(RelocTarget::Helper(HELPER_MEM_COPY));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
            }
            Op::MemFill { dst, val, len } => {
                let aty = if self.layout.memory64 {
                    Ty::I64
                } else {
                    Ty::I32
                };
                let moves = [
                    (MoveLoc::Gp(Gp::Rdi), MoveLoc::from(self.loc(dst)), aty),
                    (MoveLoc::Gp(Gp::Rsi), MoveLoc::from(self.loc(val)), Ty::I32),
                    (MoveLoc::Gp(Gp::Rdx), MoveLoc::from(self.loc(len)), aty),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                self.asm.call_reloc(RelocTarget::Helper(HELPER_MEM_FILL));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
            }
            Op::LoadMem {
                mem,
                kind,
                addr,
                offset,
                checked,
            } => {
                let r = res.unwrap();
                let address = if checked
                    && !self.layout.spectre_mitigations
                    && !self.layout.is_store
                    && !self.layout.mem_is64(mem)
                {
                    self.emit_extra_mem_addr_checked(mem, addr, offset)
                } else {
                    self.emit_extra_mem_addr(mem, addr, offset, kind.bytes())
                };
                self.emit_load_from_mem(r, kind, address);
            }
            Op::StoreMem {
                mem,
                kind,
                addr,
                val,
                offset,
            } => {
                self.emit_extra_mem_ptr(mem, addr, offset, kind.bytes());
                self.emit_store_to_mem(
                    kind,
                    val,
                    Mem::base(SCRATCH_GP1),
                    StoreAddrScratch::AbsPtrInSgp1,
                );
            }
            Op::V128LoadLaneMem {
                mem,
                width,
                addr,
                vec,
                offset,
                lane,
            } => {
                let r = res.unwrap();
                let m = self.emit_extra_mem_addr(mem, addr, offset, u64::from(width));
                let vr = self.fp_read_low16(vec, SCRATCH_FP1);
                let d = self.fp_write_low16(r);
                self.asm.movaps_rr(d, vr);
                match width {
                    1 => self.asm.pinsrb_xm(d, m, lane),
                    2 => self.asm.pinsrw_xm(d, m, lane),
                    4 => self.asm.pinsrd_xm(d, m, lane),
                    8 => self.asm.pinsrq_xm(d, m, lane),
                    _ => unreachable!(),
                }
                self.fp_commit(r, d);
            }
            Op::V128StoreLaneMem {
                mem,
                width,
                addr,
                vec,
                offset,
                lane,
            } => {
                self.emit_extra_mem_ptr(mem, addr, offset, u64::from(width));
                let m = Mem::base(SCRATCH_GP1);
                let vr = self.fp_read_low16(vec, SCRATCH_FP1);
                match width {
                    1 => self.asm.pextrb_mx(m, vr, lane),
                    2 => self.asm.pextrw_mx(m, vr, lane),
                    4 => self.asm.pextrd_mx(m, vr, lane),
                    8 => self.asm.pextrq_mx(m, vr, lane),
                    _ => unreachable!(),
                }
            }
            Op::MemByteLen(mem) => {
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                if self.alloc.cached_host_ro == Some(mem) {
                    self.asm.mov_rr(true, d, HOST_RO_LEN);
                } else if self.layout.is_store {
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(Gp::R15, OFF_STORE_MEM_DESCS),
                    );
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(SCRATCH_GP1, (mem as i32) * 8),
                    );
                    self.asm.mov_rm(true, d, Mem::base_disp(SCRATCH_GP1, 8));
                } else {
                    let desc_off = self.layout.mem_desc_off(mem);
                    self.asm
                        .mov_rm(true, d, Mem::base_disp(Gp::R15, desc_off + 8));
                }
                self.gp_commit(r, d);
            }
            Op::MemSizeIdx(mem) => {
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                if self.layout.is_store {
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(Gp::R15, OFF_STORE_MEM_DESCS),
                    );
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(SCRATCH_GP1, (mem as i32) * 8),
                    );
                    self.asm.mov_rm(true, d, Mem::base_disp(SCRATCH_GP1, 8));
                } else if self.alloc.cached_host_ro == Some(mem) {
                    self.asm.mov_rr(true, d, HOST_RO_LEN);
                } else {
                    let desc_off = self.layout.mem_desc_off(mem);
                    self.asm
                        .mov_rm(true, d, Mem::base_disp(Gp::R15, desc_off + 8));
                }
                let ps_log2 = self.layout.mem_page_size_log2(mem);
                if ps_log2 != 0 {
                    self.asm.shr_imm(true, d, ps_log2);
                } else if !self.layout.mem_is64(mem) {
                    self.asm.mov_rr(false, d, d);
                }
                self.gp_commit(r, d);
            }
            Op::MemGrowIdx { mem, delta } => {
                let r = res.unwrap();
                let desc_off = self.layout.mem_desc_off(mem);
                let is64 = self.layout.mem_is64(mem);
                let ps_log2 = self.layout.mem_page_size_log2(mem);
                let dr = self.gp_read(delta, Gp::Rdi);
                if is64 {
                    if dr != Gp::Rdi {
                        self.asm.mov_rr(true, Gp::Rdi, dr);
                    }
                } else {
                    self.asm.mov_rr(false, Gp::Rdi, dr);
                }
                self.asm.mov_ri32(Gp::Rsi, desc_off as u32);
                if !self.layout.is_store {
                    self.asm.mov_ri32(Gp::Rdx, u32::from(ps_log2));
                }
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_EXTRA_MEM_GROW));
                if !is64 {
                    self.asm.mov_rr(false, Gp::Rax, Gp::Rax);
                }
                self.gp_commit(r, Gp::Rax);
            }
            Op::MemCopyIdx {
                dst_mem,
                src_mem,
                dst,
                src,
                len,
            } => {
                let d64 = self.layout.mem_is64(dst_mem);
                let s64 = self.layout.mem_is64(src_mem);
                let dty = if d64 { Ty::I64 } else { Ty::I32 };
                let sty = if s64 { Ty::I64 } else { Ty::I32 };
                let lty = if d64 && s64 { Ty::I64 } else { Ty::I32 };
                let moves = [
                    (MoveLoc::Gp(Gp::Rdi), MoveLoc::from(self.loc(dst)), dty),
                    (MoveLoc::Gp(Gp::Rsi), MoveLoc::from(self.loc(src)), sty),
                    (MoveLoc::Gp(Gp::Rdx), MoveLoc::from(self.loc(len)), lty),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if !d64 {
                    self.asm.mov_rr(false, Gp::Rdi, Gp::Rdi);
                }
                if !s64 {
                    self.asm.mov_rr(false, Gp::Rsi, Gp::Rsi);
                }
                if !(d64 && s64) {
                    self.asm.mov_rr(false, Gp::Rdx, Gp::Rdx);
                }
                self.asm
                    .mov_ri32(Gp::Rcx, self.layout.mem_desc_off(dst_mem) as u32);
                self.asm
                    .mov_ri32(Gp::R8, self.layout.mem_desc_off(src_mem) as u32);
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_EXTRA_MEM_COPY));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
            }
            Op::MemFillIdx { mem, dst, val, len } => {
                let is64 = self.layout.mem_is64(mem);
                let aty = if is64 { Ty::I64 } else { Ty::I32 };
                let moves = [
                    (MoveLoc::Gp(Gp::Rdi), MoveLoc::from(self.loc(dst)), aty),
                    (MoveLoc::Gp(Gp::Rsi), MoveLoc::from(self.loc(val)), Ty::I32),
                    (MoveLoc::Gp(Gp::Rdx), MoveLoc::from(self.loc(len)), aty),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if !is64 {
                    self.asm.mov_rr(false, Gp::Rdi, Gp::Rdi);
                    self.asm.mov_rr(false, Gp::Rdx, Gp::Rdx);
                }
                self.asm
                    .mov_ri32(Gp::Rcx, self.layout.mem_desc_off(mem) as u32);
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_EXTRA_MEM_FILL));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
            }
            Op::MemInit {
                data,
                mem,
                dst,
                src,
                len,
            } => {
                let d64 = self.layout.mem_is64(mem);
                let dty = if d64 { Ty::I64 } else { Ty::I32 };
                let moves = [
                    (MoveLoc::Gp(Gp::Rdi), MoveLoc::from(self.loc(dst)), dty),
                    (MoveLoc::Gp(Gp::Rsi), MoveLoc::from(self.loc(src)), Ty::I32),
                    (MoveLoc::Gp(Gp::Rdx), MoveLoc::from(self.loc(len)), Ty::I32),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if !d64 {
                    self.asm.mov_rr(false, Gp::Rdi, Gp::Rdi);
                }
                self.asm.mov_rr(false, Gp::Rsi, Gp::Rsi);
                self.asm.mov_rr(false, Gp::Rdx, Gp::Rdx);
                self.asm.mov_ri32(Gp::Rcx, data);
                self.asm
                    .mov_ri32(Gp::R8, self.layout.mem_desc_off(mem) as u32);
                self.asm.call_reloc(RelocTarget::Helper(HELPER_MEM_INIT));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
            }
            Op::DataDrop(data) => {
                let off = self.layout.data_dropped_off.unwrap() + (data as i32);
                self.asm.mov_mi8(Mem::base_disp(Gp::R15, off), 1);
            }
            Op::TableInit {
                elem,
                table,
                dst,
                src,
                len,
            } => {
                let d64 = self.layout.table_is_64(table);
                let dty = if d64 { Ty::I64 } else { Ty::I32 };
                let moves = [
                    (MoveLoc::Gp(Gp::Rdi), MoveLoc::from(self.loc(dst)), dty),
                    (MoveLoc::Gp(Gp::Rsi), MoveLoc::from(self.loc(src)), Ty::I32),
                    (MoveLoc::Gp(Gp::Rdx), MoveLoc::from(self.loc(len)), Ty::I32),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if !d64 {
                    self.asm.mov_rr(false, Gp::Rdi, Gp::Rdi);
                }
                self.asm.mov_rr(false, Gp::Rsi, Gp::Rsi);
                self.asm.mov_rr(false, Gp::Rdx, Gp::Rdx);
                self.asm.mov_ri32(Gp::Rcx, elem);
                self.asm
                    .mov_ri32(Gp::R8, self.layout.dyn_tables[&table].0 as u32);
                self.asm.call_reloc(RelocTarget::Helper(HELPER_TABLE_INIT));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
            }
            Op::ElemDrop(elem) => {
                let off = self.layout.elem_dropped_off.unwrap() + (elem as i32);
                self.asm.mov_mi8(Mem::base_disp(Gp::R15, off), 1);
            }
            Op::TableCopy {
                dst_table,
                src_table,
                dst,
                src,
                len,
            } => {
                let d64 = self.layout.table_is_64(dst_table);
                let s64 = self.layout.table_is_64(src_table);
                let l64 = d64 && s64;
                let moves = [
                    (
                        MoveLoc::Gp(Gp::Rdi),
                        MoveLoc::from(self.loc(dst)),
                        if d64 { Ty::I64 } else { Ty::I32 },
                    ),
                    (
                        MoveLoc::Gp(Gp::Rsi),
                        MoveLoc::from(self.loc(src)),
                        if s64 { Ty::I64 } else { Ty::I32 },
                    ),
                    (
                        MoveLoc::Gp(Gp::Rdx),
                        MoveLoc::from(self.loc(len)),
                        if l64 { Ty::I64 } else { Ty::I32 },
                    ),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if !d64 {
                    self.asm.mov_rr(false, Gp::Rdi, Gp::Rdi);
                }
                if !s64 {
                    self.asm.mov_rr(false, Gp::Rsi, Gp::Rsi);
                }
                if !l64 {
                    self.asm.mov_rr(false, Gp::Rdx, Gp::Rdx);
                }
                self.asm
                    .mov_ri32(Gp::Rcx, self.layout.dyn_tables[&dst_table].0 as u32);
                self.asm
                    .mov_ri32(Gp::R8, self.layout.dyn_tables[&src_table].0 as u32);
                self.asm.call_reloc(RelocTarget::Helper(HELPER_TABLE_COPY));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
            }
            Op::TableGrow { table, init, delta } => {
                let r = res.unwrap();
                let t64 = self.layout.table_is_64(table);
                let moves = [
                    (MoveLoc::Gp(Gp::Rdi), MoveLoc::from(self.loc(init)), Ty::I64),
                    (
                        MoveLoc::Gp(Gp::Rsi),
                        MoveLoc::from(self.loc(delta)),
                        if t64 { Ty::I64 } else { Ty::I32 },
                    ),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if !t64 {
                    self.asm.mov_rr(false, Gp::Rsi, Gp::Rsi);
                }
                self.asm
                    .mov_ri32(Gp::Rdx, self.layout.dyn_tables[&table].0 as u32);
                self.asm.call_reloc(RelocTarget::Helper(HELPER_TABLE_GROW));
                if !t64 {
                    self.asm.mov_rr(false, Gp::Rax, Gp::Rax);
                }
                self.gp_commit(r, Gp::Rax);
            }
            Op::TableSize(table) => {
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                if self.layout.is_store {
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(Gp::R15, OFF_STORE_TABLE_DESCS),
                    );
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(SCRATCH_GP1, (table as i32) * 8),
                    );
                    self.asm.mov_rm(false, d, Mem::base_disp(SCRATCH_GP1, 8));
                } else if let Some(&(desc_off, _, _)) = self.layout.dyn_tables.get(&table) {
                    self.asm
                        .mov_rm(false, d, Mem::base_disp(Gp::R15, desc_off + 8));
                } else {
                    self.asm.mov_ri32(d, self.layout.table_lens[table as usize]);
                }
                self.gp_commit(r, d);
            }
            Op::TableFill {
                table,
                dst,
                val,
                len,
            } => {
                let t64 = self.layout.table_is_64(table);
                let ity = if t64 { Ty::I64 } else { Ty::I32 };
                let moves = [
                    (MoveLoc::Gp(Gp::Rdi), MoveLoc::from(self.loc(dst)), ity),
                    (MoveLoc::Gp(Gp::Rsi), MoveLoc::from(self.loc(val)), Ty::I64),
                    (MoveLoc::Gp(Gp::Rdx), MoveLoc::from(self.loc(len)), ity),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if !t64 {
                    self.asm.mov_rr(false, Gp::Rdi, Gp::Rdi);
                    self.asm.mov_rr(false, Gp::Rdx, Gp::Rdx);
                }
                self.asm
                    .mov_ri32(Gp::Rcx, self.layout.dyn_tables[&table].0 as u32);
                self.asm.call_reloc(RelocTarget::Helper(HELPER_TABLE_FILL));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
            }
            Op::MemCopyConst {
                dst,
                src,
                len,
                dst_checked,
                src_checked,
            } => {
                // Fast branchless SLH path for inline 4..=64-byte copies under `--spectre-mitigations`
                // (avoids 2 `lfence` stalls per copy when `mem_min_bytes >= len`).
                let spectre_clamped = self.layout.spectre_mitigations
                    && !(self.layout.is_store && self.module.memory_shared)
                    && len >= 4
                    && (len <= 32 || (self.isa.has_avx2 && len <= 64))
                    && self.layout.mem_min_bytes >= u64::from(len);
                if spectre_clamped {
                    let dr0 = self.gp_read(dst, SCRATCH_GP2);
                    let (dr_c, _) = self.emit_bounds_check_for_access(dr0, 0, u64::from(len));
                    self.asm
                        .mov_mr(true, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP), dr_c);
                    let sr0 = self.gp_read(src, SCRATCH_GP2);
                    let (sr_c, _) = self.emit_bounds_check_for_access(sr0, 0, u64::from(len));
                    if sr_c != SCRATCH_GP1 {
                        self.asm.mov_rr(true, SCRATCH_GP1, sr_c);
                    }
                    self.asm
                        .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP));
                    let sr = SCRATCH_GP1;
                    let dr = SCRATCH_GP2;
                    let l = len as i32;
                    if len <= 32 {
                        if len == 4 {
                            self.asm
                                .movss_xm(SCRATCH_FP1, Mem::indexed(Gp::R14, sr, 1, 0));
                            self.asm
                                .movss_mx(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_FP1);
                        } else if len <= 7 {
                            self.asm
                                .movss_xm(SCRATCH_FP1, Mem::indexed(Gp::R14, sr, 1, 0));
                            self.asm
                                .movss_xm(SCRATCH_FP2, Mem::indexed(Gp::R14, sr, 1, l - 4));
                            self.asm
                                .movss_mx(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_FP1);
                            self.asm
                                .movss_mx(Mem::indexed(Gp::R14, dr, 1, l - 4), SCRATCH_FP2);
                        } else if len == 8 {
                            self.asm
                                .movsd_xm(SCRATCH_FP1, Mem::indexed(Gp::R14, sr, 1, 0));
                            self.asm
                                .movsd_mx(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_FP1);
                        } else if len <= 15 {
                            self.asm
                                .movsd_xm(SCRATCH_FP1, Mem::indexed(Gp::R14, sr, 1, 0));
                            self.asm
                                .movsd_xm(SCRATCH_FP2, Mem::indexed(Gp::R14, sr, 1, l - 8));
                            self.asm
                                .movsd_mx(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_FP1);
                            self.asm
                                .movsd_mx(Mem::indexed(Gp::R14, dr, 1, l - 8), SCRATCH_FP2);
                        } else if len == 16 {
                            self.asm
                                .movdqu_xm(SCRATCH_FP1, Mem::indexed(Gp::R14, sr, 1, 0));
                            self.asm
                                .movdqu_mx(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_FP1);
                        } else if len == 32 && self.isa.has_avx2 {
                            self.asm
                                .vmovdqu_ym(SCRATCH_FP1, Mem::indexed(Gp::R14, sr, 1, 0));
                            self.asm
                                .vmovdqu_my(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_FP1);
                            self.asm.vzeroupper();
                        } else {
                            self.asm
                                .movdqu_xm(SCRATCH_FP1, Mem::indexed(Gp::R14, sr, 1, 0));
                            self.asm
                                .movdqu_xm(SCRATCH_FP2, Mem::indexed(Gp::R14, sr, 1, l - 16));
                            self.asm
                                .movdqu_mx(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_FP1);
                            self.asm
                                .movdqu_mx(Mem::indexed(Gp::R14, dr, 1, l - 16), SCRATCH_FP2);
                        }
                    } else {
                        self.asm
                            .vmovdqu_ym(SCRATCH_FP1, Mem::indexed(Gp::R14, sr, 1, 0));
                        self.asm
                            .vmovdqu_ym(SCRATCH_FP2, Mem::indexed(Gp::R14, sr, 1, l - 32));
                        self.asm
                            .vmovdqu_my(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_FP1);
                        self.asm
                            .vmovdqu_my(Mem::indexed(Gp::R14, dr, 1, l - 32), SCRATCH_FP2);
                        self.asm.vzeroupper();
                    }
                    return Ok(());
                }
                // Mandatory bounds checks FIRST unless proven by BCE (even when len == 0!).
                if self.layout.spectre_mitigations || !dst_checked {
                    let dr = self.gp_read(dst, SCRATCH_GP2);
                    self.emit_bounds_check(dr, u64::from(len));
                }
                if self.layout.spectre_mitigations || !src_checked {
                    let sr = self.gp_read(src, SCRATCH_GP2);
                    self.emit_bounds_check(sr, u64::from(len));
                }
                if len == 0 {
                    // Never dereference R14 (NULL on 0-capacity memories).
                } else if len == 1 {
                    let sr = self.gp_read(src, SCRATCH_GP1);
                    self.asm
                        .movzx_rm8(false, SCRATCH_GP1, Mem::indexed(Gp::R14, sr, 1, 0));
                    let dr = self.gp_read(dst, SCRATCH_GP2);
                    self.asm
                        .mov_mr8(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_GP1);
                } else if len == 2 {
                    let sr = self.gp_read(src, SCRATCH_GP1);
                    self.asm
                        .movzx_rm16(false, SCRATCH_GP1, Mem::indexed(Gp::R14, sr, 1, 0));
                    let dr = self.gp_read(dst, SCRATCH_GP2);
                    self.asm
                        .mov_mr16(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_GP1);
                } else if len == 3 {
                    let sr = self.gp_read(src, SCRATCH_GP2);
                    self.asm
                        .movzx_rm16(false, SCRATCH_GP1, Mem::indexed(Gp::R14, sr, 1, 0));
                    self.asm
                        .movzx_rm8(false, SCRATCH_GP2, Mem::indexed(Gp::R14, sr, 1, 2));
                    self.asm.movd_xr(SCRATCH_FP2, SCRATCH_GP2);
                    let dr = self.gp_read(dst, SCRATCH_GP2);
                    self.asm
                        .mov_mr16(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_GP1);
                    self.asm.movd_rx(SCRATCH_GP1, SCRATCH_FP2);
                    self.asm
                        .mov_mr8(Mem::indexed(Gp::R14, dr, 1, 2), SCRATCH_GP1);
                } else if len <= 32 {
                    // Direct SIB addressing `[R14 + idx*1 + disp]` eliminates `mov + add` pointer materialization.
                    let sr = self.gp_read(src, SCRATCH_GP1);
                    let dr = self.gp_read(dst, SCRATCH_GP2);
                    let l = len as i32;
                    if len == 4 {
                        self.asm
                            .movss_xm(SCRATCH_FP1, Mem::indexed(Gp::R14, sr, 1, 0));
                        self.asm
                            .movss_mx(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_FP1);
                    } else if len <= 7 {
                        self.asm
                            .movss_xm(SCRATCH_FP1, Mem::indexed(Gp::R14, sr, 1, 0));
                        self.asm
                            .movss_xm(SCRATCH_FP2, Mem::indexed(Gp::R14, sr, 1, l - 4));
                        self.asm
                            .movss_mx(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_FP1);
                        self.asm
                            .movss_mx(Mem::indexed(Gp::R14, dr, 1, l - 4), SCRATCH_FP2);
                    } else if len == 8 {
                        self.asm
                            .movsd_xm(SCRATCH_FP1, Mem::indexed(Gp::R14, sr, 1, 0));
                        self.asm
                            .movsd_mx(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_FP1);
                    } else if len <= 15 {
                        self.asm
                            .movsd_xm(SCRATCH_FP1, Mem::indexed(Gp::R14, sr, 1, 0));
                        self.asm
                            .movsd_xm(SCRATCH_FP2, Mem::indexed(Gp::R14, sr, 1, l - 8));
                        self.asm
                            .movsd_mx(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_FP1);
                        self.asm
                            .movsd_mx(Mem::indexed(Gp::R14, dr, 1, l - 8), SCRATCH_FP2);
                    } else if len == 16 {
                        self.asm
                            .movdqu_xm(SCRATCH_FP1, Mem::indexed(Gp::R14, sr, 1, 0));
                        self.asm
                            .movdqu_mx(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_FP1);
                    } else if len == 32 && self.isa.has_avx2 {
                        self.asm
                            .vmovdqu_ym(SCRATCH_FP1, Mem::indexed(Gp::R14, sr, 1, 0));
                        self.asm
                            .vmovdqu_my(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_FP1);
                        self.asm.vzeroupper();
                    } else {
                        self.asm
                            .movdqu_xm(SCRATCH_FP1, Mem::indexed(Gp::R14, sr, 1, 0));
                        self.asm
                            .movdqu_xm(SCRATCH_FP2, Mem::indexed(Gp::R14, sr, 1, l - 16));
                        self.asm
                            .movdqu_mx(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_FP1);
                        self.asm
                            .movdqu_mx(Mem::indexed(Gp::R14, dr, 1, l - 16), SCRATCH_FP2);
                    }
                } else if self.isa.has_avx512 && len == 64 {
                    // Single 64-byte AVX-512 load + store (inherently overlap-safe!).
                    let sr = self.gp_read(src, SCRATCH_GP1);
                    let dr = self.gp_read(dst, SCRATCH_GP2);
                    self.asm
                        .vmovdqu64_zm(SCRATCH_FP1, Mem::indexed(Gp::R14, sr, 1, 0));
                    self.asm
                        .vmovdqu64_mz(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_FP1);
                    self.asm.vzeroupper();
                } else if self.isa.has_avx2 && len <= 64 {
                    // Overlap-safe branchless 33..=64 bytes: load BOTH 32-byte halves before storing!
                    let sr = self.gp_read(src, SCRATCH_GP1);
                    let dr = self.gp_read(dst, SCRATCH_GP2);
                    let l = len as i32;
                    self.asm
                        .vmovdqu_ym(SCRATCH_FP1, Mem::indexed(Gp::R14, sr, 1, 0));
                    self.asm
                        .vmovdqu_ym(SCRATCH_FP2, Mem::indexed(Gp::R14, sr, 1, l - 32));
                    self.asm
                        .vmovdqu_my(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_FP1);
                    self.asm
                        .vmovdqu_my(Mem::indexed(Gp::R14, dr, 1, l - 32), SCRATCH_FP2);
                    self.asm.vzeroupper();
                } else if self.isa.has_avx2 {
                    // Overlap-safe 65..=128 bytes with 32B AVX2 chunks: branch on `dst > src`.
                    let dr = self.gp_read(dst, SCRATCH_GP2);
                    if dr != SCRATCH_GP2 {
                        self.asm.mov_rr(self.layout.memory64, SCRATCH_GP2, dr);
                    }
                    self.asm.add_rr(true, SCRATCH_GP2, Gp::R14);
                    let sr = self.gp_read(src, SCRATCH_GP1);
                    if sr != SCRATCH_GP1 {
                        self.asm.mov_rr(self.layout.memory64, SCRATCH_GP1, sr);
                    }
                    self.asm.add_rr(true, SCRATCH_GP1, Gp::R14);
                    let l = len as i32;
                    let lbl_bwd = self.asm.new_label();
                    let lbl_done = self.asm.new_label();
                    self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    self.asm.jcc(Cond::A, lbl_bwd);
                    // Forward (`dst <= src`): copy non-overlapping 32B prefix chunks, then load last 2 overlapping chunks before writing both.
                    let mut off = 0i32;
                    while off + 64 < l {
                        self.asm
                            .vmovdqu_ym(SCRATCH_FP1, Mem::base_disp(SCRATCH_GP1, off));
                        self.asm
                            .vmovdqu_my(Mem::base_disp(SCRATCH_GP2, off), SCRATCH_FP1);
                        off += 32;
                    }
                    self.asm
                        .vmovdqu_ym(SCRATCH_FP1, Mem::base_disp(SCRATCH_GP1, off));
                    self.asm
                        .vmovdqu_ym(SCRATCH_FP2, Mem::base_disp(SCRATCH_GP1, l - 32));
                    self.asm
                        .vmovdqu_my(Mem::base_disp(SCRATCH_GP2, off), SCRATCH_FP1);
                    self.asm
                        .vmovdqu_my(Mem::base_disp(SCRATCH_GP2, l - 32), SCRATCH_FP2);
                    self.asm.jmp(lbl_done);
                    self.asm.bind(lbl_bwd);
                    // Backward (`dst > src`): copy non-overlapping 32B suffix chunks, then load first 2 overlapping chunks before writing both.
                    let mut cur = l;
                    while cur > 64 {
                        cur -= 32;
                        self.asm
                            .vmovdqu_ym(SCRATCH_FP1, Mem::base_disp(SCRATCH_GP1, cur));
                        self.asm
                            .vmovdqu_my(Mem::base_disp(SCRATCH_GP2, cur), SCRATCH_FP1);
                    }
                    self.asm
                        .vmovdqu_ym(SCRATCH_FP1, Mem::base_disp(SCRATCH_GP1, cur - 32));
                    self.asm.vmovdqu_ym(SCRATCH_FP2, Mem::base(SCRATCH_GP1));
                    self.asm
                        .vmovdqu_my(Mem::base_disp(SCRATCH_GP2, cur - 32), SCRATCH_FP1);
                    self.asm.vmovdqu_my(Mem::base(SCRATCH_GP2), SCRATCH_FP2);
                    self.asm.bind(lbl_done);
                    self.asm.vzeroupper();
                } else {
                    // Materialize `SCRATCH_GP2 = R14 + dst` and `SCRATCH_GP1 = R14 + src` (zero extra GP regs!).
                    let dr = self.gp_read(dst, SCRATCH_GP2);
                    if dr != SCRATCH_GP2 {
                        self.asm.mov_rr(self.layout.memory64, SCRATCH_GP2, dr);
                    }
                    self.asm.add_rr(true, SCRATCH_GP2, Gp::R14);
                    let sr = self.gp_read(src, SCRATCH_GP1);
                    if sr != SCRATCH_GP1 {
                        self.asm.mov_rr(self.layout.memory64, SCRATCH_GP1, sr);
                    }
                    self.asm.add_rr(true, SCRATCH_GP1, Gp::R14);
                    let l = len as i32;
                    {
                        // Overlap-safe 33..=128 bytes: branch on `dst > src`.
                        let lbl_bwd = self.asm.new_label();
                        let lbl_done = self.asm.new_label();
                        self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                        self.asm.jcc(Cond::A, lbl_bwd);
                        // Forward (`dst <= src`): write non-overlapping prefix chunks, then load last 2 overlapping chunks before writing both!
                        let mut off = 0i32;
                        while off + 32 < l {
                            self.asm
                                .movdqu_xm(SCRATCH_FP1, Mem::base_disp(SCRATCH_GP1, off));
                            self.asm
                                .movdqu_mx(Mem::base_disp(SCRATCH_GP2, off), SCRATCH_FP1);
                            off += 16;
                        }
                        self.asm
                            .movdqu_xm(SCRATCH_FP1, Mem::base_disp(SCRATCH_GP1, off));
                        self.asm
                            .movdqu_xm(SCRATCH_FP2, Mem::base_disp(SCRATCH_GP1, l - 16));
                        self.asm
                            .movdqu_mx(Mem::base_disp(SCRATCH_GP2, off), SCRATCH_FP1);
                        self.asm
                            .movdqu_mx(Mem::base_disp(SCRATCH_GP2, l - 16), SCRATCH_FP2);
                        self.asm.jmp(lbl_done);
                        self.asm.bind(lbl_bwd);
                        // Backward (`dst > src`): write non-overlapping suffix chunks, then load first 2 overlapping chunks before writing both!
                        let mut cur = l;
                        while cur > 32 {
                            cur -= 16;
                            self.asm
                                .movdqu_xm(SCRATCH_FP1, Mem::base_disp(SCRATCH_GP1, cur));
                            self.asm
                                .movdqu_mx(Mem::base_disp(SCRATCH_GP2, cur), SCRATCH_FP1);
                        }
                        self.asm
                            .movdqu_xm(SCRATCH_FP1, Mem::base_disp(SCRATCH_GP1, cur - 16));
                        self.asm.movdqu_xm(SCRATCH_FP2, Mem::base(SCRATCH_GP1));
                        self.asm
                            .movdqu_mx(Mem::base_disp(SCRATCH_GP2, cur - 16), SCRATCH_FP1);
                        self.asm.movdqu_mx(Mem::base(SCRATCH_GP2), SCRATCH_FP2);
                        self.asm.bind(lbl_done);
                    }
                }
            }
            Op::MemFillConst {
                dst,
                val,
                len,
                checked,
            } => {
                // Mandatory bounds check FIRST unless proven by BCE (even when len == 0!).
                let spectre_clamped = self.layout.spectre_mitigations
                    && !(self.layout.is_store && self.module.memory_shared)
                    && len > 0
                    && self.layout.mem_min_bytes >= u64::from(len);
                if spectre_clamped {
                    let dr0 = self.gp_read(dst, SCRATCH_GP2);
                    let (dr_c, _) = self.emit_bounds_check_for_access(dr0, 0, u64::from(len));
                    self.asm
                        .mov_mr(true, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP), dr_c);
                } else if self.layout.spectre_mitigations || !checked {
                    let dr = self.gp_read(dst, SCRATCH_GP2);
                    self.emit_bounds_check(dr, u64::from(len));
                }
                let val_is_zero = matches!(self.loc(val), Loc::Remat(RematConst::I32(0)));
                if len >= 64 && self.isa.has_avx512 {
                    if val_is_zero {
                        self.asm.vpxord_zzz(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP1);
                    } else {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        self.asm.movd_xr(SCRATCH_FP1, vr);
                        self.asm.vpbroadcastb_zx(SCRATCH_FP1, SCRATCH_FP1);
                    }
                    let dr = if spectre_clamped {
                        self.asm.mov_rm(
                            true,
                            SCRATCH_GP2,
                            Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP),
                        );
                        SCRATCH_GP2
                    } else {
                        self.gp_read(dst, SCRATCH_GP2)
                    };
                    let l = len as i32;
                    let mut off = 0i32;
                    while off + 64 < l {
                        self.asm
                            .vmovdqu64_mz(Mem::indexed(Gp::R14, dr, 1, off), SCRATCH_FP1);
                        off += 64;
                    }
                    self.asm
                        .vmovdqu64_mz(Mem::indexed(Gp::R14, dr, 1, l - 64), SCRATCH_FP1);
                    self.asm.vzeroupper();
                } else if len >= 32 && self.isa.has_avx2 {
                    if val_is_zero {
                        self.asm.vpxor_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP1);
                    } else {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        self.asm.movd_xr(SCRATCH_FP1, vr);
                        self.asm.vpbroadcastb_yx(SCRATCH_FP1, SCRATCH_FP1);
                    }
                    let dr = if spectre_clamped {
                        self.asm.mov_rm(
                            true,
                            SCRATCH_GP2,
                            Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP),
                        );
                        SCRATCH_GP2
                    } else {
                        self.gp_read(dst, SCRATCH_GP2)
                    };
                    let l = len as i32;
                    let mut off = 0i32;
                    while off + 32 < l {
                        self.asm
                            .vmovdqu_my(Mem::indexed(Gp::R14, dr, 1, off), SCRATCH_FP1);
                        off += 32;
                    }
                    self.asm
                        .vmovdqu_my(Mem::indexed(Gp::R14, dr, 1, l - 32), SCRATCH_FP1);
                    self.asm.vzeroupper();
                } else if len >= 16 {
                    if val_is_zero {
                        self.asm.pxor(SCRATCH_FP1, SCRATCH_FP1);
                    } else {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        self.asm.movzx_rr8(SCRATCH_GP1, vr);
                        self.asm.mov_ri64(SCRATCH_GP2, 0x0101_0101_0101_0101);
                        self.asm.imul_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                        self.asm.movq_xr(SCRATCH_FP1, SCRATCH_GP1);
                        self.asm.punpcklqdq(SCRATCH_FP1, SCRATCH_FP1);
                    }
                    let dr = if spectre_clamped {
                        self.asm.mov_rm(
                            true,
                            SCRATCH_GP2,
                            Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP),
                        );
                        SCRATCH_GP2
                    } else {
                        self.gp_read(dst, SCRATCH_GP2)
                    };
                    let l = len as i32;
                    let mut off = 0i32;
                    while off + 16 < l {
                        self.asm
                            .movdqu_mx(Mem::indexed(Gp::R14, dr, 1, off), SCRATCH_FP1);
                        off += 16;
                    }
                    self.asm
                        .movdqu_mx(Mem::indexed(Gp::R14, dr, 1, l - 16), SCRATCH_FP1);
                } else if len > 0 {
                    if val_is_zero {
                        self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                    } else {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        self.asm.movzx_rr8(SCRATCH_GP1, vr);
                        if len >= 2 {
                            self.asm.mov_ri64(SCRATCH_GP2, 0x0101_0101_0101_0101);
                            self.asm.imul_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                        }
                    }
                    let dr = if spectre_clamped {
                        self.asm.mov_rm(
                            true,
                            SCRATCH_GP2,
                            Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP),
                        );
                        SCRATCH_GP2
                    } else {
                        self.gp_read(dst, SCRATCH_GP2)
                    };
                    let l = len as i32;
                    if len == 1 {
                        self.asm
                            .mov_mr8(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_GP1);
                    } else if len == 2 {
                        self.asm
                            .mov_mr16(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_GP1);
                    } else if len == 3 {
                        self.asm
                            .mov_mr16(Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_GP1);
                        self.asm
                            .mov_mr8(Mem::indexed(Gp::R14, dr, 1, 2), SCRATCH_GP1);
                    } else if len == 4 {
                        self.asm
                            .mov_mr(false, Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_GP1);
                    } else if len <= 7 {
                        self.asm
                            .mov_mr(false, Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_GP1);
                        self.asm
                            .mov_mr(false, Mem::indexed(Gp::R14, dr, 1, l - 4), SCRATCH_GP1);
                    } else if len == 8 {
                        self.asm
                            .mov_mr(true, Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_GP1);
                    } else {
                        self.asm
                            .mov_mr(true, Mem::indexed(Gp::R14, dr, 1, 0), SCRATCH_GP1);
                        self.asm
                            .mov_mr(true, Mem::indexed(Gp::R14, dr, 1, l - 8), SCRATCH_GP1);
                    }
                }
            }
            // ---- Wasm Threads / Atomics (`0xfe00..=0xfe4e`) ----
            Op::AtomicFence => {
                self.asm.mfence();
            }
            Op::AtomicLoad {
                mem,
                width,
                addr,
                offset,
                ..
            } => {
                let r = res.unwrap();
                self.emit_atomic_ea(mem, addr, offset, width.bytes());
                let d = self.gp_write_reg(r);
                match width {
                    AtomicWidth::B1 => self.asm.movzx_rm8(false, d, Mem::base(SCRATCH_GP1)),
                    AtomicWidth::B2 => self.asm.movzx_rm16(false, d, Mem::base(SCRATCH_GP1)),
                    AtomicWidth::B4 => self.asm.mov_rm(false, d, Mem::base(SCRATCH_GP1)),
                    AtomicWidth::B8 => self.asm.mov_rm(true, d, Mem::base(SCRATCH_GP1)),
                }
                self.gp_commit(r, d);
            }
            Op::AtomicStore {
                mem,
                width,
                addr,
                val,
                offset,
            } => {
                self.emit_atomic_ea(mem, addr, offset, width.bytes());
                let vr = self.gp_read(val, SCRATCH_GP2);
                if vr != SCRATCH_GP2 {
                    self.asm.mov_rr(width == AtomicWidth::B8, SCRATCH_GP2, vr);
                }
                match width {
                    AtomicWidth::B1 => self.asm.xchg_rm8(SCRATCH_GP2, Mem::base(SCRATCH_GP1)),
                    AtomicWidth::B2 => self.asm.xchg_rm16(SCRATCH_GP2, Mem::base(SCRATCH_GP1)),
                    AtomicWidth::B4 => self.asm.xchg_rm(false, SCRATCH_GP2, Mem::base(SCRATCH_GP1)),
                    AtomicWidth::B8 => self.asm.xchg_rm(true, SCRATCH_GP2, Mem::base(SCRATCH_GP1)),
                }
            }
            Op::AtomicRmw {
                mem,
                op,
                width,
                addr,
                val,
                offset,
                ..
            } => {
                let r = res.unwrap();
                self.emit_atomic_ea(mem, addr, offset, width.bytes());
                let vr = self.gp_read(val, SCRATCH_GP2);
                if vr != SCRATCH_GP2 {
                    self.asm.mov_rr(width == AtomicWidth::B8, SCRATCH_GP2, vr);
                }
                let is64 = width == AtomicWidth::B8;
                match op {
                    AtomicRmwOp::Add | AtomicRmwOp::Sub => {
                        if op == AtomicRmwOp::Sub {
                            self.asm.neg(is64, SCRATCH_GP2);
                        }
                        match width {
                            AtomicWidth::B1 => {
                                self.asm.lock_xadd_mr8(Mem::base(SCRATCH_GP1), SCRATCH_GP2);
                                self.asm.movzx_rr8(Gp::Rax, SCRATCH_GP2);
                            }
                            AtomicWidth::B2 => {
                                self.asm.lock_xadd_mr16(Mem::base(SCRATCH_GP1), SCRATCH_GP2);
                                self.asm.mov_rr(false, Gp::Rax, SCRATCH_GP2);
                                self.asm.and_ri(false, Gp::Rax, 0xffff);
                            }
                            AtomicWidth::B4 => {
                                self.asm
                                    .lock_xadd_mr(false, Mem::base(SCRATCH_GP1), SCRATCH_GP2);
                                self.asm.mov_rr(false, Gp::Rax, SCRATCH_GP2);
                            }
                            AtomicWidth::B8 => {
                                self.asm
                                    .lock_xadd_mr(true, Mem::base(SCRATCH_GP1), SCRATCH_GP2);
                                self.asm.mov_rr(true, Gp::Rax, SCRATCH_GP2);
                            }
                        }
                    }
                    AtomicRmwOp::Xchg => match width {
                        AtomicWidth::B1 => {
                            self.asm.xchg_rm8(SCRATCH_GP2, Mem::base(SCRATCH_GP1));
                            self.asm.movzx_rr8(Gp::Rax, SCRATCH_GP2);
                        }
                        AtomicWidth::B2 => {
                            self.asm.xchg_rm16(SCRATCH_GP2, Mem::base(SCRATCH_GP1));
                            self.asm.mov_rr(false, Gp::Rax, SCRATCH_GP2);
                            self.asm.and_ri(false, Gp::Rax, 0xffff);
                        }
                        AtomicWidth::B4 => {
                            self.asm.xchg_rm(false, SCRATCH_GP2, Mem::base(SCRATCH_GP1));
                            self.asm.mov_rr(false, Gp::Rax, SCRATCH_GP2);
                        }
                        AtomicWidth::B8 => {
                            self.asm.xchg_rm(true, SCRATCH_GP2, Mem::base(SCRATCH_GP1));
                            self.asm.mov_rr(true, Gp::Rax, SCRATCH_GP2);
                        }
                    },
                    AtomicRmwOp::And | AtomicRmwOp::Or | AtomicRmwOp::Xor => {
                        match width {
                            AtomicWidth::B1 => {
                                self.asm.movzx_rm8(false, Gp::Rax, Mem::base(SCRATCH_GP1))
                            }
                            AtomicWidth::B2 => {
                                self.asm.movzx_rm16(false, Gp::Rax, Mem::base(SCRATCH_GP1))
                            }
                            AtomicWidth::B4 => {
                                self.asm.mov_rm(false, Gp::Rax, Mem::base(SCRATCH_GP1))
                            }
                            AtomicWidth::B8 => {
                                self.asm.mov_rm(true, Gp::Rax, Mem::base(SCRATCH_GP1))
                            }
                        }
                        let lp = self.asm.new_label();
                        self.asm.bind(lp);
                        self.asm.mov_rr(is64, Gp::Rcx, Gp::Rax);
                        match op {
                            AtomicRmwOp::And => self.asm.and_rr(is64, Gp::Rcx, SCRATCH_GP2),
                            AtomicRmwOp::Or => self.asm.or_rr(is64, Gp::Rcx, SCRATCH_GP2),
                            AtomicRmwOp::Xor => self.asm.xor_rr(is64, Gp::Rcx, SCRATCH_GP2),
                            _ => unreachable!(),
                        }
                        match width {
                            AtomicWidth::B1 => {
                                self.asm.lock_cmpxchg_mr8(Mem::base(SCRATCH_GP1), Gp::Rcx)
                            }
                            AtomicWidth::B2 => {
                                self.asm.lock_cmpxchg_mr16(Mem::base(SCRATCH_GP1), Gp::Rcx)
                            }
                            AtomicWidth::B4 => {
                                self.asm
                                    .lock_cmpxchg_mr(false, Mem::base(SCRATCH_GP1), Gp::Rcx)
                            }
                            AtomicWidth::B8 => {
                                self.asm
                                    .lock_cmpxchg_mr(true, Mem::base(SCRATCH_GP1), Gp::Rcx)
                            }
                        }
                        self.asm.jcc(Cond::Ne, lp);
                        match width {
                            AtomicWidth::B1 => self.asm.movzx_rr8(Gp::Rax, Gp::Rax),
                            AtomicWidth::B2 => self.asm.and_ri(false, Gp::Rax, 0xffff),
                            AtomicWidth::B4 => self.asm.mov_rr(false, Gp::Rax, Gp::Rax),
                            AtomicWidth::B8 => {}
                        }
                    }
                }
                let d = self.gp_write_reg(r);
                if d != Gp::Rax {
                    self.asm.mov_rr(is64, d, Gp::Rax);
                }
                self.gp_commit(r, d);
            }
            Op::AtomicCmpxchg {
                mem,
                width,
                res_ty,
                addr,
                expected,
                replacement,
                offset,
            } => {
                let r = res.unwrap();
                let is64 = width == AtomicWidth::B8;
                self.emit_atomic_ea(mem, addr, offset, width.bytes());
                // Save host_ptr across `emit_parallel_moves` (which may use SCRATCH_GP1/GP2 for cycles).
                self.asm
                    .mov_mr(true, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP), SCRATCH_GP1);
                let moves = [
                    (
                        MoveLoc::Gp(Gp::Rax),
                        MoveLoc::from(self.loc(expected)),
                        res_ty,
                    ),
                    (
                        MoveLoc::Gp(SCRATCH_GP2),
                        MoveLoc::from(self.loc(replacement)),
                        res_ty,
                    ),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                self.asm
                    .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP));
                match width {
                    AtomicWidth::B1 => {
                        self.asm
                            .lock_cmpxchg_mr8(Mem::base(SCRATCH_GP1), SCRATCH_GP2);
                        self.asm.movzx_rr8(Gp::Rax, Gp::Rax);
                    }
                    AtomicWidth::B2 => {
                        self.asm
                            .lock_cmpxchg_mr16(Mem::base(SCRATCH_GP1), SCRATCH_GP2);
                        self.asm.and_ri(false, Gp::Rax, 0xffff);
                    }
                    AtomicWidth::B4 => {
                        self.asm
                            .lock_cmpxchg_mr(false, Mem::base(SCRATCH_GP1), SCRATCH_GP2);
                        self.asm.mov_rr(false, Gp::Rax, Gp::Rax);
                    }
                    AtomicWidth::B8 => {
                        self.asm
                            .lock_cmpxchg_mr(true, Mem::base(SCRATCH_GP1), SCRATCH_GP2);
                    }
                }
                let d = self.gp_write_reg(r);
                if d != Gp::Rax {
                    self.asm.mov_rr(is64, d, Gp::Rax);
                }
                self.gp_commit(r, d);
            }
            Op::AtomicWait {
                mem,
                is_64,
                addr,
                expected,
                timeout,
                offset,
            } => {
                let r = res.unwrap();
                if !self.module.mem_is_shared(mem) {
                    let lbl = self.trap_unreach_lbl();
                    self.asm.jmp(lbl);
                } else {
                    self.emit_atomic_ea(mem, addr, offset, if is_64 { 8 } else { 4 });
                    self.asm
                        .mov_mr(true, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP), SCRATCH_GP1);
                    let ety = if is_64 { Ty::I64 } else { Ty::I32 };
                    let moves = [
                        (MoveLoc::Gp(Gp::Rsi), MoveLoc::from(self.loc(expected)), ety),
                        (
                            MoveLoc::Gp(Gp::Rdx),
                            MoveLoc::from(self.loc(timeout)),
                            Ty::I64,
                        ),
                    ];
                    emit_parallel_moves(&mut self.asm, &moves);
                    self.asm
                        .mov_rm(true, Gp::Rdi, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP));
                    self.asm.mov_ri32(Gp::Rcx, u32::from(is_64));
                    self.asm.call_reloc(RelocTarget::Helper(HELPER_ATOMIC_WAIT));
                    let d = self.gp_write_reg(r);
                    if d != Gp::Rax {
                        self.asm.mov_rr(false, d, Gp::Rax);
                    }
                    self.gp_commit(r, d);
                }
            }
            Op::AtomicNotify {
                mem,
                addr,
                count,
                offset,
            } => {
                let r = res.unwrap();
                self.emit_atomic_ea(mem, addr, offset, 4);
                if !self.module.mem_is_shared(mem) {
                    let d = self.gp_write_reg(r);
                    self.asm.xor_rr(false, d, d);
                    self.gp_commit(r, d);
                } else {
                    self.asm
                        .mov_mr(true, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP), SCRATCH_GP1);
                    let moves = [(
                        MoveLoc::Gp(Gp::Rsi),
                        MoveLoc::from(self.loc(count)),
                        Ty::I32,
                    )];
                    emit_parallel_moves(&mut self.asm, &moves);
                    self.asm
                        .mov_rm(true, Gp::Rdi, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP));
                    self.asm
                        .call_reloc(RelocTarget::Helper(HELPER_ATOMIC_NOTIFY));
                    let d = self.gp_write_reg(r);
                    if d != Gp::Rax {
                        self.asm.mov_rr(false, d, Gp::Rax);
                    }
                    self.gp_commit(r, d);
                }
            }
            _ => unreachable!("expected a memory opcode"),
        }
        Ok(())
    }

    /// If `op` is a non-bounds-checked (or guard-covered) scalar `Load`/`LoadScaled` whose
    /// address resides in a GP register, returns `(ty, addr_gp, mem)` for direct x86-64
    /// memory-operand folding into an immediately adjacent single-use ALU/FP/Cmp consumer.
    pub(super) fn foldable_mem_load(&self, op: Op) -> Option<(Ty, Gp, Mem)> {
        if self.layout.spectre_mitigations {
            return None;
        }
        match op {
            Op::Load {
                kind,
                addr,
                offset,
                checked,
            } => {
                let guard_ok = self.layout.use_guard_pages
                    && !self.layout.memory64
                    && offset <= u32::MAX as u64;
                if !checked && !guard_ok {
                    return None;
                }
                let disp = i32::try_from(offset).ok()?;
                let Loc::Gp(ag) = self.loc(addr) else {
                    return None;
                };
                if ag == Gp::Rsp {
                    return None;
                }
                let ty = match kind {
                    LoadKind::I32 => Ty::I32,
                    LoadKind::I64 => Ty::I64,
                    LoadKind::F32 => Ty::F32,
                    LoadKind::F64 => Ty::F64,
                    _ => return None,
                };
                Some((ty, ag, Mem::indexed(Gp::R14, ag, 1, disp)))
            }
            Op::LoadScaled {
                kind,
                addr,
                scale,
                offset,
            } => {
                let Loc::Gp(ag) = self.loc(addr) else {
                    return None;
                };
                if ag == Gp::Rsp {
                    return None;
                }
                let ty = match kind {
                    LoadKind::I32 => Ty::I32,
                    LoadKind::I64 => Ty::I64,
                    LoadKind::F32 => Ty::F32,
                    LoadKind::F64 => Ty::F64,
                    _ => return None,
                };
                Some((ty, ag, Mem::indexed(Gp::R14, ag, scale, offset as i32)))
            }
            _ => None,
        }
    }

    /// Tries to fuse a single-use adjacent scalar memory load `lv` directly into consumer `next_op`.
    pub(super) fn try_fuse_load_into_inst(
        &mut self,
        lv: Val,
        load_ty: Ty,
        ag: Gp,
        mem: Mem,
        next_res: Option<Val>,
        next_op: Op,
    ) -> bool {
        match next_op {
            Op::I32Bin(bop, a, b) | Op::I64Bin(bop, a, b) => {
                let is64 = matches!(next_op, Op::I64Bin(..));
                if (is64 && load_ty != Ty::I64) || (!is64 && load_ty != Ty::I32) || a == b {
                    return false;
                }
                if !matches!(
                    bop,
                    IntBinOp::Add
                        | IntBinOp::Sub
                        | IntBinOp::Mul
                        | IntBinOp::And
                        | IntBinOp::Or
                        | IntBinOp::Xor
                ) {
                    return false;
                }
                let is_comm = bop != IntBinOp::Sub;
                let other = if b == lv {
                    a
                } else if a == lv && is_comm {
                    b
                } else {
                    return false;
                };
                let r = next_res.unwrap();
                let d = self.gp_write_reg(r);
                if d == ag && self.loc(other) != Loc::Gp(d) {
                    return false;
                }
                self.live_flags = None;
                let or_reg = self.gp_read(other, d);
                if or_reg != d {
                    self.asm.mov_rr(is64, d, or_reg);
                }
                match bop {
                    IntBinOp::Add => self.asm.add_rm(is64, d, mem),
                    IntBinOp::Sub => self.asm.sub_rm(is64, d, mem),
                    IntBinOp::Mul => self.asm.imul_rm(is64, d, mem),
                    IntBinOp::And => self.asm.and_rm(is64, d, mem),
                    IntBinOp::Or => self.asm.or_rm(is64, d, mem),
                    IntBinOp::Xor => self.asm.xor_rm(is64, d, mem),
                    _ => unreachable!(),
                }
                self.gp_commit(r, d);
                true
            }
            Op::F32Bin(bop, a, b) | Op::F64Bin(bop, a, b) => {
                let is64 = matches!(next_op, Op::F64Bin(..));
                if (is64 && load_ty != Ty::F64) || (!is64 && load_ty != Ty::F32) || a == b {
                    return false;
                }
                if !matches!(
                    bop,
                    FloatBinOp::Add | FloatBinOp::Sub | FloatBinOp::Mul | FloatBinOp::Div
                ) {
                    return false;
                }
                let is_comm = matches!(bop, FloatBinOp::Add | FloatBinOp::Mul);
                let other = if b == lv {
                    a
                } else if a == lv && is_comm {
                    b
                } else {
                    return false;
                };
                let r = next_res.unwrap();
                let d = self.fp_write_reg(r);
                self.live_flags = None;
                let or_reg = self.fp_read(other, SCRATCH_FP1);
                if self.isa.has_avx2 {
                    match (is64, bop) {
                        (false, FloatBinOp::Add) => self.asm.vaddss_xxm(d, or_reg, mem),
                        (false, FloatBinOp::Sub) => self.asm.vsubss_xxm(d, or_reg, mem),
                        (false, FloatBinOp::Mul) => self.asm.vmulss_xxm(d, or_reg, mem),
                        (false, FloatBinOp::Div) => self.asm.vdivss_xxm(d, or_reg, mem),
                        (true, FloatBinOp::Add) => self.asm.vaddsd_xxm(d, or_reg, mem),
                        (true, FloatBinOp::Sub) => self.asm.vsubsd_xxm(d, or_reg, mem),
                        (true, FloatBinOp::Mul) => self.asm.vmulsd_xxm(d, or_reg, mem),
                        (true, FloatBinOp::Div) => self.asm.vdivsd_xxm(d, or_reg, mem),
                        _ => unreachable!(),
                    }
                } else {
                    self.asm.movaps_rr(d, or_reg);
                    match (is64, bop) {
                        (false, FloatBinOp::Add) => self.asm.addss_xm(d, mem),
                        (false, FloatBinOp::Sub) => self.asm.subss_xm(d, mem),
                        (false, FloatBinOp::Mul) => self.asm.mulss_xm(d, mem),
                        (false, FloatBinOp::Div) => self.asm.divss_xm(d, mem),
                        (true, FloatBinOp::Add) => self.asm.addsd_xm(d, mem),
                        (true, FloatBinOp::Sub) => self.asm.subsd_xm(d, mem),
                        (true, FloatBinOp::Mul) => self.asm.mulsd_xm(d, mem),
                        (true, FloatBinOp::Div) => self.asm.divsd_xm(d, mem),
                        _ => unreachable!(),
                    }
                }
                self.fp_commit(r, d);
                true
            }
            _ => false,
        }
    }

    /// Tries to fuse a single-use final scalar memory load `lv` directly into an integer `CmpBranch`.
    pub(super) fn try_fuse_load_into_term(
        &mut self,
        lv: Val,
        load_ty: Ty,
        mem: Mem,
        term: Term,
        next_bb: Option<u32>,
    ) -> bool {
        let Term::CmpBranch {
            kind,
            a,
            b,
            then_bb,
            then_args,
            else_bb,
            else_args,
        } = term
        else {
            return false;
        };
        let (is64, cop) = match kind {
            CmpBranchKind::I32(c) if load_ty == Ty::I32 => (false, c),
            CmpBranchKind::I64(c) if load_ty == Ty::I64 => (true, c),
            _ => return false,
        };
        if a == b {
            return false;
        }
        let (other, eff_cop) = if b == lv {
            (a, cop)
        } else if a == lv {
            (b, cop.swap())
        } else {
            return false;
        };
        self.live_flags = None;
        let or_reg = self.gp_read(other, SCRATCH_GP1);
        let cond = cmp_to_cond(eff_cop);
        let loop_backedge_inline = next_bb != Some(then_bb.0)
            && self.ir.blocks[then_bb.0 as usize].is_loop_header
            && self.edge_has_moves(then_bb.0, then_args);
        if loop_backedge_inline
            && self.can_hoist_flag_preserving_moves(then_bb.0, then_args, else_bb.0, else_args)
        {
            self.asm.cmp_rm(is64, or_reg, mem);
            self.emit_edge_moves(then_bb.0, then_args);
            self.asm.jcc(cond, self.bb_labels[then_bb.0 as usize]);
            self.emit_edge_moves(else_bb.0, else_args);
            if next_bb != Some(else_bb.0) {
                self.asm.jmp(self.bb_labels[else_bb.0 as usize]);
            }
            return true;
        }
        let invert_to_else = next_bb == Some(then_bb.0) || loop_backedge_inline;
        if invert_to_else {
            let else_lbl = self.edge_target_label(else_bb.0, else_args);
            self.asm.cmp_rm(is64, or_reg, mem);
            self.asm.jcc(cond.invert(), else_lbl);
            self.emit_edge_moves(then_bb.0, then_args);
            if next_bb != Some(then_bb.0) {
                self.asm.jmp(self.bb_labels[then_bb.0 as usize]);
            }
        } else {
            let then_lbl = self.edge_target_label(then_bb.0, then_args);
            self.asm.cmp_rm(is64, or_reg, mem);
            self.asm.jcc(cond, then_lbl);
            self.emit_edge_moves(else_bb.0, else_args);
            if next_bb != Some(else_bb.0) {
                self.asm.jmp(self.bb_labels[else_bb.0 as usize]);
            }
        }
        true
    }
}

/// Returns `true` iff a non-bulk `Op::BoundsCheck { addr, end_off, for_bulk: false }` at `next_idx - 1`
/// is guaranteed to be enforced by a subsequent hardware-trapping memory access on the same `addr`
/// with `offset + bytes >= end_off` before any observable side effect (preserving exact OOB trap
/// semantics even when Pass 3 DCE deletes a dead coalesced load).
pub(crate) fn bounds_check_covered_by_subsequent_mem_op(
    insts: &[crate::x64::ir::Inst],
    next_idx: usize,
    addr: Val,
    end_off: u64,
) -> bool {
    if end_off == 0 || end_off > (u32::MAX as u64) + 16 {
        return false;
    }
    for inst in &insts[next_idx..] {
        match inst.op {
            Op::Load {
                kind,
                addr: a,
                offset,
                ..
            } if a == addr => {
                if offset <= u32::MAX as u64 && offset.saturating_add(kind.bytes()) >= end_off {
                    return true;
                }
            }
            Op::V128LoadLane {
                width,
                addr: a,
                offset,
                ..
            } if a == addr => {
                if offset <= u32::MAX as u64 && offset.saturating_add(u64::from(width)) >= end_off {
                    return true;
                }
            }
            Op::Store {
                kind,
                addr: a,
                offset,
                ..
            } if a == addr => {
                return offset <= u32::MAX as u64 && offset.saturating_add(kind.bytes()) >= end_off;
            }
            Op::V128StoreLane {
                width,
                addr: a,
                offset,
                ..
            } if a == addr => {
                return offset <= u32::MAX as u64
                    && offset.saturating_add(u64::from(width)) >= end_off;
            }
            Op::F64x4BinMem {
                lhs,
                lhs_off,
                rhs,
                rhs_off,
                rhs_is_splat,
                ..
            } => {
                let lhs_ok = lhs == addr
                    && lhs_off <= u32::MAX as u64
                    && lhs_off.saturating_add(32) >= end_off;
                let rhs_ok = !rhs_is_splat
                    && rhs == addr
                    && rhs_off <= u32::MAX as u64
                    && rhs_off.saturating_add(32) >= end_off;
                return lhs_ok || rhs_ok;
            }
            Op::Avx2ByteMask32 {
                combine,
                mem_a,
                addr_a,
                off_a,
                mem_b,
                addr_b,
                off_b,
                ..
            } => {
                let a_ok =
                    mem_a == 0 && addr_a == addr && u64::from(off_a).saturating_add(32) >= end_off;
                let b_ok = combine != ByteMaskCombine::None
                    && mem_b == 0
                    && addr_b == addr
                    && u64::from(off_b).saturating_add(32) >= end_off;
                if a_ok || b_ok {
                    return true;
                }
            }
            ref other if other.has_side_effect() => return false,
            _ => {}
        }
    }
    false
}
