use super::{Asm, Cond, FixupKind, Gp, Label, LocalFixup, Mem, Reloc, RelocTarget, Xmm};

impl Asm {
    #[inline]
    pub fn emit_u8(&mut self, b: u8) {
        self.code.push(b);
    }

    #[inline]
    pub fn emit_u32(&mut self, v: u32) {
        self.code.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn emit_i32(&mut self, v: i32) {
        self.code.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn emit_u64(&mut self, v: u64) {
        self.code.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub(super) fn rex(&mut self, w: bool, r: u8, x: u8, b: u8, force: bool) {
        let v = 0x40 | (u8::from(w) << 3) | ((r & 1) << 2) | ((x & 1) << 1) | (b & 1);
        if v != 0x40 || force {
            self.code.push(v);
        }
    }

    #[inline]
    pub(super) fn modrm_reg(&mut self, reg_lo: u8, rm_lo: u8) {
        self.code.push(0xc0 | ((reg_lo & 7) << 3) | (rm_lo & 7));
    }

    pub(super) fn rex_mem(&mut self, w: bool, reg_hi: u8, mem: Mem, force: bool) {
        match mem {
            Mem::BaseDisp { base, .. } => self.rex(w, reg_hi, 0, base.hi(), force),
            Mem::BaseIndexDisp { base, index, .. } => {
                self.rex(w, reg_hi, index.hi(), base.hi(), force)
            }
        }
    }

    pub(super) fn modrm_mem(&mut self, reg_lo: u8, mem: Mem) {
        let reg_bits = (reg_lo & 7) << 3;
        match mem {
            Mem::BaseDisp { base, disp } => {
                let blo = base.lo();
                let need_sib = blo == 4; // RSP / R12
                let (m, dlen) = if disp == 0 && blo != 5 {
                    (0x00, 0)
                } else if i8::try_from(disp).is_ok() {
                    (0x40, 1)
                } else {
                    (0x80, 4)
                };
                self.code.push(m | reg_bits | blo);
                if need_sib {
                    self.code.push(0x24); // scale=1, index=none(4), base=4
                }
                match dlen {
                    1 => self.code.push(disp as i8 as u8),
                    4 => self.emit_i32(disp),
                    _ => {}
                }
            }
            Mem::BaseIndexDisp {
                base,
                index,
                scale,
                disp,
            } => {
                assert!(
                    !matches!(index, Gp::Rsp),
                    "x86-64 SIB cannot use RSP as index register"
                );
                let blo = base.lo();
                let ilo = index.lo();
                let sbits = match scale {
                    1 => 0u8,
                    2 => 1u8,
                    4 => 2u8,
                    8 => 3u8,
                    _ => unreachable!(),
                };
                let (m, dlen) = if disp == 0 && blo != 5 {
                    (0x00, 0)
                } else if i8::try_from(disp).is_ok() {
                    (0x40, 1)
                } else {
                    (0x80, 4)
                };
                self.code.push(m | reg_bits | 4); // rm=4 => SIB
                self.code.push((sbits << 6) | (ilo << 3) | blo);
                match dlen {
                    1 => self.code.push(disp as i8 as u8),
                    4 => self.emit_i32(disp),
                    _ => {}
                }
            }
        }
    }

    // ---- Basic stack / control / misc ----

    pub fn lfence(&mut self) {
        self.code.extend_from_slice(&[0x0f, 0xae, 0xe8]);
    }

    pub fn mfence(&mut self) {
        self.code.extend_from_slice(&[0x0f, 0xae, 0xf0]);
    }

    pub fn nop(&mut self) {
        self.emit_u8(0x90);
    }

    pub fn ud2(&mut self) {
        self.emit_u8(0x0f);
        self.emit_u8(0x0b);
    }

    #[inline]
    pub(super) fn maybe_vzeroupper(&mut self) {
        if self.guard_legacy_sse_vzeroupper {
            self.vzeroupper();
        }
    }

    pub fn ret(&mut self) {
        self.maybe_vzeroupper();
        self.emit_u8(0xc3);
    }

    pub fn syscall(&mut self) {
        self.emit_u8(0x0f);
        self.emit_u8(0x05);
    }

    pub fn push(&mut self, r: Gp) {
        if r.hi() != 0 {
            self.emit_u8(0x41);
        }
        self.emit_u8(0x50 + r.lo());
    }

    pub fn pop(&mut self, r: Gp) {
        if r.hi() != 0 {
            self.emit_u8(0x41);
        }
        self.emit_u8(0x58 + r.lo());
    }

    pub fn cld(&mut self) {
        self.emit_u8(0xfc);
    }

    pub fn std_dir(&mut self) {
        self.emit_u8(0xfd);
    }

    pub fn rep_movsb(&mut self) {
        self.emit_u8(0xf3);
        self.emit_u8(0xa4);
    }

    pub fn rep_movsq(&mut self) {
        self.emit_u8(0xf3);
        self.emit_u8(0x48);
        self.emit_u8(0xa5);
    }

    pub fn rep_stosb(&mut self) {
        self.emit_u8(0xf3);
        self.emit_u8(0xaa);
    }

    pub fn rep_stosq(&mut self) {
        self.emit_u8(0xf3);
        self.emit_u8(0x48);
        self.emit_u8(0xab);
    }

    // ---- Branches & calls ----

    pub fn call_label(&mut self, label: Label) {
        self.maybe_vzeroupper();
        let inst_off = self.pos();
        self.emit_u8(0xe8);
        let patch_off = self.pos();
        self.emit_i32(0);
        let next_ip_off = self.pos();
        self.fixups.push(LocalFixup {
            inst_off,
            patch_off,
            next_ip_off,
            label,
            kind: FixupKind::LeaRip,
        });
    }

    pub fn jmp(&mut self, label: Label) {
        let inst_off = self.pos();
        self.emit_u8(0xe9);
        let patch_off = self.pos();
        self.emit_i32(0);
        let next_ip_off = self.pos();
        self.fixups.push(LocalFixup {
            inst_off,
            patch_off,
            next_ip_off,
            label,
            kind: FixupKind::Jmp,
        });
    }

    pub fn jcc(&mut self, cond: Cond, label: Label) {
        let inst_off = self.pos();
        self.emit_u8(0x0f);
        self.emit_u8(0x80 + cond as u8);
        let patch_off = self.pos();
        self.emit_i32(0);
        let next_ip_off = self.pos();
        self.fixups.push(LocalFixup {
            inst_off,
            patch_off,
            next_ip_off,
            label,
            kind: FixupKind::Jcc(cond as u8),
        });
    }

    pub fn jmp_reg(&mut self, r: Gp) {
        self.rex(false, 0, 0, r.hi(), false);
        self.emit_u8(0xff);
        self.modrm_reg(4, r.lo());
    }

    pub fn call_reloc(&mut self, target: RelocTarget) {
        self.maybe_vzeroupper();
        self.emit_u8(0xe8);
        let patch_off = self.pos();
        self.emit_i32(0);
        let next_ip_off = self.pos();
        self.relocs.push(Reloc {
            patch_off,
            next_ip_off,
            target,
        });
    }

    pub fn jmp_reloc(&mut self, target: RelocTarget) {
        self.maybe_vzeroupper();
        self.emit_u8(0xe9);
        let patch_off = self.pos();
        self.emit_i32(0);
        let next_ip_off = self.pos();
        self.relocs.push(Reloc {
            patch_off,
            next_ip_off,
            target,
        });
    }

    pub fn call_reg(&mut self, r: Gp) {
        self.maybe_vzeroupper();
        self.rex(false, 0, 0, r.hi(), false);
        self.emit_u8(0xff);
        self.modrm_reg(2, r.lo());
    }

    pub fn call_mem(&mut self, mem: Mem) {
        self.rex_mem(false, 0, mem, false);
        self.emit_u8(0xff);
        self.modrm_mem(2, mem);
    }

    // ---- RIP-relative loads / lea ----

    pub fn lea_rip(&mut self, dst: Gp, target: RelocTarget) {
        self.rex(true, dst.hi(), 0, 0, false);
        self.emit_u8(0x8d);
        self.emit_u8((dst.lo() << 3) | 5);
        let patch_off = self.pos();
        self.emit_i32(0);
        let next_ip_off = self.pos();
        self.relocs.push(Reloc {
            patch_off,
            next_ip_off,
            target,
        });
    }

    /// `lea dst, [rip + label]` resolved by `finish_labels()`.
    pub fn lea_rip_label(&mut self, dst: Gp, label: Label) {
        let inst_off = self.pos();
        self.rex(true, dst.hi(), 0, 0, false);
        self.emit_u8(0x8d);
        self.emit_u8((dst.lo() << 3) | 5);
        let patch_off = self.pos();
        self.emit_i32(0);
        let next_ip_off = self.pos();
        self.fixups.push(LocalFixup {
            inst_off,
            patch_off,
            next_ip_off,
            label,
            kind: FixupKind::LeaRip,
        });
    }

    pub fn movss_rip(&mut self, dst: Xmm, target: RelocTarget) {
        if self.use_vex {
            self.vmovss_rip(dst, target);
            return;
        }
        self.emit_u8(0xf3);
        self.rex(false, dst.hi(), 0, 0, false);
        self.emit_u8(0x0f);
        self.emit_u8(0x10);
        self.emit_u8((dst.lo() << 3) | 5);
        let patch_off = self.pos();
        self.emit_i32(0);
        let next_ip_off = self.pos();
        self.relocs.push(Reloc {
            patch_off,
            next_ip_off,
            target,
        });
    }

    pub fn movsd_rip(&mut self, dst: Xmm, target: RelocTarget) {
        if self.use_vex {
            self.vmovsd_rip(dst, target);
            return;
        }
        self.emit_u8(0xf2);
        self.rex(false, dst.hi(), 0, 0, false);
        self.emit_u8(0x0f);
        self.emit_u8(0x10);
        self.emit_u8((dst.lo() << 3) | 5);
        let patch_off = self.pos();
        self.emit_i32(0);
        let next_ip_off = self.pos();
        self.relocs.push(Reloc {
            patch_off,
            next_ip_off,
            target,
        });
    }

    pub fn movdqu_rip(&mut self, dst: Xmm, target: RelocTarget) {
        if self.use_vex {
            self.vmovdqu_rip(dst, target);
            return;
        }
        self.emit_u8(0xf3);
        self.rex(false, dst.hi(), 0, 0, false);
        self.emit_u8(0x0f);
        self.emit_u8(0x6f);
        self.emit_u8((dst.lo() << 3) | 5);
        let patch_off = self.pos();
        self.emit_i32(0);
        let next_ip_off = self.pos();
        self.relocs.push(Reloc {
            patch_off,
            next_ip_off,
            target,
        });
    }

    pub fn xmm_rip_op(&mut self, prefix: Option<u8>, op: u8, dst: Xmm, target: RelocTarget) {
        if self.use_vex {
            let (pp, evex_w) = match prefix {
                None => (0, false),
                Some(0x66) => (1, true),
                Some(0xf3) => (2, false),
                Some(0xf2) => (3, true),
                _ => unreachable!(),
            };
            // 2-operand VEX/EVEX ops (`vucomiss/d`, `vcomiss/d`, `vmovss/d`) require `vvvv = 1111` (`None`);
            // binary ops (`vand/or/xor`, `vadd/sub/mul/div/min/max`) take `vvvv = Some(dst)`.
            let vvvv = if matches!(op, 0x10 | 0x2e | 0x2f) {
                None
            } else {
                Some(dst)
            };
            self.vex_or_evex_rip(1, pp, false, evex_w, dst, vvvv, op, target);
            return;
        }
        assert!(dst.id() < 16, "SSE xmm_rip_op cannot encode Xmm16..31");
        if let Some(p) = prefix {
            self.emit_u8(p);
        }
        self.rex(false, dst.hi(), 0, 0, false);
        self.emit_u8(0x0f);
        self.emit_u8(op);
        self.emit_u8((dst.lo() << 3) | 5);
        let patch_off = self.pos();
        self.emit_i32(0);
        let next_ip_off = self.pos();
        self.relocs.push(Reloc {
            patch_off,
            next_ip_off,
            target,
        });
    }

    // ---- GP moves, loads, stores, lea ----

    pub fn mov_rr(&mut self, is64: bool, dst: Gp, src: Gp) {
        self.outline_gp(dst != Gp::Rsp && src != Gp::Rsp, |asm| {
            if is64 && dst == src {
                return;
            }
            asm.rex(is64, src.hi(), 0, dst.hi(), false);
            asm.emit_u8(0x89);
            asm.modrm_reg(src.lo(), dst.lo());
        });
    }

    /// Loads 32-bit zero-extended immediate into `dst` without modifying `RFLAGS` (even for `0`).
    pub fn mov_ri32_preserve_flags(&mut self, dst: Gp, imm: u32) {
        self.outline_gp(dst != Gp::Rsp, |asm| {
            asm.rex(false, 0, 0, dst.hi(), false);
            asm.emit_u8(0xb8 + dst.lo());
            asm.emit_u32(imm);
        });
    }

    /// Loads 64-bit immediate into `dst` without modifying `RFLAGS` (even for `0`).
    pub fn mov_ri64_preserve_flags(&mut self, dst: Gp, imm: u64) {
        if imm <= u32::MAX as u64 {
            self.mov_ri32_preserve_flags(dst, imm as u32);
            return;
        }
        self.outline_gp(dst != Gp::Rsp, |asm| {
            if (imm as i64) >= i32::MIN as i64 && (imm as i64) <= i32::MAX as i64 {
                asm.rex(true, 0, 0, dst.hi(), false);
                asm.emit_u8(0xc7);
                asm.modrm_reg(0, dst.lo());
                asm.emit_i32(imm as i32);
            } else {
                asm.rex(true, 0, 0, dst.hi(), false);
                asm.emit_u8(0xb8 + dst.lo());
                asm.emit_u64(imm);
            }
        });
    }

    /// Loads 32-bit zero-extended immediate into `dst`.
    /// Note: `imm == 0` emits `xor dst32, dst32`, which modifies `RFLAGS` — do not
    /// call with `imm == 0` between a `cmp`/`test` and a dependent `jcc`/`cmovcc`/`setcc`.
    pub fn mov_ri32(&mut self, dst: Gp, imm: u32) {
        if imm == 0 {
            self.xor_rr(false, dst, dst);
            return;
        }
        self.mov_ri32_preserve_flags(dst, imm);
    }

    /// Loads 64-bit immediate into `dst`.
    /// Note: `imm == 0` emits `xor dst32, dst32`, which modifies `RFLAGS`.
    pub fn mov_ri64(&mut self, dst: Gp, imm: u64) {
        if imm == 0 {
            self.xor_rr(false, dst, dst);
        } else {
            self.mov_ri64_preserve_flags(dst, imm);
        }
    }

    pub fn mov_rm(&mut self, is64: bool, dst: Gp, mem: Mem) {
        self.outline_mem(dst != Gp::Rsp, mem, |asm, mem| {
            asm.rex_mem(is64, dst.hi(), mem, false);
            asm.emit_u8(0x8b);
            asm.modrm_mem(dst.lo(), mem);
        });
    }

    pub fn mov_mr(&mut self, is64: bool, mem: Mem, src: Gp) {
        self.outline_mem(src != Gp::Rsp, mem, |asm, mem| {
            asm.rex_mem(is64, src.hi(), mem, false);
            asm.emit_u8(0x89);
            asm.modrm_mem(src.lo(), mem);
        });
    }

    /// `lock cmpxchg [mem], src`: compares `RAX/EAX` with `[mem]`; if equal, stores `src` into
    /// `[mem]` and sets `ZF=1`; otherwise loads `[mem]` into `RAX/EAX` and clears `ZF`.
    pub fn lock_cmpxchg_mr(&mut self, is64: bool, mem: Mem, src: Gp) {
        self.emit_u8(0xf0); // LOCK prefix
        self.rex_mem(is64, src.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0xb1);
        self.modrm_mem(src.lo(), mem);
    }

    /// `lock cmpxchg byte ptr [mem], src8` (compares `AL` with `[mem]`).
    pub fn lock_cmpxchg_mr8(&mut self, mem: Mem, src: Gp) {
        self.emit_u8(0xf0);
        self.rex_mem(false, src.hi(), mem, src.id() >= 4);
        self.emit_u8(0x0f);
        self.emit_u8(0xb0);
        self.modrm_mem(src.lo(), mem);
    }

    /// `lock cmpxchg word ptr [mem], src16` (compares `AX` with `[mem]`).
    pub fn lock_cmpxchg_mr16(&mut self, mem: Mem, src: Gp) {
        self.emit_u8(0xf0);
        self.emit_u8(0x66);
        self.rex_mem(false, src.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0xb1);
        self.modrm_mem(src.lo(), mem);
    }

    /// `lock xadd [mem], src`: atomically adds `src` into `[mem]` and returns old `[mem]` in `src`.
    pub fn lock_xadd_mr(&mut self, is64: bool, mem: Mem, src: Gp) {
        self.emit_u8(0xf0);
        self.rex_mem(is64, src.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0xc1);
        self.modrm_mem(src.lo(), mem);
    }

    /// `lock xadd byte ptr [mem], src8`.
    pub fn lock_xadd_mr8(&mut self, mem: Mem, src: Gp) {
        self.emit_u8(0xf0);
        self.rex_mem(false, src.hi(), mem, src.id() >= 4);
        self.emit_u8(0x0f);
        self.emit_u8(0xc0);
        self.modrm_mem(src.lo(), mem);
    }

    /// `lock xadd word ptr [mem], src16`.
    pub fn lock_xadd_mr16(&mut self, mem: Mem, src: Gp) {
        self.emit_u8(0xf0);
        self.emit_u8(0x66);
        self.rex_mem(false, src.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0xc1);
        self.modrm_mem(src.lo(), mem);
    }

    /// `xchg reg, [mem]` (implicit LOCK on x86-64: full sequential consistency).
    pub fn xchg_rm(&mut self, is64: bool, reg: Gp, mem: Mem) {
        self.rex_mem(is64, reg.hi(), mem, false);
        self.emit_u8(0x87);
        self.modrm_mem(reg.lo(), mem);
    }

    /// `xchg reg8, byte ptr [mem]` (implicit LOCK on x86-64).
    pub fn xchg_rm8(&mut self, reg: Gp, mem: Mem) {
        self.rex_mem(false, reg.hi(), mem, reg.id() >= 4);
        self.emit_u8(0x86);
        self.modrm_mem(reg.lo(), mem);
    }

    /// `xchg reg16, word ptr [mem]` (implicit LOCK on x86-64).
    pub fn xchg_rm16(&mut self, reg: Gp, mem: Mem) {
        self.emit_u8(0x66);
        self.rex_mem(false, reg.hi(), mem, false);
        self.emit_u8(0x87);
        self.modrm_mem(reg.lo(), mem);
    }

    /// `pause` (`F3 90`): spin-wait hint.
    pub fn pause(&mut self) {
        self.emit_u8(0xf3);
        self.emit_u8(0x90);
    }

    pub fn mov_mr8(&mut self, mem: Mem, src: Gp) {
        self.outline_mem(src != Gp::Rsp, mem, |asm, mem| {
            asm.rex_mem(false, src.hi(), mem, src.id() >= 4);
            asm.emit_u8(0x88);
            asm.modrm_mem(src.lo(), mem);
        });
    }

    pub fn mov_mr16(&mut self, mem: Mem, src: Gp) {
        self.outline_mem(src != Gp::Rsp, mem, |asm, mem| {
            asm.emit_u8(0x66);
            asm.rex_mem(false, src.hi(), mem, false);
            asm.emit_u8(0x89);
            asm.modrm_mem(src.lo(), mem);
        });
    }

    pub fn mov_mi32(&mut self, is64: bool, mem: Mem, imm: i32) {
        self.outline_mem(true, mem, |asm, mem| {
            asm.rex_mem(is64, 0, mem, false);
            asm.emit_u8(0xc7);
            asm.modrm_mem(0, mem);
            asm.emit_i32(imm);
        });
    }

    pub fn mov_mi8(&mut self, mem: Mem, imm: u8) {
        self.outline_mem(true, mem, |asm, mem| {
            asm.rex_mem(false, 0, mem, false);
            asm.emit_u8(0xc6);
            asm.modrm_mem(0, mem);
            asm.emit_u8(imm);
        });
    }

    pub fn movzx_rm8(&mut self, is64: bool, dst: Gp, mem: Mem) {
        self.outline_mem(dst != Gp::Rsp, mem, |asm, mem| {
            asm.rex_mem(is64, dst.hi(), mem, false);
            asm.emit_u8(0x0f);
            asm.emit_u8(0xb6);
            asm.modrm_mem(dst.lo(), mem);
        });
    }

    pub fn movzx_rm16(&mut self, is64: bool, dst: Gp, mem: Mem) {
        self.outline_mem(dst != Gp::Rsp, mem, |asm, mem| {
            asm.rex_mem(is64, dst.hi(), mem, false);
            asm.emit_u8(0x0f);
            asm.emit_u8(0xb7);
            asm.modrm_mem(dst.lo(), mem);
        });
    }

    pub fn movsx_rm8(&mut self, is64: bool, dst: Gp, mem: Mem) {
        self.outline_mem(dst != Gp::Rsp, mem, |asm, mem| {
            asm.rex_mem(is64, dst.hi(), mem, false);
            asm.emit_u8(0x0f);
            asm.emit_u8(0xbe);
            asm.modrm_mem(dst.lo(), mem);
        });
    }

    pub fn movsx_rm16(&mut self, is64: bool, dst: Gp, mem: Mem) {
        self.outline_mem(dst != Gp::Rsp, mem, |asm, mem| {
            asm.rex_mem(is64, dst.hi(), mem, false);
            asm.emit_u8(0x0f);
            asm.emit_u8(0xbf);
            asm.modrm_mem(dst.lo(), mem);
        });
    }

    pub fn movsxd_rm(&mut self, dst: Gp, mem: Mem) {
        self.outline_mem(dst != Gp::Rsp, mem, |asm, mem| {
            asm.rex_mem(true, dst.hi(), mem, false);
            asm.emit_u8(0x63);
            asm.modrm_mem(dst.lo(), mem);
        });
    }

    pub fn movzx_rr8(&mut self, dst: Gp, src: Gp) {
        self.outline_gp(dst != Gp::Rsp && src != Gp::Rsp, |asm| {
            asm.rex(false, dst.hi(), 0, src.hi(), src.id() >= 4);
            asm.emit_u8(0x0f);
            asm.emit_u8(0xb6);
            asm.modrm_reg(dst.lo(), src.lo());
        });
    }

    pub fn movzx_rr16(&mut self, dst: Gp, src: Gp) {
        self.outline_gp(dst != Gp::Rsp && src != Gp::Rsp, |asm| {
            asm.rex(false, dst.hi(), 0, src.hi(), false);
            asm.emit_u8(0x0f);
            asm.emit_u8(0xb7);
            asm.modrm_reg(dst.lo(), src.lo());
        });
    }

    pub fn movsx_rr8(&mut self, is64: bool, dst: Gp, src: Gp) {
        self.outline_gp(dst != Gp::Rsp && src != Gp::Rsp, |asm| {
            asm.rex(is64, dst.hi(), 0, src.hi(), src.id() >= 4);
            asm.emit_u8(0x0f);
            asm.emit_u8(0xbe);
            asm.modrm_reg(dst.lo(), src.lo());
        });
    }

    pub fn movsx_rr16(&mut self, is64: bool, dst: Gp, src: Gp) {
        self.outline_gp(dst != Gp::Rsp && src != Gp::Rsp, |asm| {
            asm.rex(is64, dst.hi(), 0, src.hi(), false);
            asm.emit_u8(0x0f);
            asm.emit_u8(0xbf);
            asm.modrm_reg(dst.lo(), src.lo());
        });
    }

    pub fn movsxd_rr(&mut self, dst: Gp, src: Gp) {
        self.outline_gp(dst != Gp::Rsp && src != Gp::Rsp, |asm| {
            asm.rex(true, dst.hi(), 0, src.hi(), false);
            asm.emit_u8(0x63);
            asm.modrm_reg(dst.lo(), src.lo());
        });
    }

    pub fn lea(&mut self, is64: bool, dst: Gp, mem: Mem) {
        self.outline_mem(dst != Gp::Rsp, mem, |asm, mem| {
            asm.rex_mem(is64, dst.hi(), mem, false);
            asm.emit_u8(0x8d);
            asm.modrm_mem(dst.lo(), mem);
        });
    }

    // ---- GP ALU ----

    fn alu_rr(&mut self, op: u8, is64: bool, dst: Gp, src: Gp) {
        self.outline_gp(dst != Gp::Rsp && src != Gp::Rsp, |asm| {
            asm.rex(is64, src.hi(), 0, dst.hi(), false);
            asm.emit_u8(op);
            asm.modrm_reg(src.lo(), dst.lo());
        });
    }

    fn alu_ri(&mut self, ext: u8, is64: bool, dst: Gp, imm: i32) {
        self.outline_gp(dst != Gp::Rsp, |asm| {
            asm.rex(is64, 0, 0, dst.hi(), false);
            if let Ok(b) = i8::try_from(imm) {
                asm.emit_u8(0x83);
                asm.modrm_reg(ext, dst.lo());
                asm.emit_u8(b as u8);
            } else {
                asm.emit_u8(0x81);
                asm.modrm_reg(ext, dst.lo());
                asm.emit_i32(imm);
            }
        });
    }

    pub fn add_rr(&mut self, is64: bool, dst: Gp, src: Gp) {
        self.alu_rr(0x01, is64, dst, src);
    }
    pub fn or_rr(&mut self, is64: bool, dst: Gp, src: Gp) {
        self.alu_rr(0x09, is64, dst, src);
    }
    pub fn and_rr(&mut self, is64: bool, dst: Gp, src: Gp) {
        self.alu_rr(0x21, is64, dst, src);
    }
    pub fn sub_rr(&mut self, is64: bool, dst: Gp, src: Gp) {
        self.alu_rr(0x29, is64, dst, src);
    }
    pub fn sbb_rr(&mut self, is64: bool, dst: Gp, src: Gp) {
        self.alu_rr(0x19, is64, dst, src);
    }
    pub fn xor_rr(&mut self, is64: bool, dst: Gp, src: Gp) {
        self.alu_rr(0x31, is64, dst, src);
    }
    pub fn cmp_rr(&mut self, is64: bool, a: Gp, b: Gp) {
        self.alu_rr(0x39, is64, a, b);
    }

    pub fn add_ri(&mut self, is64: bool, dst: Gp, imm: i32) {
        self.alu_ri(0, is64, dst, imm);
    }
    pub fn or_ri(&mut self, is64: bool, dst: Gp, imm: i32) {
        self.alu_ri(1, is64, dst, imm);
    }
    pub fn and_ri(&mut self, is64: bool, dst: Gp, imm: i32) {
        self.alu_ri(4, is64, dst, imm);
    }
    pub fn sub_ri(&mut self, is64: bool, dst: Gp, imm: i32) {
        self.alu_ri(5, is64, dst, imm);
    }
    pub fn xor_ri(&mut self, is64: bool, dst: Gp, imm: i32) {
        self.alu_ri(6, is64, dst, imm);
    }
    pub fn cmp_ri(&mut self, is64: bool, a: Gp, imm: i32) {
        self.alu_ri(7, is64, a, imm);
    }

    /// `cmp dword/qword [mem], imm8` (`[REX.W] 83 /7 ib`).
    pub fn cmp_mi8(&mut self, is64: bool, mem: Mem, imm: i8) {
        self.rex_mem(is64, 0, mem, false);
        self.emit_u8(0x83);
        self.modrm_mem(7, mem);
        self.emit_u8(imm as u8);
    }

    /// Compare a dword/qword memory operand against a sign-extended immediate.
    pub fn cmp_mi(&mut self, is64: bool, mem: Mem, imm: i32) {
        self.outline_mem(true, mem, |asm, mem| {
            if let Ok(short) = i8::try_from(imm) {
                asm.cmp_mi8(is64, mem, short);
            } else {
                asm.rex_mem(is64, 0, mem, false);
                asm.emit_u8(0x81);
                asm.modrm_mem(7, mem);
                asm.emit_i32(imm);
            }
        });
    }

    fn alu_rm(&mut self, op: u8, is64: bool, dst: Gp, mem: Mem) {
        self.outline_mem(dst != Gp::Rsp, mem, |asm, mem| {
            asm.rex_mem(is64, dst.hi(), mem, false);
            asm.emit_u8(op);
            asm.modrm_mem(dst.lo(), mem);
        });
    }

    pub fn add_rm(&mut self, is64: bool, dst: Gp, mem: Mem) {
        self.alu_rm(0x03, is64, dst, mem);
    }
    pub fn or_rm(&mut self, is64: bool, dst: Gp, mem: Mem) {
        self.alu_rm(0x0b, is64, dst, mem);
    }
    pub fn and_rm(&mut self, is64: bool, dst: Gp, mem: Mem) {
        self.alu_rm(0x23, is64, dst, mem);
    }
    pub fn sub_rm(&mut self, is64: bool, dst: Gp, mem: Mem) {
        self.alu_rm(0x2b, is64, dst, mem);
    }
    pub fn xor_rm(&mut self, is64: bool, dst: Gp, mem: Mem) {
        self.alu_rm(0x33, is64, dst, mem);
    }
    pub fn cmp_rm(&mut self, is64: bool, a: Gp, mem: Mem) {
        self.alu_rm(0x3b, is64, a, mem);
    }

    pub fn imul_rm(&mut self, is64: bool, dst: Gp, mem: Mem) {
        self.outline_mem(dst != Gp::Rsp, mem, |asm, mem| {
            asm.rex_mem(is64, dst.hi(), mem, false);
            asm.emit_u8(0x0f);
            asm.emit_u8(0xaf);
            asm.modrm_mem(dst.lo(), mem);
        });
    }

    pub fn test_rr(&mut self, is64: bool, a: Gp, b: Gp) {
        self.outline_gp(a != Gp::Rsp && b != Gp::Rsp, |asm| {
            asm.rex(is64, b.hi(), 0, a.hi(), false);
            asm.emit_u8(0x85);
            asm.modrm_reg(b.lo(), a.lo());
        });
    }

    /// Tests a register against an immediate, preserving the flags of a 32- or 64-bit TEST.
    pub fn test_ri(&mut self, is64: bool, a: Gp, imm: i32) {
        self.outline_gp(a != Gp::Rsp, |asm| {
            // With bit 7 and all higher mask bits clear, byte TEST gives the same
            // zero, parity and sign flags as the full-width operation.
            if (0..=127).contains(&imm) {
                if a == Gp::Rax {
                    asm.emit_u8(0xa8);
                } else {
                    asm.rex(false, 0, 0, a.hi(), a.lo() >= 4);
                    asm.emit_u8(0xf6);
                    asm.modrm_reg(0, a.lo());
                }
                asm.emit_u8(imm as u8);
                return;
            }
            asm.rex(is64, 0, 0, a.hi(), false);
            asm.emit_u8(0xf7);
            asm.modrm_reg(0, a.lo());
            asm.emit_i32(imm);
        });
    }

    pub fn imul_rr(&mut self, is64: bool, dst: Gp, src: Gp) {
        self.outline_gp(dst != Gp::Rsp && src != Gp::Rsp, |asm| {
            asm.rex(is64, dst.hi(), 0, src.hi(), false);
            asm.emit_u8(0x0f);
            asm.emit_u8(0xaf);
            asm.modrm_reg(dst.lo(), src.lo());
        });
    }

    pub fn imul_rri(&mut self, is64: bool, dst: Gp, src: Gp, imm: i32) {
        self.outline_gp(dst != Gp::Rsp && src != Gp::Rsp, |asm| {
            asm.rex(is64, dst.hi(), 0, src.hi(), false);
            if let Ok(b) = i8::try_from(imm) {
                asm.emit_u8(0x6b);
                asm.modrm_reg(dst.lo(), src.lo());
                asm.emit_u8(b as u8);
            } else {
                asm.emit_u8(0x69);
                asm.modrm_reg(dst.lo(), src.lo());
                asm.emit_i32(imm);
            }
        });
    }

    pub fn dec(&mut self, is64: bool, r: Gp) {
        self.outline_gp(r != Gp::Rsp, |asm| {
            asm.rex(is64, 0, 0, r.hi(), false);
            asm.emit_u8(0xff);
            asm.modrm_reg(1, r.lo());
        });
    }

    pub fn neg(&mut self, is64: bool, r: Gp) {
        self.outline_gp(r != Gp::Rsp, |asm| {
            asm.rex(is64, 0, 0, r.hi(), false);
            asm.emit_u8(0xf7);
            asm.modrm_reg(3, r.lo());
        });
    }

    pub fn not(&mut self, is64: bool, r: Gp) {
        self.outline_gp(r != Gp::Rsp, |asm| {
            asm.rex(is64, 0, 0, r.hi(), false);
            asm.emit_u8(0xf7);
            asm.modrm_reg(2, r.lo());
        });
    }

    pub fn cdq(&mut self) {
        self.emit_u8(0x99);
    }

    pub fn cqo(&mut self) {
        self.emit_u8(0x48);
        self.emit_u8(0x99);
    }

    pub fn mul_r(&mut self, is64: bool, factor: Gp) {
        self.rex(is64, 0, 0, factor.hi(), false);
        self.emit_u8(0xf7);
        self.modrm_reg(4, factor.lo());
    }

    pub fn imul1_r(&mut self, is64: bool, factor: Gp) {
        self.rex(is64, 0, 0, factor.hi(), false);
        self.emit_u8(0xf7);
        self.modrm_reg(5, factor.lo());
    }

    pub fn idiv_r(&mut self, is64: bool, divisor: Gp) {
        self.rex(is64, 0, 0, divisor.hi(), false);
        self.emit_u8(0xf7);
        self.modrm_reg(7, divisor.lo());
    }

    pub fn div_r(&mut self, is64: bool, divisor: Gp) {
        self.rex(is64, 0, 0, divisor.hi(), false);
        self.emit_u8(0xf7);
        self.modrm_reg(6, divisor.lo());
    }

    fn shift_cl(&mut self, ext: u8, is64: bool, dst: Gp) {
        self.outline_gp(dst != Gp::Rsp, |asm| {
            asm.rex(is64, 0, 0, dst.hi(), false);
            asm.emit_u8(0xd3);
            asm.modrm_reg(ext, dst.lo());
        });
    }

    fn shift_imm(&mut self, ext: u8, is64: bool, dst: Gp, imm: u8) {
        self.outline_gp(dst != Gp::Rsp, |asm| {
            asm.rex(is64, 0, 0, dst.hi(), false);
            if imm == 1 {
                asm.emit_u8(0xd1);
                asm.modrm_reg(ext, dst.lo());
            } else {
                asm.emit_u8(0xc1);
                asm.modrm_reg(ext, dst.lo());
                asm.emit_u8(imm);
            }
        });
    }

    pub fn rol_cl(&mut self, is64: bool, dst: Gp) {
        self.shift_cl(0, is64, dst);
    }
    pub fn ror_cl(&mut self, is64: bool, dst: Gp) {
        self.shift_cl(1, is64, dst);
    }
    pub fn shl_cl(&mut self, is64: bool, dst: Gp) {
        self.shift_cl(4, is64, dst);
    }
    pub fn shr_cl(&mut self, is64: bool, dst: Gp) {
        self.shift_cl(5, is64, dst);
    }
    pub fn sar_cl(&mut self, is64: bool, dst: Gp) {
        self.shift_cl(7, is64, dst);
    }

    /// `adc dst, imm8` (`[REX.W+B] 83 /2 ib`).
    pub fn adc_ri8(&mut self, is64: bool, dst: Gp, imm: i8) {
        self.rex(is64, 0, 0, dst.hi(), false);
        self.emit_u8(0x83);
        self.modrm_reg(2, dst.lo());
        self.emit_u8(imm as u8);
    }

    /// `shrd dst, src, cl` (`[REX.W+R+B] 0F AD /r`).
    pub fn shrd_cl(&mut self, is64: bool, dst: Gp, src: Gp) {
        self.rex(is64, src.hi(), 0, dst.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0xad);
        self.modrm_reg(src.lo(), dst.lo());
    }

    pub fn rol_imm(&mut self, is64: bool, dst: Gp, n: u8) {
        self.shift_imm(0, is64, dst, n);
    }
    pub fn ror_imm(&mut self, is64: bool, dst: Gp, n: u8) {
        self.shift_imm(1, is64, dst, n);
    }
    pub fn shl_imm(&mut self, is64: bool, dst: Gp, n: u8) {
        self.shift_imm(4, is64, dst, n);
    }
    pub fn shr_imm(&mut self, is64: bool, dst: Gp, n: u8) {
        self.shift_imm(5, is64, dst, n);
    }
    pub fn sar_imm(&mut self, is64: bool, dst: Gp, n: u8) {
        self.shift_imm(7, is64, dst, n);
    }

    // ---- BMI2 non-flag-modifying 3-operand shifts & rotate ----

    #[allow(clippy::too_many_arguments)]
    fn vex3_rr(&mut self, is64: bool, map: u8, pp: u8, dst: Gp, vvvv_id: u8, rm: Gp, op: u8) {
        let r_inv = (!dst.hi()) & 1;
        let b_inv = (!rm.hi()) & 1;
        self.emit_u8(0xc4);
        self.emit_u8((r_inv << 7) | (1 << 6) | (b_inv << 5) | (map & 0x1f));
        self.emit_u8((u8::from(is64) << 7) | (((!vvvv_id) & 0x0f) << 3) | (pp & 3));
        self.emit_u8(op);
        self.modrm_reg(dst.lo(), rm.lo());
    }

    /// BMI2 `shlx dst, src, cnt` (`VEX.LZ.66.0F38.W0/W1 F7 /r`): `dst = src << (cnt & (w-1))`.
    pub fn shlx(&mut self, is64: bool, dst: Gp, src: Gp, cnt: Gp) {
        self.vex3_rr(is64, 2, 1, dst, cnt.id(), src, 0xf7);
    }

    /// BMI2 `sarx dst, src, cnt` (`VEX.LZ.F3.0F38.W0/W1 F7 /r`): `dst = src >>s (cnt & (w-1))`.
    pub fn sarx(&mut self, is64: bool, dst: Gp, src: Gp, cnt: Gp) {
        self.vex3_rr(is64, 2, 2, dst, cnt.id(), src, 0xf7);
    }

    /// BMI2 `shrx dst, src, cnt` (`VEX.LZ.F2.0F38.W0/W1 F7 /r`): `dst = src >>u (cnt & (w-1))`.
    pub fn shrx(&mut self, is64: bool, dst: Gp, src: Gp, cnt: Gp) {
        self.vex3_rr(is64, 2, 3, dst, cnt.id(), src, 0xf7);
    }

    /// BMI2 `rorx dst, src, imm8` (`VEX.LZ.F2.0F3A.W0/W1 F0 /r ib`): non-destructive rotate right.
    pub fn rorx(&mut self, is64: bool, dst: Gp, src: Gp, imm: u8) {
        self.vex3_rr(is64, 3, 3, dst, 0, src, 0xf0);
        self.emit_u8(imm);
    }

    pub fn lzcnt(&mut self, is64: bool, dst: Gp, src: Gp) {
        self.emit_u8(0xf3);
        self.rex(is64, dst.hi(), 0, src.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0xbd);
        self.modrm_reg(dst.lo(), src.lo());
    }

    pub fn tzcnt(&mut self, is64: bool, dst: Gp, src: Gp) {
        self.emit_u8(0xf3);
        self.rex(is64, dst.hi(), 0, src.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0xbc);
        self.modrm_reg(dst.lo(), src.lo());
    }

    pub fn popcnt(&mut self, is64: bool, dst: Gp, src: Gp) {
        self.emit_u8(0xf3);
        self.rex(is64, dst.hi(), 0, src.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0xb8);
        self.modrm_reg(dst.lo(), src.lo());
    }

    pub fn setcc(&mut self, cond: Cond, dst: Gp) {
        self.outline_gp(dst != Gp::Rsp, |asm| {
            asm.rex(false, 0, 0, dst.hi(), dst.id() >= 4);
            asm.emit_u8(0x0f);
            asm.emit_u8(0x90 + cond as u8);
            asm.modrm_reg(0, dst.lo());
        });
    }

    pub fn cmovcc(&mut self, cond: Cond, is64: bool, dst: Gp, src: Gp) {
        self.outline_gp(dst != Gp::Rsp && src != Gp::Rsp, |asm| {
            asm.rex(is64, dst.hi(), 0, src.hi(), false);
            asm.emit_u8(0x0f);
            asm.emit_u8(0x40 + cond as u8);
            asm.modrm_reg(dst.lo(), src.lo());
        });
    }

    // ---- CPUID, XGETBV, MXCSR, and portable BSR/BSF ----

    pub fn cpuid(&mut self) {
        self.emit_u8(0x0f);
        self.emit_u8(0xa2);
    }

    /// `xgetbv` (`0F 01 D0`): reads extended control register `XCR[ecx]` into `EDX:EAX`.
    pub fn xgetbv(&mut self) {
        self.emit_u8(0x0f);
        self.emit_u8(0x01);
        self.emit_u8(0xd0);
    }

    /// `rdsspq dst` (`F3 [REX.W+B] 0F 1E /1`): architectural multi-byte NOP when CET shadow stack
    /// is inactive; writes the calling thread's non-zero shadow-stack pointer into `dst` when active.
    pub fn rdsspq(&mut self, dst: Gp) {
        self.emit_u8(0xf3);
        self.rex(true, 0, 0, dst.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x1e);
        self.modrm_reg(1, dst.lo());
    }

    pub fn stmxcsr(&mut self, mem: Mem) {
        self.rex_mem(false, 0, mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0xae);
        self.modrm_mem(3, mem);
    }

    pub fn ldmxcsr(&mut self, mem: Mem) {
        self.rex_mem(false, 0, mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0xae);
        self.modrm_mem(2, mem);
    }

    pub fn ldmxcsr_rip(&mut self, target: RelocTarget) {
        self.emit_u8(0x0f);
        self.emit_u8(0xae);
        self.emit_u8((2 << 3) | 5);
        let patch_off = self.pos();
        self.emit_i32(0);
        let next_ip_off = self.pos();
        self.relocs.push(Reloc {
            patch_off,
            next_ip_off,
            target,
        });
    }

    pub fn bsr(&mut self, is64: bool, dst: Gp, src: Gp) {
        self.rex(is64, dst.hi(), 0, src.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0xbd);
        self.modrm_reg(dst.lo(), src.lo());
    }

    pub fn bsf(&mut self, is64: bool, dst: Gp, src: Gp) {
        self.rex(is64, dst.hi(), 0, src.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0xbc);
        self.modrm_reg(dst.lo(), src.lo());
    }
}
