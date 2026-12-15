//! Linear memory, globals, and tables.

use super::moves::{MoveLoc, emit_parallel_moves};
use super::{
    CTX_REG, LowerA64, MEM_BASE_REG, MEM_LEN_REG, PINNED_GLOB_REG, SFP1, SGP1, SGP2, SGP3,
    emit_load_off, emit_store_off,
};
use crate::aarch64::asm::{A64RelocTarget, Cond, Reg};
use crate::aarch64::regalloc::{A64Loc, A64RematConst};
use crate::x64::ir::{LoadKind, Op, StoreKind, Ty, Val};
use crate::x64::{
    HELPER_EXTRA_MEM_COPY, HELPER_EXTRA_MEM_FILL, HELPER_EXTRA_MEM_GROW, HELPER_MEM_COPY,
    HELPER_MEM_FILL, HELPER_MEM_GROW, HELPER_MEM_INIT, HELPER_TABLE_COPY, HELPER_TABLE_FILL,
    HELPER_TABLE_GROW, HELPER_TABLE_INIT, OFF_MEM_RESERVE_BYTES, OFF_SCRATCH_TMP,
    OFF_STORE_MEM_DESCS, OFF_STORE_TABLE_DESCS, TRAP_OOB, TRAP_TABLE_OOB,
};

impl<'a> LowerA64<'a> {
    pub(super) fn emit_speculation_barrier(&mut self) {
        if self.layout.spectre_mitigations {
            self.asm.dsb_nsh();
            self.asm.isb();
        }
    }

    /// Emits a bounds check for a linear-memory 0 access `[addr + offset .. addr + offset + access_bytes)`.
    ///
    /// Under `spectre_mitigations`, uses branchless ARMv8 `csel(..., xzr, ls) + csdb` index
    /// clamping when `mem_min_bytes >= access_bytes`, keeping all speculative accesses strictly
    /// inside `[MEM_BASE_REG .. MEM_BASE_REG + mem_min_bytes)` without a full `dsb nsh; isb` flush.
    pub(super) fn emit_bounds_check_for_access(
        &mut self,
        addr: Reg,
        offset: u64,
        access_bytes: u64,
    ) -> (Reg, u64) {
        if !self.layout.spectre_mitigations || (self.layout.is_store && self.module.memory_shared) {
            self.emit_bounds_check(addr, offset.saturating_add(access_bytes));
            return (addr, offset);
        }
        let oob = self.trap_label(TRAP_OOB);
        let Some(end_off) = offset.checked_add(access_bytes) else {
            self.asm.b(oob);
            return (addr, offset);
        };
        if !self.layout.memory64 {
            self.asm.uxtw(SGP2, addr);
        } else {
            self.asm.mov_r(true, SGP2, addr);
        }
        // Case 1: Fixed-size memory (`min == max`) with small offset (`< 16 MiB`).
        if let Some(cap) = self.layout.fixed_mem_bytes {
            if end_off > cap {
                self.asm.b(oob);
                return (addr, offset);
            }
            if access_bytes >= 1 && offset < (1u64 << 24) {
                let max_addr = cap - end_off;
                if max_addr < 4096 {
                    self.asm.cmp_imm(true, SGP2, max_addr as u16);
                } else {
                    self.asm.mov_imm64(SGP3, max_addr);
                    self.asm.cmp_r(true, SGP2, SGP3);
                }
                self.asm.b_cond(Cond::Hi, oob);
                self.asm.csel(true, SGP2, SGP2, Reg::XZR, Cond::Ls);
                self.asm.csdb();
                return (SGP2, offset);
            }
            self.emit_bounds_check(addr, end_off);
            return (addr, offset);
        }
        // Case 2: Dynamic memory where `end_off <= mem_min_bytes` and `offset < 16 MiB`.
        if access_bytes >= 1 && end_off <= self.layout.mem_min_bytes && offset < (1u64 << 24) {
            if end_off < 4096 {
                self.asm.sub_imm(true, SGP3, MEM_LEN_REG, end_off as u16);
            } else {
                self.asm.mov_imm64(SGP3, end_off);
                self.asm.sub_r(true, SGP3, MEM_LEN_REG, SGP3);
            }
            self.asm.cmp_r(true, SGP2, SGP3);
            self.asm.b_cond(Cond::Hi, oob);
            self.asm.csel(true, SGP2, SGP2, Reg::XZR, Cond::Ls);
            self.asm.csdb();
            return (SGP2, offset);
        }
        // Case 3: Dynamic memory with `mem_min_bytes >= access_bytes` (large offset):
        // check & clamp the full effective byte offset `eff = zext(addr) + offset` to `0`.
        if (1..4096).contains(&access_bytes) && self.layout.mem_min_bytes >= access_bytes {
            if offset != 0 {
                if self.layout.memory64 || offset > u32::MAX as u64 {
                    self.asm.mov_imm64(SGP3, offset);
                    self.asm.adds_r(true, SGP2, SGP2, SGP3);
                    self.asm.b_cond(Cond::Hs, oob);
                    self.asm.csel(true, SGP2, SGP2, Reg::XZR, Cond::Lo);
                    self.asm.csdb();
                } else if offset < 4096 {
                    self.asm.add_imm(true, SGP2, SGP2, offset as u16);
                } else {
                    self.asm.mov_imm64(SGP3, offset);
                    self.asm.add_r(true, SGP2, SGP2, SGP3);
                }
            }
            self.asm
                .sub_imm(true, SGP3, MEM_LEN_REG, access_bytes as u16);
            self.asm.cmp_r(true, SGP2, SGP3);
            self.asm.b_cond(Cond::Hi, oob);
            self.asm.csel(true, SGP2, SGP2, Reg::XZR, Cond::Ls);
            self.asm.csdb();
            return (SGP2, 0);
        }
        // Case 4: `min_pages == 0` — fall back to `dsb nsh; isb`.
        self.emit_bounds_check(addr, end_off);
        (addr, offset)
    }

    /// Checks bounds for an extra-memory (`mem >= 1`) access and computes the effective host pointer
    /// into `SGP2`, using branchless `csel + csdb` clamping under `spectre_mitigations` when
    /// `mem_min_bytes >= access_bytes`.
    pub(super) fn emit_extra_mem_ptr(
        &mut self,
        mem: u32,
        addr: Val,
        offset: u64,
        access_bytes: u64,
    ) {
        let is64 = self.layout.mem_is64(mem);
        let ar = self.gp_read(addr, SGP1);
        if is64 {
            if ar != SGP1 {
                self.asm.mov_r(true, SGP1, ar);
            }
        } else {
            self.asm.uxtw(SGP1, ar);
        }
        let oob = self.trap_label(TRAP_OOB);
        if self.layout.is_store {
            if offset != 0 {
                if offset < 4096 && !is64 {
                    self.asm.add_imm(true, SGP1, SGP1, offset as u16);
                } else {
                    self.asm.mov_imm64(SGP3, offset);
                    self.asm.adds_r(true, SGP1, SGP1, SGP3);
                    if is64 || offset > u32::MAX as u64 {
                        self.asm.b_cond(Cond::Hs, oob);
                    }
                }
            }
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP3),
                None,
                CTX_REG,
                OFF_STORE_MEM_DESCS,
                SGP2,
            );
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP3),
                None,
                SGP3,
                (mem as i32) * 8,
                SGP2,
            );
            self.asm.mov_imm64(SGP2, access_bytes);
            self.asm.adds_r(true, SGP2, SGP1, SGP2);
            if is64 || offset.saturating_add(access_bytes) > u32::MAX as u64 {
                self.asm.b_cond(Cond::Hs, oob);
            }
            // Compare end (SGP2) against desc->len ([SGP3 + 8]).
            self.asm.ldr_uimm(true, SGP3, SGP3, 8);
            self.asm.cmp_r(true, SGP2, SGP3);
            self.asm.b_cond(Cond::Hi, oob);
            self.emit_speculation_barrier();
            // Reload desc->base ([ [CTX_REG + OFF_STORE_MEM_DESCS][mem] + 0 ]) and add SGP1.
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP3),
                None,
                CTX_REG,
                OFF_STORE_MEM_DESCS,
                SGP2,
            );
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP3),
                None,
                SGP3,
                (mem as i32) * 8,
                SGP2,
            );
            self.asm.ldr_uimm(true, SGP2, SGP3, 0);
            self.asm.add_r(true, SGP2, SGP2, SGP1);
            return;
        }
        if self.alloc.cached_host_ro == Some(mem) {
            // Host views are memory32. Reject an unrepresentable static range before
            // computing the last byte, so neither the sum nor the host address wraps.
            let Some(last) = offset
                .checked_add(access_bytes - 1)
                .filter(|&v| v <= u64::from(u32::MAX))
            else {
                self.asm.b(oob);
                return;
            };
            self.asm.mov_imm64(SGP3, last);
            self.asm.add_r(true, SGP3, SGP1, SGP3);
            self.asm.cmp_r(true, SGP3, Reg::X23);
            self.asm.b_cond(Cond::Hs, oob);
            self.emit_speculation_barrier();
            self.asm.add_r(true, SGP2, Reg::X22, SGP1);
            if offset != 0 {
                self.asm.mov_imm64(SGP3, offset);
                self.asm.add_r(true, SGP2, SGP2, SGP3);
            }
            return;
        }
        let desc_off = self.layout.mem_desc_off(mem);
        if offset == 0 && access_bytes == 1 {
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP2),
                None,
                CTX_REG,
                desc_off + 8,
                SGP3,
            );
            self.asm.cmp_r(true, SGP1, SGP2);
            self.asm.b_cond(Cond::Hs, oob);
            self.emit_speculation_barrier();
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP2),
                None,
                CTX_REG,
                desc_off,
                SGP3,
            );
            self.asm.add_r(true, SGP2, SGP2, SGP1);
            return;
        }
        if self.layout.spectre_mitigations
            && (1..4096).contains(&access_bytes)
            && self.layout.mem_min_bytes_idx(mem) >= access_bytes
        {
            if offset != 0 {
                if is64 || offset > u32::MAX as u64 {
                    self.asm.mov_imm64(SGP3, offset);
                    self.asm.adds_r(true, SGP1, SGP1, SGP3);
                    self.asm.b_cond(Cond::Hs, oob);
                    self.asm.csel(true, SGP1, SGP1, Reg::XZR, Cond::Lo);
                    self.asm.csdb();
                } else if offset < 4096 {
                    self.asm.add_imm(true, SGP1, SGP1, offset as u16);
                } else {
                    self.asm.mov_imm64(SGP3, offset);
                    self.asm.add_r(true, SGP1, SGP1, SGP3);
                }
            }
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP2),
                None,
                CTX_REG,
                desc_off + 8,
                SGP3,
            );
            self.asm.sub_imm(true, SGP2, SGP2, access_bytes as u16);
            self.asm.cmp_r(true, SGP1, SGP2);
            self.asm.b_cond(Cond::Hi, oob);
            self.asm.csel(true, SGP1, SGP1, Reg::XZR, Cond::Ls);
            self.asm.csdb();
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP2),
                None,
                CTX_REG,
                desc_off,
                SGP3,
            );
            self.asm.add_r(true, SGP2, SGP2, SGP1);
            return;
        }
        emit_load_off(
            &mut self.asm,
            Ty::I64,
            Some(SGP2),
            None,
            CTX_REG,
            desc_off + 8,
            SGP3,
        );
        self.asm
            .mov_imm64(SGP3, offset.saturating_add(access_bytes));
        self.asm.adds_r(true, SGP3, SGP1, SGP3);
        self.asm.b_cond(Cond::Hs, oob);
        self.asm.cmp_r(true, SGP3, SGP2);
        self.asm.b_cond(Cond::Hi, oob);
        self.emit_speculation_barrier();
        emit_load_off(
            &mut self.asm,
            Ty::I64,
            Some(SGP2),
            None,
            CTX_REG,
            desc_off,
            SGP3,
        );
        self.asm.add_r(true, SGP2, SGP2, SGP1);
        if offset != 0 {
            self.asm.mov_imm64(SGP3, offset);
            self.asm.add_r(true, SGP2, SGP2, SGP3);
        }
    }

    fn emit_bounds_check(&mut self, addr: Reg, end_off: u64) {
        self.emit_bounds_check_maybe_barrier(addr, end_off, true);
    }

    fn emit_bounds_check_maybe_barrier(&mut self, addr: Reg, end_off: u64, with_barrier: bool) {
        let oob = self.trap_label(TRAP_OOB);
        if !self.layout.memory64 {
            // Zero-extend 32-bit guest address into 64-bit SGP2.
            self.asm.uxtw(SGP2, addr);
        } else {
            self.asm.mov_r(true, SGP2, addr);
        }
        if let Some(cap) = self.layout.fixed_mem_bytes {
            if end_off > cap {
                self.asm.b(oob);
                return;
            }
            let max_addr = cap - end_off;
            if max_addr < 4096 {
                self.asm.cmp_imm(true, SGP2, max_addr as u16);
            } else {
                self.asm.mov_imm64(SGP3, max_addr);
                self.asm.cmp_r(true, SGP2, SGP3);
            }
            self.asm.b_cond(Cond::Hi, oob);
            if with_barrier {
                self.emit_speculation_barrier();
            }
            return;
        }
        if end_off == 0 {
            self.asm.cmp_r(true, SGP2, MEM_LEN_REG);
            if self.layout.is_store && self.module.memory_shared {
                let lbl_ok = self.asm.new_label();
                self.asm.b_cond(Cond::Ls, lbl_ok);
                self.asm
                    .ldr_uimm(true, MEM_LEN_REG, CTX_REG, OFF_MEM_RESERVE_BYTES as u32);
                self.asm.ldr_uimm(true, MEM_LEN_REG, MEM_LEN_REG, 8);
                self.asm.cmp_r(true, SGP2, MEM_LEN_REG);
                self.asm.b_cond(Cond::Hi, oob);
                self.asm.bind(lbl_ok);
            } else {
                self.asm.b_cond(Cond::Hi, oob);
            }
            if with_barrier {
                self.emit_speculation_barrier();
            }
            return;
        }
        if self.layout.memory64 {
            // Fast 1-branch wrap-proof check when `mem_min_bytes >= end_off` (so `MEM_LEN_REG - end_off`
            // cannot underflow, because linear memory never shrinks): `addr <=u (MEM_LEN_REG - end_off)`!
            if !self.module.memory_shared && end_off <= self.layout.mem_min_bytes {
                if end_off < 4096 {
                    self.asm.sub_imm(true, SGP3, MEM_LEN_REG, end_off as u16);
                } else {
                    self.asm.mov_imm64(SGP3, end_off);
                    self.asm.sub_r(true, SGP3, MEM_LEN_REG, SGP3);
                }
                self.asm.cmp_r(true, SGP2, SGP3);
                self.asm.b_cond(Cond::Hi, oob);
                if with_barrier {
                    self.emit_speculation_barrier();
                }
                return;
            }
            self.asm.mov_imm64(SGP3, end_off);
            self.asm.adds_r(true, SGP2, SGP2, SGP3);
            self.asm.b_cond(Cond::Hs, oob); // carry set => 64-bit unsigned overflow!
            self.asm.cmp_r(true, SGP2, MEM_LEN_REG);
            if self.layout.is_store && self.module.memory_shared {
                let lbl_ok = self.asm.new_label();
                self.asm.b_cond(Cond::Ls, lbl_ok);
                self.asm
                    .ldr_uimm(true, MEM_LEN_REG, CTX_REG, OFF_MEM_RESERVE_BYTES as u32);
                self.asm.ldr_uimm(true, MEM_LEN_REG, MEM_LEN_REG, 8);
                self.asm.cmp_r(true, SGP2, MEM_LEN_REG);
                self.asm.b_cond(Cond::Hi, oob);
                self.asm.bind(lbl_ok);
            } else {
                self.asm.b_cond(Cond::Hi, oob);
            }
            if with_barrier {
                self.emit_speculation_barrier();
            }
            return;
        }
        if end_off < 4096 {
            self.asm.add_imm(true, SGP2, SGP2, end_off as u16);
        } else {
            self.asm.mov_imm64(SGP3, end_off);
            self.asm.add_r(true, SGP2, SGP2, SGP3);
        }
        self.asm.cmp_r(true, SGP2, MEM_LEN_REG);
        if self.layout.is_store && self.module.memory_shared {
            let lbl_ok = self.asm.new_label();
            self.asm.b_cond(Cond::Ls, lbl_ok);
            self.asm
                .ldr_uimm(true, MEM_LEN_REG, CTX_REG, OFF_MEM_RESERVE_BYTES as u32);
            self.asm.ldr_uimm(true, MEM_LEN_REG, MEM_LEN_REG, 8);
            self.asm.cmp_r(true, SGP2, MEM_LEN_REG);
            self.asm.b_cond(Cond::Hi, oob);
            self.asm.bind(lbl_ok);
        } else {
            self.asm.b_cond(Cond::Hi, oob);
        }
        if with_barrier {
            self.emit_speculation_barrier();
        }
    }

    /// Computes effective host address `MEM_BASE_REG + zext(addr) + offset` into `SGP3`
    /// using extended-register `add xd, x27, wm, uxtw` (saves 1 instruction on every `memory32` access).
    fn compute_mem_ptr(&mut self, addr: Reg, offset: u64) -> Reg {
        if !self.layout.memory64 {
            self.asm.add_ext_uxtw(SGP3, MEM_BASE_REG, addr);
        } else {
            self.asm.add_r(true, SGP3, MEM_BASE_REG, addr);
        }
        if offset > 0 {
            if offset < 4096 {
                self.asm.add_imm(true, SGP3, SGP3, offset as u16);
            } else if offset < (1 << 24) {
                self.asm
                    .add_imm_lsl12(true, SGP3, SGP3, (offset >> 12) as u16);
                let lo = (offset & 0xfff) as u16;
                if lo != 0 {
                    self.asm.add_imm(true, SGP3, SGP3, lo);
                }
            } else {
                self.asm.mov_imm64(SGP2, offset);
                self.asm.add_r(true, SGP3, SGP3, SGP2);
            }
        }
        SGP3
    }

    /// Computes `(base_reg, uimm_off)` for an access of `access_bytes` (`1|2|4|8|16`) when `offset > 0`,
    /// folding naturally aligned small `offset` directly into the AArch64 `[base, #uimm]` load/store.
    fn compute_mem_base_uimm(&mut self, addr: Reg, offset: u64, access_bytes: u64) -> (Reg, u32) {
        let align_mask = access_bytes - 1;
        let max_uimm = 4095 * access_bytes;
        if offset > 0 && (offset & align_mask) == 0 && offset <= max_uimm {
            if !self.layout.memory64 {
                self.asm.add_ext_uxtw(SGP3, MEM_BASE_REG, addr);
            } else {
                self.asm.add_r(true, SGP3, MEM_BASE_REG, addr);
            }
            (SGP3, offset as u32)
        } else {
            (self.compute_mem_ptr(addr, offset), 0)
        }
    }

    /// Computes `(base_reg, uimm_off)` for a scaled Wasm32 access `MEM_BASE_REG + zext(addr) * scale + offset`.
    fn compute_scaled_mem_base_uimm(
        &mut self,
        addr_val: Val,
        ar: Reg,
        scale: u8,
        offset: u64,
        access_bytes: u64,
    ) -> (Reg, u32) {
        let shift = scale.trailing_zeros() as u8;
        let ar_z = if self.is_upper32_zero(addr_val) {
            ar
        } else {
            self.asm.mov_r(false, SGP2, ar);
            SGP2
        };
        self.asm.add_r_lsl(true, SGP3, MEM_BASE_REG, ar_z, shift);
        if offset == 0 {
            return (SGP3, 0);
        }
        let align_mask = access_bytes - 1;
        let max_uimm = 4095 * access_bytes;
        if (offset & align_mask) == 0 && offset <= max_uimm {
            return (SGP3, offset as u32);
        }
        if offset < 4096 {
            self.asm.add_imm(true, SGP3, SGP3, offset as u16);
        } else if offset < (1 << 24) {
            self.asm
                .add_imm_lsl12(true, SGP3, SGP3, (offset >> 12) as u16);
            let lo = (offset & 0xfff) as u16;
            if lo != 0 {
                self.asm.add_imm(true, SGP3, SGP3, lo);
            }
        } else {
            self.asm.mov_imm64(SGP2, offset);
            self.asm.add_r(true, SGP3, SGP3, SGP2);
        }
        (SGP3, 0)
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
                if self.layout.pinned_global == Some(g) && !ty.is_fp() {
                    self.gp_commit(r, PINNED_GLOB_REG);
                } else {
                    let off = self.layout.global_offs[g as usize];
                    let (base, eff_off) = if self.layout.is_store
                        && g < self.layout.imported_global_count
                    {
                        emit_load_off(&mut self.asm, Ty::I64, Some(SGP2), None, CTX_REG, off, SGP3);
                        (SGP2, 0)
                    } else {
                        (CTX_REG, off)
                    };
                    if ty.is_fp() {
                        let d = self.fp_write_reg(r);
                        emit_load_off(&mut self.asm, ty, None, Some(d), base, eff_off, SGP3);
                        self.fp_commit(r, d);
                    } else {
                        let d = self.gp_write_reg(r);
                        emit_load_off(&mut self.asm, ty, Some(d), None, base, eff_off, SGP3);
                        self.gp_commit(r, d);
                    }
                }
            }
            Op::GlobalSet(g, v) => {
                let ty = self.ty(v);
                if self.layout.pinned_global == Some(g) && !ty.is_fp() {
                    let vr = self.gp_read(v, PINNED_GLOB_REG);
                    if vr != PINNED_GLOB_REG {
                        self.asm.mov_r(ty == Ty::I64, PINNED_GLOB_REG, vr);
                    }
                } else {
                    let off = self.layout.global_offs[g as usize];
                    let (base, eff_off) = if self.layout.is_store
                        && g < self.layout.imported_global_count
                    {
                        emit_load_off(&mut self.asm, Ty::I64, Some(SGP2), None, CTX_REG, off, SGP3);
                        (SGP2, 0)
                    } else {
                        (CTX_REG, off)
                    };
                    if ty.is_fp() {
                        let vr = self.fp_read(v, SFP1);
                        emit_store_off(&mut self.asm, ty, None, Some(vr), base, eff_off, SGP3);
                    } else {
                        let vr = self.gp_read(v, SGP1);
                        emit_store_off(&mut self.asm, ty, Some(vr), None, base, eff_off, SGP3);
                    }
                }
            }
            Op::TableGet { table, idx } => {
                let r = res.unwrap();
                let t64 = self.layout.table_is_64(table);
                let ir = self.gp_read(idx, SGP1);
                let toob = self.trap_label(TRAP_TABLE_OOB);
                if self.layout.is_store {
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP3),
                        None,
                        CTX_REG,
                        OFF_STORE_TABLE_DESCS,
                        SGP2,
                    );
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP3),
                        None,
                        SGP3,
                        (table as i32) * 8,
                        SGP2,
                    );
                    self.asm.ldr_uimm(false, SGP2, SGP3, 8);
                    self.asm.cmp_r(t64, ir, SGP2);
                    self.asm.b_cond(Cond::Hs, toob);
                    self.emit_speculation_barrier();
                    self.asm.ldr_uimm(true, SGP3, SGP3, 0);
                    let d = self.gp_write_reg(r);
                    self.asm.ldr_reg_scaled(true, d, SGP3, ir, true);
                    self.gp_commit(r, d);
                } else if let Some(&(off, len)) = self.layout.extern_tables.get(&table) {
                    if len == 0 {
                        self.asm.b(toob);
                        return Ok(());
                    }
                    self.asm.mov_imm32(SGP2, len);
                    self.asm.cmp_r(t64, ir, SGP2);
                    self.asm.b_cond(Cond::Hs, toob);
                    let eff_ir = if self.layout.spectre_mitigations {
                        self.asm.csel(t64, SGP1, ir, Reg::XZR, Cond::Lo);
                        self.asm.csdb();
                        SGP1
                    } else {
                        ir
                    };
                    self.asm.add_i32_checked(true, SGP3, CTX_REG, off, SGP2);
                    let d = self.gp_write_reg(r);
                    self.asm.ldr_reg_scaled(true, d, SGP3, eff_ir, true);
                    self.gp_commit(r, d);
                } else {
                    let (desc_off, min_len, _) = self.layout.dyn_tables[&table];
                    emit_load_off(
                        &mut self.asm,
                        Ty::I32,
                        Some(SGP2),
                        None,
                        CTX_REG,
                        desc_off + 8,
                        SGP3,
                    );
                    self.asm.cmp_r(t64, ir, SGP2);
                    self.asm.b_cond(Cond::Hs, toob);
                    let eff_ir = if self.layout.spectre_mitigations && min_len >= 1 {
                        self.asm.csel(t64, SGP1, ir, Reg::XZR, Cond::Lo);
                        self.asm.csdb();
                        SGP1
                    } else {
                        self.emit_speculation_barrier();
                        ir
                    };
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP3),
                        None,
                        CTX_REG,
                        desc_off,
                        SGP2,
                    );
                    let d = self.gp_write_reg(r);
                    self.asm.ldr_reg_scaled(true, d, SGP3, eff_ir, true);
                    self.gp_commit(r, d);
                }
            }
            Op::TableSet { table, idx, val } => {
                let t64 = self.layout.table_is_64(table);
                let ir = self.gp_read(idx, SGP1);
                let toob = self.trap_label(TRAP_TABLE_OOB);
                if self.layout.is_store {
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP3),
                        None,
                        CTX_REG,
                        OFF_STORE_TABLE_DESCS,
                        SGP2,
                    );
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP3),
                        None,
                        SGP3,
                        (table as i32) * 8,
                        SGP2,
                    );
                    self.asm.ldr_uimm(false, SGP2, SGP3, 8);
                    self.asm.cmp_r(t64, ir, SGP2);
                    self.asm.b_cond(Cond::Hs, toob);
                    self.emit_speculation_barrier();
                    self.asm.uxtw(SGP2, ir);
                    self.asm.lsl_imm(true, SGP2, SGP2, 3);
                    self.asm.ldr_uimm(true, SGP3, SGP3, 0);
                    self.asm.add_r(true, SGP2, SGP3, SGP2);
                    let vr = self.gp_read(val, SGP1);
                    self.asm.str_uimm(true, vr, SGP2, 0);
                } else if let Some(&(off, len)) = self.layout.extern_tables.get(&table) {
                    if len == 0 {
                        self.asm.b(toob);
                        return Ok(());
                    }
                    self.asm.mov_imm32(SGP2, len);
                    self.asm.cmp_r(t64, ir, SGP2);
                    self.asm.b_cond(Cond::Hs, toob);
                    if self.layout.spectre_mitigations {
                        self.asm.csel(t64, SGP2, ir, Reg::XZR, Cond::Lo);
                        self.asm.csdb();
                        let vr = self.gp_read(val, SGP1);
                        self.asm.add_i32_checked(true, SGP3, CTX_REG, off, SGP3);
                        self.asm.str_reg_scaled(true, vr, SGP3, SGP2, true);
                    } else {
                        let vr = self.gp_read(val, SGP1);
                        let idx_r = if self.loc(idx) != A64Loc::Gp(ir) {
                            self.asm.mov_r(true, SGP2, vr);
                            let ii = self.gp_read(idx, SGP1);
                            (ii, SGP2)
                        } else {
                            (ir, vr)
                        };
                        self.asm.add_i32_checked(true, SGP3, CTX_REG, off, SGP3);
                        self.asm.str_reg_scaled(true, idx_r.1, SGP3, idx_r.0, true);
                    }
                } else {
                    let (desc_off, min_len, _) = self.layout.dyn_tables[&table];
                    emit_load_off(
                        &mut self.asm,
                        Ty::I32,
                        Some(SGP2),
                        None,
                        CTX_REG,
                        desc_off + 8,
                        SGP3,
                    );
                    self.asm.cmp_r(t64, ir, SGP2);
                    self.asm.b_cond(Cond::Hs, toob);
                    let eff_ir = if self.layout.spectre_mitigations && min_len >= 1 {
                        self.asm.csel(t64, SGP1, ir, Reg::XZR, Cond::Lo);
                        self.asm.csdb();
                        SGP1
                    } else {
                        self.emit_speculation_barrier();
                        ir
                    };
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP3),
                        None,
                        CTX_REG,
                        desc_off,
                        SGP2,
                    );
                    self.asm.uxtw(SGP2, eff_ir);
                    self.asm.lsl_imm(true, SGP2, SGP2, 3);
                    self.asm.add_r(true, SGP2, SGP3, SGP2);
                    let vr = self.gp_read(val, SGP1);
                    self.asm.str_uimm(true, vr, SGP2, 0);
                }
            }
            Op::BoundsCheck {
                addr,
                end_off,
                for_bulk,
            } => {
                if !for_bulk
                    && self.layout.use_guard_pages
                    && !self.layout.memory64
                    && bounds_check_guard_covered
                {
                    return Ok(());
                }
                let ar = self.gp_read(addr, SGP1);
                self.emit_bounds_check_maybe_barrier(ar, end_off, for_bulk);
            }
            Op::Load {
                kind,
                addr,
                offset,
                checked,
            } => {
                let r = res.unwrap();
                let ar = self.gp_read(addr, SGP1);
                let guard_ok =
                    self.layout.use_guard_pages && !self.layout.memory64 && offset < (1u64 << 32);
                let (ar, eff_off) = if self.layout.spectre_mitigations || (!checked && !guard_ok) {
                    self.emit_bounds_check_for_access(ar, offset, kind.bytes())
                } else {
                    (ar, offset)
                };
                let uxtw = !self.layout.memory64 && eff_off == offset;
                if eff_off == 0 {
                    // Single-instruction register-indexed addressing `[MEM_BASE_REG, addr, UXTW/LSL #0]`!
                    match kind {
                        LoadKind::I32 => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldr_reg(false, d, MEM_BASE_REG, ar, uxtw);
                            self.gp_commit(r, d);
                        }
                        LoadKind::I64 => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldr_reg(true, d, MEM_BASE_REG, ar, uxtw);
                            self.gp_commit(r, d);
                        }
                        LoadKind::F32 => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_s_reg(d, MEM_BASE_REG, ar, uxtw);
                            self.fp_commit(r, d);
                        }
                        LoadKind::F64 => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_d_reg(d, MEM_BASE_REG, ar, uxtw);
                            self.fp_commit(r, d);
                        }
                        LoadKind::I32Load8S => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldrsb_reg(false, d, MEM_BASE_REG, ar, uxtw);
                            self.gp_commit(r, d);
                        }
                        LoadKind::I32Load8U | LoadKind::I64Load8U => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldrb_reg(d, MEM_BASE_REG, ar, uxtw);
                            self.gp_commit(r, d);
                        }
                        LoadKind::I32Load16S => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldrsh_reg(false, d, MEM_BASE_REG, ar, uxtw);
                            self.gp_commit(r, d);
                        }
                        LoadKind::I32Load16U | LoadKind::I64Load16U => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldrh_reg(d, MEM_BASE_REG, ar, uxtw);
                            self.gp_commit(r, d);
                        }
                        LoadKind::I64Load8S => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldrsb_reg(true, d, MEM_BASE_REG, ar, uxtw);
                            self.gp_commit(r, d);
                        }
                        LoadKind::I64Load16S => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldrsh_reg(true, d, MEM_BASE_REG, ar, uxtw);
                            self.gp_commit(r, d);
                        }
                        LoadKind::I64Load32S => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldrsw_reg(d, MEM_BASE_REG, ar, uxtw);
                            self.gp_commit(r, d);
                        }
                        LoadKind::I64Load32U => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldr_reg(false, d, MEM_BASE_REG, ar, uxtw);
                            self.gp_commit(r, d);
                        }
                        LoadKind::V128 => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_q_reg(d, MEM_BASE_REG, ar, uxtw);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load8x8S => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_d_reg(d, MEM_BASE_REG, ar, uxtw);
                            self.asm.xtl_128(false, false, 0, d, d);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load8x8U => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_d_reg(d, MEM_BASE_REG, ar, uxtw);
                            self.asm.xtl_128(true, false, 0, d, d);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load16x4S => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_d_reg(d, MEM_BASE_REG, ar, uxtw);
                            self.asm.xtl_128(false, false, 1, d, d);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load16x4U => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_d_reg(d, MEM_BASE_REG, ar, uxtw);
                            self.asm.xtl_128(true, false, 1, d, d);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load32x2S => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_d_reg(d, MEM_BASE_REG, ar, uxtw);
                            self.asm.xtl_128(false, false, 2, d, d);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load32x2U => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_d_reg(d, MEM_BASE_REG, ar, uxtw);
                            self.asm.xtl_128(true, false, 2, d, d);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load8Splat => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldrb_reg(SGP1, MEM_BASE_REG, ar, uxtw);
                            self.asm.dup_gp_128(0, d, SGP1);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load16Splat => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldrh_reg(SGP1, MEM_BASE_REG, ar, uxtw);
                            self.asm.dup_gp_128(1, d, SGP1);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load32Splat => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_reg(false, SGP1, MEM_BASE_REG, ar, uxtw);
                            self.asm.dup_gp_128(2, d, SGP1);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load64Splat => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_reg(true, SGP1, MEM_BASE_REG, ar, uxtw);
                            self.asm.dup_gp_128(3, d, SGP1);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load32Zero => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_s_reg(d, MEM_BASE_REG, ar, uxtw);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load64Zero => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_d_reg(d, MEM_BASE_REG, ar, uxtw);
                            self.fp_commit(r, d);
                        }
                    }
                } else {
                    let (ptr, uimm) = self.compute_mem_base_uimm(ar, eff_off, kind.bytes());
                    match kind {
                        LoadKind::I32 => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldr_uimm(false, d, ptr, uimm);
                            self.gp_commit(r, d);
                        }
                        LoadKind::I64 => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldr_uimm(true, d, ptr, uimm);
                            self.gp_commit(r, d);
                        }
                        LoadKind::F32 => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_s_uimm(d, ptr, uimm);
                            self.fp_commit(r, d);
                        }
                        LoadKind::F64 => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_d_uimm(d, ptr, uimm);
                            self.fp_commit(r, d);
                        }
                        LoadKind::I32Load8S => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldrsb_uimm(false, d, ptr, uimm);
                            self.gp_commit(r, d);
                        }
                        LoadKind::I32Load8U | LoadKind::I64Load8U => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldrb_uimm(d, ptr, uimm);
                            self.gp_commit(r, d);
                        }
                        LoadKind::I32Load16S => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldrsh_uimm(false, d, ptr, uimm);
                            self.gp_commit(r, d);
                        }
                        LoadKind::I32Load16U | LoadKind::I64Load16U => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldrh_uimm(d, ptr, uimm);
                            self.gp_commit(r, d);
                        }
                        LoadKind::I64Load8S => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldrsb_uimm(true, d, ptr, uimm);
                            self.gp_commit(r, d);
                        }
                        LoadKind::I64Load16S => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldrsh_uimm(true, d, ptr, uimm);
                            self.gp_commit(r, d);
                        }
                        LoadKind::I64Load32S => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldrsw_uimm(d, ptr, uimm);
                            self.gp_commit(r, d);
                        }
                        LoadKind::I64Load32U => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldr_uimm(false, d, ptr, uimm);
                            self.gp_commit(r, d);
                        }
                        LoadKind::V128 => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_q_uimm(d, ptr, uimm);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load8x8S => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_d_uimm(d, ptr, uimm);
                            self.asm.xtl_128(false, false, 0, d, d);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load8x8U => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_d_uimm(d, ptr, uimm);
                            self.asm.xtl_128(true, false, 0, d, d);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load16x4S => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_d_uimm(d, ptr, uimm);
                            self.asm.xtl_128(false, false, 1, d, d);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load16x4U => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_d_uimm(d, ptr, uimm);
                            self.asm.xtl_128(true, false, 1, d, d);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load32x2S => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_d_uimm(d, ptr, uimm);
                            self.asm.xtl_128(false, false, 2, d, d);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load32x2U => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_d_uimm(d, ptr, uimm);
                            self.asm.xtl_128(true, false, 2, d, d);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load8Splat => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldrb_uimm(SGP1, ptr, uimm);
                            self.asm.dup_gp_128(0, d, SGP1);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load16Splat => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldrh_uimm(SGP1, ptr, uimm);
                            self.asm.dup_gp_128(1, d, SGP1);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load32Splat => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_uimm(false, SGP1, ptr, uimm);
                            self.asm.dup_gp_128(2, d, SGP1);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load64Splat => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_uimm(true, SGP1, ptr, uimm);
                            self.asm.dup_gp_128(3, d, SGP1);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load32Zero => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_s_uimm(d, ptr, uimm);
                            self.fp_commit(r, d);
                        }
                        LoadKind::V128Load64Zero => {
                            let d = self.fp_write_reg(r);
                            self.asm.ldr_d_uimm(d, ptr, uimm);
                            self.fp_commit(r, d);
                        }
                    }
                }
            }
            Op::LoadScaled {
                kind,
                addr,
                scale,
                offset,
            } => {
                let r = res.unwrap();
                let ar = self.gp_read(addr, SGP1);
                if offset == 0 && u64::from(scale) == kind.bytes() {
                    match kind {
                        LoadKind::I32 | LoadKind::I64Load32U => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldr_reg_scaled(false, d, MEM_BASE_REG, ar, true);
                            self.gp_commit(r, d);
                            return Ok(());
                        }
                        LoadKind::I64 => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldr_reg_scaled(true, d, MEM_BASE_REG, ar, true);
                            self.gp_commit(r, d);
                            return Ok(());
                        }
                        LoadKind::I64Load32S => {
                            let d = self.gp_write_reg(r);
                            self.asm.ldrsw_reg_scaled(d, MEM_BASE_REG, ar, true);
                            self.gp_commit(r, d);
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                let (ptr, uimm) =
                    self.compute_scaled_mem_base_uimm(addr, ar, scale, offset, kind.bytes());
                match kind {
                    LoadKind::I32 | LoadKind::I64Load32U => {
                        let d = self.gp_write_reg(r);
                        self.asm.ldr_uimm(false, d, ptr, uimm);
                        self.gp_commit(r, d);
                    }
                    LoadKind::I64 => {
                        let d = self.gp_write_reg(r);
                        self.asm.ldr_uimm(true, d, ptr, uimm);
                        self.gp_commit(r, d);
                    }
                    LoadKind::F32 => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_s_uimm(d, ptr, uimm);
                        self.fp_commit(r, d);
                    }
                    LoadKind::F64 => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_d_uimm(d, ptr, uimm);
                        self.fp_commit(r, d);
                    }
                    LoadKind::I32Load8S => {
                        let d = self.gp_write_reg(r);
                        self.asm.ldrsb_uimm(false, d, ptr, uimm);
                        self.gp_commit(r, d);
                    }
                    LoadKind::I32Load8U | LoadKind::I64Load8U => {
                        let d = self.gp_write_reg(r);
                        self.asm.ldrb_uimm(d, ptr, uimm);
                        self.gp_commit(r, d);
                    }
                    LoadKind::I32Load16S => {
                        let d = self.gp_write_reg(r);
                        self.asm.ldrsh_uimm(false, d, ptr, uimm);
                        self.gp_commit(r, d);
                    }
                    LoadKind::I32Load16U | LoadKind::I64Load16U => {
                        let d = self.gp_write_reg(r);
                        self.asm.ldrh_uimm(d, ptr, uimm);
                        self.gp_commit(r, d);
                    }
                    LoadKind::I64Load8S => {
                        let d = self.gp_write_reg(r);
                        self.asm.ldrsb_uimm(true, d, ptr, uimm);
                        self.gp_commit(r, d);
                    }
                    LoadKind::I64Load16S => {
                        let d = self.gp_write_reg(r);
                        self.asm.ldrsh_uimm(true, d, ptr, uimm);
                        self.gp_commit(r, d);
                    }
                    LoadKind::I64Load32S => {
                        let d = self.gp_write_reg(r);
                        self.asm.ldrsw_uimm(d, ptr, uimm);
                        self.gp_commit(r, d);
                    }
                    LoadKind::V128 => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_q_uimm(d, ptr, uimm);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load8x8S => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_d_uimm(d, ptr, uimm);
                        self.asm.xtl_128(false, false, 0, d, d);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load8x8U => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_d_uimm(d, ptr, uimm);
                        self.asm.xtl_128(true, false, 0, d, d);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load16x4S => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_d_uimm(d, ptr, uimm);
                        self.asm.xtl_128(false, false, 1, d, d);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load16x4U => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_d_uimm(d, ptr, uimm);
                        self.asm.xtl_128(true, false, 1, d, d);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load32x2S => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_d_uimm(d, ptr, uimm);
                        self.asm.xtl_128(false, false, 2, d, d);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load32x2U => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_d_uimm(d, ptr, uimm);
                        self.asm.xtl_128(true, false, 2, d, d);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load8Splat => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldrb_uimm(SGP1, ptr, uimm);
                        self.asm.dup_gp_128(0, d, SGP1);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load16Splat => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldrh_uimm(SGP1, ptr, uimm);
                        self.asm.dup_gp_128(1, d, SGP1);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load32Splat => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_uimm(false, SGP1, ptr, uimm);
                        self.asm.dup_gp_128(2, d, SGP1);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load64Splat => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_uimm(true, SGP1, ptr, uimm);
                        self.asm.dup_gp_128(3, d, SGP1);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load32Zero => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_s_uimm(d, ptr, uimm);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load64Zero => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_d_uimm(d, ptr, uimm);
                        self.fp_commit(r, d);
                    }
                }
            }
            Op::Store {
                kind,
                addr,
                val,
                offset,
                checked,
            } => {
                let ar = self.gp_read(addr, SGP1);
                let guard_ok =
                    self.layout.use_guard_pages && !self.layout.memory64 && offset < (1u64 << 32);
                let (ar, eff_off) = if self.layout.spectre_mitigations || (!checked && !guard_ok) {
                    self.emit_bounds_check_for_access(ar, offset, kind.bytes())
                } else {
                    (ar, offset)
                };
                let uxtw = !self.layout.memory64 && eff_off == offset;
                if eff_off == 0 {
                    // Preserve `ar` in `SGP2` if `addr` spilled into `SGP1` and `val` is also spilled GP.
                    let ar_safe = if ar == SGP1
                        && !matches!(kind, StoreKind::F32 | StoreKind::F64 | StoreKind::V128)
                    {
                        self.asm.mov_r(true, SGP2, ar);
                        SGP2
                    } else {
                        ar
                    };
                    match kind {
                        StoreKind::I8 => {
                            let vr = self.gp_read(val, SGP1);
                            self.asm.strb_reg(vr, MEM_BASE_REG, ar_safe, uxtw);
                        }
                        StoreKind::I16 => {
                            let vr = self.gp_read(val, SGP1);
                            self.asm.strh_reg(vr, MEM_BASE_REG, ar_safe, uxtw);
                        }
                        StoreKind::I32 => {
                            let vr = self.gp_read(val, SGP1);
                            self.asm.str_reg(false, vr, MEM_BASE_REG, ar_safe, uxtw);
                        }
                        StoreKind::I64 => {
                            let vr = self.gp_read(val, SGP1);
                            self.asm.str_reg(true, vr, MEM_BASE_REG, ar_safe, uxtw);
                        }
                        StoreKind::F32 => {
                            let vr = self.fp_read(val, SFP1);
                            self.asm.str_s_reg(vr, MEM_BASE_REG, ar_safe, uxtw);
                        }
                        StoreKind::F64 => {
                            let vr = self.fp_read(val, SFP1);
                            self.asm.str_d_reg(vr, MEM_BASE_REG, ar_safe, uxtw);
                        }
                        StoreKind::V128 => {
                            let vr = self.fp_read(val, SFP1);
                            self.asm.str_q_reg(vr, MEM_BASE_REG, ar_safe, uxtw);
                        }
                    }
                } else {
                    let (ptr, uimm) = self.compute_mem_base_uimm(ar, eff_off, kind.bytes());
                    // Preserve `ptr` in `SGP2` before `gp_read`/`fp_read`, since large spill
                    // offsets in `emit_load_off` clobber `SGP3`.
                    let ptr_safe = if ptr == SGP3 {
                        self.asm.mov_r(true, SGP2, ptr);
                        SGP2
                    } else {
                        ptr
                    };
                    match kind {
                        StoreKind::I8 => {
                            let vr = self.gp_read(val, SGP1);
                            self.asm.strb_uimm(vr, ptr_safe, uimm);
                        }
                        StoreKind::I16 => {
                            let vr = self.gp_read(val, SGP1);
                            self.asm.strh_uimm(vr, ptr_safe, uimm);
                        }
                        StoreKind::I32 => {
                            let vr = self.gp_read(val, SGP1);
                            self.asm.str_uimm(false, vr, ptr_safe, uimm);
                        }
                        StoreKind::I64 => {
                            let vr = self.gp_read(val, SGP1);
                            self.asm.str_uimm(true, vr, ptr_safe, uimm);
                        }
                        StoreKind::F32 => {
                            let vr = self.fp_read(val, SFP1);
                            self.asm.str_s_uimm(vr, ptr_safe, uimm);
                        }
                        StoreKind::F64 => {
                            let vr = self.fp_read(val, SFP1);
                            self.asm.str_d_uimm(vr, ptr_safe, uimm);
                        }
                        StoreKind::V128 => {
                            let vr = self.fp_read(val, SFP1);
                            self.asm.str_q_uimm(vr, ptr_safe, uimm);
                        }
                    }
                }
            }
            Op::StoreScaled {
                kind,
                addr,
                val,
                scale,
                offset,
            } => {
                let ar = self.gp_read(addr, SGP1);
                if offset == 0 && u64::from(scale) == kind.bytes() {
                    match kind {
                        StoreKind::I32 | StoreKind::I64 => {
                            let ar_safe = if ar == SGP1 {
                                self.asm.mov_r(true, SGP2, ar);
                                SGP2
                            } else {
                                ar
                            };
                            let vr = self.gp_read(val, SGP1);
                            self.asm.str_reg_scaled(
                                kind == StoreKind::I64,
                                vr,
                                MEM_BASE_REG,
                                ar_safe,
                                true,
                            );
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                let (ptr, uimm) =
                    self.compute_scaled_mem_base_uimm(addr, ar, scale, offset, kind.bytes());
                // Preserve `ptr` in `SGP2` before `gp_read`/`fp_read`, since large spill
                // offsets in `emit_load_off` clobber `SGP3`.
                let ptr_safe = if ptr == SGP3 {
                    self.asm.mov_r(true, SGP2, ptr);
                    SGP2
                } else {
                    ptr
                };
                match kind {
                    StoreKind::I8 => {
                        let vr = self.gp_read(val, SGP1);
                        self.asm.strb_uimm(vr, ptr_safe, uimm);
                    }
                    StoreKind::I16 => {
                        let vr = self.gp_read(val, SGP1);
                        self.asm.strh_uimm(vr, ptr_safe, uimm);
                    }
                    StoreKind::I32 => {
                        let vr = self.gp_read(val, SGP1);
                        self.asm.str_uimm(false, vr, ptr_safe, uimm);
                    }
                    StoreKind::I64 => {
                        let vr = self.gp_read(val, SGP1);
                        self.asm.str_uimm(true, vr, ptr_safe, uimm);
                    }
                    StoreKind::F32 => {
                        let vr = self.fp_read(val, SFP1);
                        self.asm.str_s_uimm(vr, ptr_safe, uimm);
                    }
                    StoreKind::F64 => {
                        let vr = self.fp_read(val, SFP1);
                        self.asm.str_d_uimm(vr, ptr_safe, uimm);
                    }
                    StoreKind::V128 => {
                        let vr = self.fp_read(val, SFP1);
                        self.asm.str_q_uimm(vr, ptr_safe, uimm);
                    }
                }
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
                let ar = self.gp_read(addr, SGP1);
                let guard_ok =
                    self.layout.use_guard_pages && !self.layout.memory64 && offset < (1u64 << 32);
                let (ar, eff_off) = if self.layout.spectre_mitigations || (!checked && !guard_ok) {
                    self.emit_bounds_check_for_access(ar, offset, u64::from(width))
                } else {
                    (ar, offset)
                };
                let (ptr, uimm) = self.compute_mem_base_uimm(ar, eff_off, u64::from(width));
                let sz = match width {
                    1 => {
                        self.asm.ldrb_uimm(SGP1, ptr, uimm);
                        0u8
                    }
                    2 => {
                        self.asm.ldrh_uimm(SGP1, ptr, uimm);
                        1u8
                    }
                    4 => {
                        self.asm.ldr_uimm(false, SGP1, ptr, uimm);
                        2u8
                    }
                    8 => {
                        self.asm.ldr_uimm(true, SGP1, ptr, uimm);
                        3u8
                    }
                    _ => return Err(format!("aarch64: invalid V128LoadLane width {width}")),
                };
                let vr = self.fp_read(vec, SFP1);
                let d = self.fp_write_reg(r);
                self.asm.mov_16b(d, vr);
                self.asm.ins_gp(sz, d, lane, SGP1);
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
                let ar = self.gp_read(addr, SGP1);
                let guard_ok =
                    self.layout.use_guard_pages && !self.layout.memory64 && offset < (1u64 << 32);
                let (ar, eff_off) = if self.layout.spectre_mitigations || (!checked && !guard_ok) {
                    self.emit_bounds_check_for_access(ar, offset, u64::from(width))
                } else {
                    (ar, offset)
                };
                let (ptr, uimm) = self.compute_mem_base_uimm(ar, eff_off, u64::from(width));
                // Preserve `ptr` in `SGP2` before `fp_read`, since large spill offsets clobber `SGP3`.
                let ptr_safe = if ptr == SGP3 {
                    self.asm.mov_r(true, SGP2, ptr);
                    SGP2
                } else {
                    ptr
                };
                let vr = self.fp_read(vec, SFP1);
                match width {
                    1 => {
                        self.asm.umov(0, SGP1, vr, lane);
                        self.asm.strb_uimm(SGP1, ptr_safe, uimm);
                    }
                    2 => {
                        self.asm.umov(1, SGP1, vr, lane);
                        self.asm.strh_uimm(SGP1, ptr_safe, uimm);
                    }
                    4 => {
                        self.asm.umov(2, SGP1, vr, lane);
                        self.asm.str_uimm(false, SGP1, ptr_safe, uimm);
                    }
                    8 => {
                        self.asm.umov(3, SGP1, vr, lane);
                        self.asm.str_uimm(true, SGP1, ptr_safe, uimm);
                    }
                    _ => return Err(format!("aarch64: invalid V128StoreLane width {width}")),
                }
            }
            Op::MemSize => {
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                let ps_log2 = self.layout.mem_page_size_log2;
                if let Some(cap) = self.layout.fixed_mem_bytes {
                    self.asm.mov_imm64(d, cap >> ps_log2);
                } else {
                    if self.layout.is_store {
                        self.asm
                            .ldr_uimm(true, MEM_LEN_REG, CTX_REG, OFF_MEM_RESERVE_BYTES as u32);
                        self.asm.ldr_uimm(true, MEM_LEN_REG, MEM_LEN_REG, 8);
                    }
                    if ps_log2 != 0 {
                        self.asm.lsr_imm(true, d, MEM_LEN_REG, ps_log2);
                    } else if self.layout.memory64 {
                        self.asm.mov_r(true, d, MEM_LEN_REG);
                    } else {
                        self.asm.uxtw(d, MEM_LEN_REG);
                    }
                }
                self.gp_commit(r, d);
            }
            Op::MemGrow(delta) => {
                let r = res.unwrap();
                let dr = self.gp_read(delta, Reg::X0);
                if self.layout.memory64 {
                    self.asm.mov_r(true, Reg::X0, dr);
                } else {
                    self.asm.uxtw(Reg::X0, dr);
                }
                self.asm.bl_reloc(A64RelocTarget::Helper(HELPER_MEM_GROW));
                self.gp_commit(r, Reg::X0);
            }
            Op::MemCopy { dst, src, len } => {
                let moves = [
                    (
                        MoveLoc::Gp(Reg::X0),
                        MoveLoc::from(self.loc(dst)),
                        self.ty(dst),
                    ),
                    (
                        MoveLoc::Gp(Reg::X1),
                        MoveLoc::from(self.loc(src)),
                        self.ty(src),
                    ),
                    (
                        MoveLoc::Gp(Reg::X2),
                        MoveLoc::from(self.loc(len)),
                        self.ty(len),
                    ),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if !self.layout.memory64 {
                    self.asm.uxtw(Reg::X0, Reg::X0);
                    self.asm.uxtw(Reg::X1, Reg::X1);
                    self.asm.uxtw(Reg::X2, Reg::X2);
                }
                self.asm.bl_reloc(A64RelocTarget::Helper(HELPER_MEM_COPY));
                let prop = self.trap_prop_lbl();
                self.asm.cbnz(false, SGP1, prop);
            }
            Op::MemFill { dst, val, len } => {
                let moves = [
                    (
                        MoveLoc::Gp(Reg::X0),
                        MoveLoc::from(self.loc(dst)),
                        self.ty(dst),
                    ),
                    (
                        MoveLoc::Gp(Reg::X1),
                        MoveLoc::from(self.loc(val)),
                        self.ty(val),
                    ),
                    (
                        MoveLoc::Gp(Reg::X2),
                        MoveLoc::from(self.loc(len)),
                        self.ty(len),
                    ),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if !self.layout.memory64 {
                    self.asm.uxtw(Reg::X0, Reg::X0);
                    self.asm.uxtw(Reg::X2, Reg::X2);
                }
                self.asm.bl_reloc(A64RelocTarget::Helper(HELPER_MEM_FILL));
                let prop = self.trap_prop_lbl();
                self.asm.cbnz(false, SGP1, prop);
            }
            Op::LoadMem {
                mem,
                kind,
                addr,
                offset,
                checked: _,
            } => {
                let r = res.unwrap();
                if self.alloc.cached_host_ro == Some(mem)
                    && offset == 0
                    && matches!(
                        kind,
                        LoadKind::I32Load8S
                            | LoadKind::I64Load8S
                            | LoadKind::I32Load8U
                            | LoadKind::I64Load8U
                    )
                {
                    let index = self.gp_read(addr, SGP1);
                    self.asm.uxtw(SGP1, index);
                    self.asm.cmp_r(true, SGP1, Reg::X23);
                    let oob = self.trap_label(TRAP_OOB);
                    self.asm.b_cond(Cond::Hs, oob);
                    self.emit_speculation_barrier();
                    let dst = self.gp_write_reg(r);
                    match kind {
                        LoadKind::I32Load8S | LoadKind::I64Load8S => self.asm.ldrsb_reg(
                            matches!(kind, LoadKind::I64Load8S),
                            dst,
                            Reg::X22,
                            SGP1,
                            false,
                        ),
                        _ => self.asm.ldrb_reg(dst, Reg::X22, SGP1, false),
                    }
                    self.gp_commit(r, dst);
                    return Ok(());
                }
                self.emit_extra_mem_ptr(mem, addr, offset, kind.bytes());
                let ptr = SGP2;
                let uimm = 0u32;
                match kind {
                    LoadKind::I32 => {
                        let d = self.gp_write_reg(r);
                        self.asm.ldr_uimm(false, d, ptr, uimm);
                        self.gp_commit(r, d);
                    }
                    LoadKind::I64 => {
                        let d = self.gp_write_reg(r);
                        self.asm.ldr_uimm(true, d, ptr, uimm);
                        self.gp_commit(r, d);
                    }
                    LoadKind::F32 => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_s_uimm(d, ptr, uimm);
                        self.fp_commit(r, d);
                    }
                    LoadKind::F64 => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_d_uimm(d, ptr, uimm);
                        self.fp_commit(r, d);
                    }
                    LoadKind::I32Load8S => {
                        let d = self.gp_write_reg(r);
                        self.asm.ldrsb_uimm(false, d, ptr, uimm);
                        self.gp_commit(r, d);
                    }
                    LoadKind::I32Load8U | LoadKind::I64Load8U => {
                        let d = self.gp_write_reg(r);
                        self.asm.ldrb_uimm(d, ptr, uimm);
                        self.gp_commit(r, d);
                    }
                    LoadKind::I32Load16S => {
                        let d = self.gp_write_reg(r);
                        self.asm.ldrsh_uimm(false, d, ptr, uimm);
                        self.gp_commit(r, d);
                    }
                    LoadKind::I32Load16U | LoadKind::I64Load16U => {
                        let d = self.gp_write_reg(r);
                        self.asm.ldrh_uimm(d, ptr, uimm);
                        self.gp_commit(r, d);
                    }
                    LoadKind::I64Load8S => {
                        let d = self.gp_write_reg(r);
                        self.asm.ldrsb_uimm(true, d, ptr, uimm);
                        self.gp_commit(r, d);
                    }
                    LoadKind::I64Load16S => {
                        let d = self.gp_write_reg(r);
                        self.asm.ldrsh_uimm(true, d, ptr, uimm);
                        self.gp_commit(r, d);
                    }
                    LoadKind::I64Load32S => {
                        let d = self.gp_write_reg(r);
                        self.asm.ldrsw_uimm(d, ptr, uimm);
                        self.gp_commit(r, d);
                    }
                    LoadKind::I64Load32U => {
                        let d = self.gp_write_reg(r);
                        self.asm.ldr_uimm(false, d, ptr, uimm);
                        self.gp_commit(r, d);
                    }
                    LoadKind::V128 => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_q_uimm(d, ptr, uimm);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load8x8S => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_d_uimm(d, ptr, uimm);
                        self.asm.xtl_128(false, false, 0, d, d);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load8x8U => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_d_uimm(d, ptr, uimm);
                        self.asm.xtl_128(true, false, 0, d, d);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load16x4S => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_d_uimm(d, ptr, uimm);
                        self.asm.xtl_128(false, false, 1, d, d);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load16x4U => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_d_uimm(d, ptr, uimm);
                        self.asm.xtl_128(true, false, 1, d, d);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load32x2S => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_d_uimm(d, ptr, uimm);
                        self.asm.xtl_128(false, false, 2, d, d);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load32x2U => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_d_uimm(d, ptr, uimm);
                        self.asm.xtl_128(true, false, 2, d, d);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load8Splat => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldrb_uimm(SGP1, ptr, uimm);
                        self.asm.dup_gp_128(0, d, SGP1);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load16Splat => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldrh_uimm(SGP1, ptr, uimm);
                        self.asm.dup_gp_128(1, d, SGP1);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load32Splat => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_uimm(false, SGP1, ptr, uimm);
                        self.asm.dup_gp_128(2, d, SGP1);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load64Splat => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_uimm(true, SGP1, ptr, uimm);
                        self.asm.dup_gp_128(3, d, SGP1);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load32Zero => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_s_uimm(d, ptr, uimm);
                        self.fp_commit(r, d);
                    }
                    LoadKind::V128Load64Zero => {
                        let d = self.fp_write_reg(r);
                        self.asm.ldr_d_uimm(d, ptr, uimm);
                        self.fp_commit(r, d);
                    }
                }
            }
            Op::StoreMem {
                mem,
                kind,
                addr,
                val,
                offset,
            } => {
                self.emit_extra_mem_ptr(mem, addr, offset, kind.bytes());
                match kind {
                    StoreKind::I8 => {
                        let vr = self.gp_read(val, SGP1);
                        self.asm.strb_uimm(vr, SGP2, 0);
                    }
                    StoreKind::I16 => {
                        let vr = self.gp_read(val, SGP1);
                        self.asm.strh_uimm(vr, SGP2, 0);
                    }
                    StoreKind::I32 => {
                        let vr = self.gp_read(val, SGP1);
                        self.asm.str_uimm(false, vr, SGP2, 0);
                    }
                    StoreKind::I64 => {
                        let vr = self.gp_read(val, SGP1);
                        self.asm.str_uimm(true, vr, SGP2, 0);
                    }
                    StoreKind::F32 => {
                        let vr = self.fp_read(val, SFP1);
                        self.asm.str_s_uimm(vr, SGP2, 0);
                    }
                    StoreKind::F64 => {
                        let vr = self.fp_read(val, SFP1);
                        self.asm.str_d_uimm(vr, SGP2, 0);
                    }
                    StoreKind::V128 => {
                        let vr = self.fp_read(val, SFP1);
                        self.asm.str_q_uimm(vr, SGP2, 0);
                    }
                }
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
                self.emit_extra_mem_ptr(mem, addr, offset, u64::from(width));
                let sz = match width {
                    1 => {
                        self.asm.ldrb_uimm(SGP1, SGP2, 0);
                        0u8
                    }
                    2 => {
                        self.asm.ldrh_uimm(SGP1, SGP2, 0);
                        1u8
                    }
                    4 => {
                        self.asm.ldr_uimm(false, SGP1, SGP2, 0);
                        2u8
                    }
                    8 => {
                        self.asm.ldr_uimm(true, SGP1, SGP2, 0);
                        3u8
                    }
                    _ => return Err(format!("aarch64: invalid V128LoadLaneMem width {width}")),
                };
                let vr = self.fp_read(vec, SFP1);
                let d = self.fp_write_reg(r);
                self.asm.mov_16b(d, vr);
                self.asm.ins_gp(sz, d, lane, SGP1);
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
                let vr = self.fp_read(vec, SFP1);
                match width {
                    1 => {
                        self.asm.umov(0, SGP1, vr, lane);
                        self.asm.strb_uimm(SGP1, SGP2, 0);
                    }
                    2 => {
                        self.asm.umov(1, SGP1, vr, lane);
                        self.asm.strh_uimm(SGP1, SGP2, 0);
                    }
                    4 => {
                        self.asm.umov(2, SGP1, vr, lane);
                        self.asm.str_uimm(false, SGP1, SGP2, 0);
                    }
                    8 => {
                        self.asm.umov(3, SGP1, vr, lane);
                        self.asm.str_uimm(true, SGP1, SGP2, 0);
                    }
                    _ => return Err(format!("aarch64: invalid V128StoreLaneMem width {width}")),
                }
            }
            Op::MemByteLen(mem) => {
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                if self.alloc.cached_host_ro == Some(mem) {
                    self.asm.mov_r(true, d, Reg::X23);
                } else if self.layout.is_store {
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        CTX_REG,
                        OFF_STORE_MEM_DESCS,
                        SGP3,
                    );
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        SGP1,
                        (mem as i32) * 8,
                        SGP3,
                    );
                    self.asm.ldr_uimm(true, d, SGP1, 8);
                } else {
                    let desc_off = self.layout.mem_desc_off(mem);
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(d),
                        None,
                        CTX_REG,
                        desc_off + 8,
                        SGP3,
                    );
                }
                self.gp_commit(r, d);
            }
            Op::MemSizeIdx(mem) => {
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                if self.layout.is_store {
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        CTX_REG,
                        OFF_STORE_MEM_DESCS,
                        SGP3,
                    );
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        SGP1,
                        (mem as i32) * 8,
                        SGP3,
                    );
                    self.asm.ldr_uimm(true, d, SGP1, 8);
                } else {
                    let desc_off = self.layout.mem_desc_off(mem);
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(d),
                        None,
                        CTX_REG,
                        desc_off + 8,
                        SGP3,
                    );
                }
                let ps_log2 = self.layout.mem_page_size_log2(mem);
                if ps_log2 != 0 {
                    self.asm.lsr_imm(true, d, d, ps_log2);
                } else if !self.layout.mem_is64(mem) {
                    self.asm.uxtw(d, d);
                }
                self.gp_commit(r, d);
            }
            Op::MemGrowIdx { mem, delta } => {
                let r = res.unwrap();
                let desc_off = self.layout.mem_desc_off(mem);
                let is64 = self.layout.mem_is64(mem);
                let ps_log2 = self.layout.mem_page_size_log2(mem);
                let dr = self.gp_read(delta, Reg::X0);
                if is64 {
                    self.asm.mov_r(true, Reg::X0, dr);
                } else {
                    self.asm.uxtw(Reg::X0, dr);
                }
                self.asm.mov_imm32(Reg::X1, desc_off as u32);
                if !self.layout.is_store {
                    self.asm.mov_imm32(Reg::X2, u32::from(ps_log2));
                }
                self.asm
                    .bl_reloc(A64RelocTarget::Helper(HELPER_EXTRA_MEM_GROW));
                if !is64 {
                    self.asm.uxtw(Reg::X0, Reg::X0);
                }
                self.gp_commit(r, Reg::X0);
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
                let moves = [
                    (
                        MoveLoc::Gp(Reg::X0),
                        MoveLoc::from(self.loc(dst)),
                        self.ty(dst),
                    ),
                    (
                        MoveLoc::Gp(Reg::X1),
                        MoveLoc::from(self.loc(src)),
                        self.ty(src),
                    ),
                    (
                        MoveLoc::Gp(Reg::X2),
                        MoveLoc::from(self.loc(len)),
                        self.ty(len),
                    ),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if !d64 {
                    self.asm.uxtw(Reg::X0, Reg::X0);
                }
                if !s64 {
                    self.asm.uxtw(Reg::X1, Reg::X1);
                }
                if !(d64 && s64) {
                    self.asm.uxtw(Reg::X2, Reg::X2);
                }
                self.asm
                    .mov_imm32(Reg::X3, self.layout.mem_desc_off(dst_mem) as u32);
                self.asm
                    .mov_imm32(Reg::X4, self.layout.mem_desc_off(src_mem) as u32);
                self.asm
                    .bl_reloc(A64RelocTarget::Helper(HELPER_EXTRA_MEM_COPY));
                let prop = self.trap_prop_lbl();
                self.asm.cbnz(false, SGP1, prop);
            }
            Op::MemFillIdx { mem, dst, val, len } => {
                let is64 = self.layout.mem_is64(mem);
                let moves = [
                    (
                        MoveLoc::Gp(Reg::X0),
                        MoveLoc::from(self.loc(dst)),
                        self.ty(dst),
                    ),
                    (
                        MoveLoc::Gp(Reg::X1),
                        MoveLoc::from(self.loc(val)),
                        self.ty(val),
                    ),
                    (
                        MoveLoc::Gp(Reg::X2),
                        MoveLoc::from(self.loc(len)),
                        self.ty(len),
                    ),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if !is64 {
                    self.asm.uxtw(Reg::X0, Reg::X0);
                    self.asm.uxtw(Reg::X2, Reg::X2);
                }
                self.asm
                    .mov_imm32(Reg::X3, self.layout.mem_desc_off(mem) as u32);
                self.asm
                    .bl_reloc(A64RelocTarget::Helper(HELPER_EXTRA_MEM_FILL));
                let prop = self.trap_prop_lbl();
                self.asm.cbnz(false, SGP1, prop);
            }
            Op::MemInit {
                data,
                mem,
                dst,
                src,
                len,
            } => {
                let d64 = self.layout.mem_is64(mem);
                let moves = [
                    (
                        MoveLoc::Gp(Reg::X0),
                        MoveLoc::from(self.loc(dst)),
                        self.ty(dst),
                    ),
                    (
                        MoveLoc::Gp(Reg::X1),
                        MoveLoc::from(self.loc(src)),
                        self.ty(src),
                    ),
                    (
                        MoveLoc::Gp(Reg::X2),
                        MoveLoc::from(self.loc(len)),
                        self.ty(len),
                    ),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if !d64 {
                    self.asm.uxtw(Reg::X0, Reg::X0);
                }
                self.asm.uxtw(Reg::X1, Reg::X1);
                self.asm.uxtw(Reg::X2, Reg::X2);
                self.asm.mov_imm32(Reg::X3, data);
                self.asm
                    .mov_imm32(Reg::X4, self.layout.mem_desc_off(mem) as u32);
                self.asm.bl_reloc(A64RelocTarget::Helper(HELPER_MEM_INIT));
                let prop = self.trap_prop_lbl();
                self.asm.cbnz(false, SGP1, prop);
            }
            Op::DataDrop(data) => {
                let off = self.layout.data_dropped_off.unwrap() + (data as i32);
                self.asm.add_i32_checked(true, SGP2, CTX_REG, off, SGP3);
                self.asm.mov_imm32(SGP1, 1);
                self.asm.strb_uimm(SGP1, SGP2, 0);
            }
            Op::TableInit {
                elem,
                table,
                dst,
                src,
                len,
            } => {
                let d64 = self.layout.table_is_64(table);
                let moves = [
                    (
                        MoveLoc::Gp(Reg::X0),
                        MoveLoc::from(self.loc(dst)),
                        if d64 { Ty::I64 } else { Ty::I32 },
                    ),
                    (MoveLoc::Gp(Reg::X1), MoveLoc::from(self.loc(src)), Ty::I32),
                    (MoveLoc::Gp(Reg::X2), MoveLoc::from(self.loc(len)), Ty::I32),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if !d64 {
                    self.asm.uxtw(Reg::X0, Reg::X0);
                }
                self.asm.uxtw(Reg::X1, Reg::X1);
                self.asm.uxtw(Reg::X2, Reg::X2);
                self.asm.mov_imm32(Reg::X3, elem);
                self.asm
                    .mov_imm32(Reg::X4, self.layout.dyn_tables[&table].0 as u32);
                self.asm.bl_reloc(A64RelocTarget::Helper(HELPER_TABLE_INIT));
                let prop = self.trap_prop_lbl();
                self.asm.cbnz(false, SGP1, prop);
            }
            Op::ElemDrop(elem) => {
                let off = self.layout.elem_dropped_off.unwrap() + (elem as i32);
                self.asm.add_i32_checked(true, SGP2, CTX_REG, off, SGP3);
                self.asm.mov_imm32(SGP1, 1);
                self.asm.strb_uimm(SGP1, SGP2, 0);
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
                        MoveLoc::Gp(Reg::X0),
                        MoveLoc::from(self.loc(dst)),
                        if d64 { Ty::I64 } else { Ty::I32 },
                    ),
                    (
                        MoveLoc::Gp(Reg::X1),
                        MoveLoc::from(self.loc(src)),
                        if s64 { Ty::I64 } else { Ty::I32 },
                    ),
                    (
                        MoveLoc::Gp(Reg::X2),
                        MoveLoc::from(self.loc(len)),
                        if l64 { Ty::I64 } else { Ty::I32 },
                    ),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if !d64 {
                    self.asm.uxtw(Reg::X0, Reg::X0);
                }
                if !s64 {
                    self.asm.uxtw(Reg::X1, Reg::X1);
                }
                if !l64 {
                    self.asm.uxtw(Reg::X2, Reg::X2);
                }
                self.asm
                    .mov_imm32(Reg::X3, self.layout.dyn_tables[&dst_table].0 as u32);
                self.asm
                    .mov_imm32(Reg::X4, self.layout.dyn_tables[&src_table].0 as u32);
                self.asm.bl_reloc(A64RelocTarget::Helper(HELPER_TABLE_COPY));
                let prop = self.trap_prop_lbl();
                self.asm.cbnz(false, SGP1, prop);
            }
            Op::TableGrow { table, init, delta } => {
                let r = res.unwrap();
                let t64 = self.layout.table_is_64(table);
                let moves = [
                    (MoveLoc::Gp(Reg::X0), MoveLoc::from(self.loc(init)), Ty::I64),
                    (
                        MoveLoc::Gp(Reg::X1),
                        MoveLoc::from(self.loc(delta)),
                        if t64 { Ty::I64 } else { Ty::I32 },
                    ),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if !t64 {
                    self.asm.uxtw(Reg::X1, Reg::X1);
                }
                self.asm
                    .mov_imm32(Reg::X2, self.layout.dyn_tables[&table].0 as u32);
                self.asm.bl_reloc(A64RelocTarget::Helper(HELPER_TABLE_GROW));
                if !t64 {
                    self.asm.uxtw(Reg::X0, Reg::X0);
                }
                self.gp_commit(r, Reg::X0);
            }
            Op::TableSize(table) => {
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                if self.layout.is_store {
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        CTX_REG,
                        OFF_STORE_TABLE_DESCS,
                        SGP3,
                    );
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        SGP1,
                        (table as i32) * 8,
                        SGP3,
                    );
                    self.asm.ldr_uimm(false, d, SGP1, 8);
                } else if let Some(&(desc_off, _, _)) = self.layout.dyn_tables.get(&table) {
                    emit_load_off(
                        &mut self.asm,
                        Ty::I32,
                        Some(d),
                        None,
                        CTX_REG,
                        desc_off + 8,
                        SGP3,
                    );
                } else {
                    self.asm
                        .mov_imm32(d, self.layout.table_lens[table as usize]);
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
                    (MoveLoc::Gp(Reg::X0), MoveLoc::from(self.loc(dst)), ity),
                    (MoveLoc::Gp(Reg::X1), MoveLoc::from(self.loc(val)), Ty::I64),
                    (MoveLoc::Gp(Reg::X2), MoveLoc::from(self.loc(len)), ity),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if !t64 {
                    self.asm.uxtw(Reg::X0, Reg::X0);
                    self.asm.uxtw(Reg::X2, Reg::X2);
                }
                self.asm
                    .mov_imm32(Reg::X3, self.layout.dyn_tables[&table].0 as u32);
                self.asm.bl_reloc(A64RelocTarget::Helper(HELPER_TABLE_FILL));
                let prop = self.trap_prop_lbl();
                self.asm.cbnz(false, SGP1, prop);
            }
            Op::MemCopyConst {
                dst,
                src,
                len,
                dst_checked,
                src_checked,
            } => {
                let spectre_clamped = self.layout.spectre_mitigations
                    && !(self.layout.is_store && self.module.memory_shared)
                    && len > 0
                    && self.layout.mem_min_bytes >= u64::from(len);
                if spectre_clamped {
                    let dr0 = self.gp_read(dst, SGP1);
                    let (dr_c, _) = self.emit_bounds_check_for_access(dr0, 0, u64::from(len));
                    emit_store_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(dr_c),
                        None,
                        CTX_REG,
                        OFF_SCRATCH_TMP,
                        SGP3,
                    );
                    let sr0 = self.gp_read(src, SGP1);
                    let (sr_c, _) = self.emit_bounds_check_for_access(sr0, 0, u64::from(len));
                    self.asm.add_r(true, SGP2, MEM_BASE_REG, sr_c);
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        CTX_REG,
                        OFF_SCRATCH_TMP,
                        SGP3,
                    );
                    self.asm.add_r(true, SGP1, MEM_BASE_REG, SGP1);
                } else {
                    if self.layout.spectre_mitigations || !dst_checked {
                        let dr = self.gp_read(dst, SGP1);
                        self.emit_bounds_check(dr, u64::from(len));
                    }
                    if self.layout.spectre_mitigations || !src_checked {
                        let sr = self.gp_read(src, SGP1);
                        self.emit_bounds_check(sr, u64::from(len));
                    }
                    if len > 0 {
                        let dr = self.gp_read(dst, SGP1);
                        if !self.layout.memory64 {
                            self.asm.add_ext_uxtw(SGP1, MEM_BASE_REG, dr);
                        } else {
                            self.asm.add_r(true, SGP1, MEM_BASE_REG, dr);
                        }
                        let sr = self.gp_read(src, SGP2);
                        if !self.layout.memory64 {
                            self.asm.add_ext_uxtw(SGP2, MEM_BASE_REG, sr);
                        } else {
                            self.asm.add_r(true, SGP2, MEM_BASE_REG, sr);
                        }
                    }
                }
                if len > 0 {
                    // Overlap-safe wide NEON 16B / 8B / 4B / 2B / 1B inline copy (`len <= 64`).
                    let lbl_bwd = self.asm.new_label();
                    let lbl_done = self.asm.new_label();
                    self.asm.cmp_r(true, SGP1, SGP2);
                    self.asm.b_cond(Cond::Hi, lbl_bwd);
                    // Forward: naturally aligned 16B -> 8B -> 4B -> 2B -> 1B chunks.
                    let mut off = 0u32;
                    while off + 16 <= len {
                        self.asm.ldr_q_uimm(SFP1, SGP2, off);
                        self.asm.str_q_uimm(SFP1, SGP1, off);
                        off += 16;
                    }
                    if off + 8 <= len {
                        self.asm.ldr_uimm(true, SGP3, SGP2, off);
                        self.asm.str_uimm(true, SGP3, SGP1, off);
                        off += 8;
                    }
                    if off + 4 <= len {
                        self.asm.ldr_uimm(false, SGP3, SGP2, off);
                        self.asm.str_uimm(false, SGP3, SGP1, off);
                        off += 4;
                    }
                    if off + 2 <= len {
                        self.asm.ldrh_uimm(SGP3, SGP2, off);
                        self.asm.strh_uimm(SGP3, SGP1, off);
                        off += 2;
                    }
                    if off < len {
                        self.asm.ldrb_uimm(SGP3, SGP2, off);
                        self.asm.strb_uimm(SGP3, SGP1, off);
                    }
                    self.asm.b(lbl_done);
                    // Backward: peel low bits of `len` from high to low so every offset stays aligned!
                    self.asm.bind(lbl_bwd);
                    let mut cur = len;
                    if (cur & 1) != 0 {
                        cur -= 1;
                        self.asm.ldrb_uimm(SGP3, SGP2, cur);
                        self.asm.strb_uimm(SGP3, SGP1, cur);
                    }
                    if (cur & 2) != 0 {
                        cur -= 2;
                        self.asm.ldrh_uimm(SGP3, SGP2, cur);
                        self.asm.strh_uimm(SGP3, SGP1, cur);
                    }
                    if (cur & 4) != 0 {
                        cur -= 4;
                        self.asm.ldr_uimm(false, SGP3, SGP2, cur);
                        self.asm.str_uimm(false, SGP3, SGP1, cur);
                    }
                    if (cur & 8) != 0 {
                        cur -= 8;
                        self.asm.ldr_uimm(true, SGP3, SGP2, cur);
                        self.asm.str_uimm(true, SGP3, SGP1, cur);
                    }
                    while cur >= 16 {
                        cur -= 16;
                        self.asm.ldr_q_uimm(SFP1, SGP2, cur);
                        self.asm.str_q_uimm(SFP1, SGP1, cur);
                    }
                    self.asm.bind(lbl_done);
                }
            }
            Op::MemFillConst {
                dst,
                val,
                len,
                checked,
            } => {
                let spectre_clamped = self.layout.spectre_mitigations
                    && !(self.layout.is_store && self.module.memory_shared)
                    && len > 0
                    && self.layout.mem_min_bytes >= u64::from(len);
                if spectre_clamped {
                    let dr0 = self.gp_read(dst, SGP1);
                    let (dr_c, _) = self.emit_bounds_check_for_access(dr0, 0, u64::from(len));
                    self.asm.add_r(true, SGP3, MEM_BASE_REG, dr_c);
                } else {
                    if self.layout.spectre_mitigations || !checked {
                        let dr = self.gp_read(dst, SGP1);
                        self.emit_bounds_check(dr, u64::from(len));
                    }
                    if len > 0 {
                        let dr = self.gp_read(dst, SGP1);
                        if !self.layout.memory64 {
                            self.asm.add_ext_uxtw(SGP3, MEM_BASE_REG, dr);
                        } else {
                            self.asm.add_r(true, SGP3, MEM_BASE_REG, dr);
                        }
                    }
                }
                if len > 0 {
                    let is_zero = matches!(self.loc(val), A64Loc::Remat(A64RematConst::I32(0)));
                    let vr = if is_zero {
                        Reg::XZR
                    } else {
                        self.gp_read(val, SGP1)
                    };
                    if len >= 4 {
                        if is_zero {
                            self.asm.movi_zero_16b(SFP1);
                        } else {
                            self.asm.dup_gp_128(0, SFP1, vr);
                        }
                        let mut off = 0u32;
                        while off + 16 <= len {
                            self.asm.str_q_uimm(SFP1, SGP3, off);
                            off += 16;
                        }
                        if off + 8 <= len {
                            self.asm.str_d_uimm(SFP1, SGP3, off);
                            off += 8;
                        }
                        if off + 4 <= len {
                            self.asm.str_s_uimm(SFP1, SGP3, off);
                            off += 4;
                        }
                        while off < len {
                            self.asm.strb_uimm(vr, SGP3, off);
                            off += 1;
                        }
                    } else {
                        for k in 0..len {
                            self.asm.strb_uimm(vr, SGP3, k);
                        }
                    }
                }
            }
            _ => unreachable!("expected memory IR op"),
        }
        Ok(())
    }
}
