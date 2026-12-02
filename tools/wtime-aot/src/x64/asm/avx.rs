use super::{Asm, Gp, Mem, Reloc, RelocTarget, Xmm};

impl Asm {
    /// 3-byte VEX (or 4-byte EVEX for `Xmm16..31`) FMA3: `vfmadd213{ss,sd,ps,pd} dst, vsrc, src`.
    fn vex3_fma(&mut self, is64: bool, op: u8, dst: Xmm, vsrc: Xmm, src: Xmm) {
        self.vex_or_evex_rr(2, 1, is64, is64, dst, Some(vsrc), src, op);
    }
    pub fn vfmadd213ss(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_fma(false, 0xa9, d, a, b);
    }
    pub fn vfmadd213sd(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_fma(true, 0xa9, d, a, b);
    }
    pub fn vfmadd213ps(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_fma(false, 0xa8, d, a, b);
    }
    pub fn vfmadd213pd(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_fma(true, 0xa8, d, a, b);
    }
    pub fn vfnmadd213ss(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_fma(false, 0xad, d, a, b);
    }
    pub fn vfnmadd213sd(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_fma(true, 0xad, d, a, b);
    }
    pub fn vfnmadd213ps(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_fma(false, 0xac, d, a, b);
    }
    pub fn vfnmadd213pd(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_fma(true, 0xac, d, a, b);
    }
    pub fn vfmadd231ps(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_fma(false, 0xb8, d, a, b);
    }
    pub fn vfmadd231pd(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_fma(true, 0xb8, d, a, b);
    }
    pub fn vfnmadd231ps(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_fma(false, 0xbc, d, a, b);
    }
    pub fn vfnmadd231pd(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_fma(true, 0xbc, d, a, b);
    }
    pub fn vfmadd213ps_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(2, 1, false, false, 16, d, Some(a), mem, 0xa8);
    }
    pub fn vfnmadd213ps_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(2, 1, false, false, 16, d, Some(a), mem, 0xac);
    }
    pub fn vfmadd213pd_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(2, 1, true, true, 16, d, Some(a), mem, 0xa8);
    }
    pub fn vfnmadd213pd_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(2, 1, true, true, 16, d, Some(a), mem, 0xac);
    }
    pub fn vfmadd231ps_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(2, 1, false, false, 16, d, Some(a), mem, 0xb8);
    }
    pub fn vfnmadd231ps_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(2, 1, false, false, 16, d, Some(a), mem, 0xbc);
    }
    pub fn vfmadd231pd_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(2, 1, true, true, 16, d, Some(a), mem, 0xb8);
    }
    pub fn vfnmadd231pd_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(2, 1, true, true, 16, d, Some(a), mem, 0xbc);
    }

    // ---- AVX2 (256-bit YMM) VEX Encoders + XGETBV + VZEROUPPER ----

    /// Emits a 3-byte VEX prefix (`0xC4`) for 256-bit (`L=1`) register-register instructions.
    #[allow(clippy::too_many_arguments)]
    fn vex3_ymm_rr(
        &mut self,
        map: u8,
        pp: u8,
        w: bool,
        reg: Xmm,
        vvvv: Option<Xmm>,
        rm: Xmm,
        op: u8,
    ) {
        assert!(
            reg.id() < 16 && rm.id() < 16 && vvvv.is_none_or(|x| x.id() < 16),
            "VEX 256-bit rr cannot encode Xmm16..31"
        );
        let r_inv = u8::from(reg.hi() == 0);
        let b_inv = u8::from(rm.hi() == 0);
        let v = vvvv.map_or(0x0f, |x| (!x.id()) & 0x0f);
        self.emit_u8(0xc4);
        self.emit_u8((r_inv << 7) | (1 << 6) | (b_inv << 5) | (map & 0x1f));
        self.emit_u8((u8::from(w) << 7) | (v << 3) | (1 << 2) | (pp & 0x03));
        self.emit_u8(op);
        self.modrm_reg(reg.lo(), rm.lo());
    }

    /// Emits a 3-byte VEX prefix (`0xC4`) for 256-bit (`L=1`) register-memory instructions.
    #[allow(clippy::too_many_arguments)]
    fn vex3_ymm_mem(
        &mut self,
        map: u8,
        pp: u8,
        w: bool,
        reg: Xmm,
        vvvv: Option<Xmm>,
        mem: Mem,
        op: u8,
    ) {
        assert!(
            reg.id() < 16 && vvvv.is_none_or(|x| x.id() < 16),
            "VEX 256-bit mem cannot encode Xmm16..31"
        );
        let (x_hi, b_hi) = match mem {
            Mem::BaseDisp { base, .. } => (0, base.hi()),
            Mem::BaseIndexDisp { base, index, .. } => (index.hi(), base.hi()),
        };
        let r_inv = u8::from(reg.hi() == 0);
        let x_inv = u8::from(x_hi == 0);
        let b_inv = u8::from(b_hi == 0);
        let v = vvvv.map_or(0x0f, |x| (!x.id()) & 0x0f);
        self.emit_u8(0xc4);
        self.emit_u8((r_inv << 7) | (x_inv << 6) | (b_inv << 5) | (map & 0x1f));
        self.emit_u8((u8::from(w) << 7) | (v << 3) | (1 << 2) | (pp & 0x03));
        self.emit_u8(op);
        self.modrm_mem(reg.lo(), mem);
    }

    /// `vmovdqu ymm, m256` (`VEX.256.F3.0F.WIG 6F /r`).
    pub fn vmovdqu_ym(&mut self, dst: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 2, false, dst, None, mem, 0x6f);
    }

    /// `vmovdqu m256, ymm` (`VEX.256.F3.0F.WIG 7F /r`).
    pub fn vmovdqu_my(&mut self, mem: Mem, src: Xmm) {
        self.vex3_ymm_mem(1, 2, false, src, None, mem, 0x7f);
    }

    /// `vpbroadcastb ymm, xmm` (`VEX.256.66.0F38.W0 78 /r`).
    pub fn vpbroadcastb_yx(&mut self, dst: Xmm, src: Xmm) {
        self.vex3_ymm_rr(2, 1, false, dst, None, src, 0x78);
    }

    /// `vpxor ymm, ymm, ymm` (`VEX.256.66.0F.WIG EF /r`).
    pub fn vpxor_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 1, false, dst, Some(a), b, 0xef);
    }

    /// `vpsadbw ymm, ymm, m256` (`VEX.256.66.0F.WIG F6 /r`).
    pub fn vpsadbw_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 1, false, dst, Some(a), mem, 0xf6);
    }

    /// `vpaddq ymm, ymm, ymm` (`VEX.256.66.0F.WIG D4 /r`).
    pub fn vpaddq_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 1, false, dst, Some(a), b, 0xd4);
    }

    /// `vextracti128 xmm, ymm, imm8` (`VEX.256.66.0F3A.W0 39 /r ib`; `reg = src`, `rm = dst`).
    pub fn vextracti128_xy(&mut self, dst: Xmm, src: Xmm, imm: u8) {
        self.vex3_ymm_rr(3, 1, false, src, None, dst, 0x39);
        self.emit_u8(imm & 1);
    }

    /// Emits a 3-byte VEX prefix (`0xC4`) for 128-bit (`L=0`) register-register instructions.
    #[allow(clippy::too_many_arguments)]
    fn vex3_xmm_rr(
        &mut self,
        map: u8,
        pp: u8,
        w: bool,
        reg: Xmm,
        vvvv: Option<Xmm>,
        rm: Xmm,
        op: u8,
    ) {
        assert!(
            reg.id() < 16 && rm.id() < 16 && vvvv.is_none_or(|x| x.id() < 16),
            "VEX 128-bit rr cannot encode Xmm16..31: reg={reg:?} vvvv={vvvv:?} rm={rm:?} op={op:#x}"
        );
        let r_inv = u8::from(reg.hi() == 0);
        let b_inv = u8::from(rm.hi() == 0);
        let v = vvvv.map_or(0x0f, |x| (!x.id()) & 0x0f);
        self.emit_u8(0xc4);
        self.emit_u8((r_inv << 7) | (1 << 6) | (b_inv << 5) | (map & 0x1f));
        self.emit_u8((u8::from(w) << 7) | (v << 3) | (pp & 0x03));
        self.emit_u8(op);
        self.modrm_reg(reg.lo(), rm.lo());
    }

    /// Emits a 3-byte VEX prefix (`0xC4`) for 128-bit (`L=0`) register-memory instructions.
    #[allow(clippy::too_many_arguments)]
    fn vex3_xmm_mem(
        &mut self,
        map: u8,
        pp: u8,
        w: bool,
        reg: Xmm,
        vvvv: Option<Xmm>,
        mem: Mem,
        op: u8,
    ) {
        assert!(
            reg.id() < 16 && vvvv.is_none_or(|x| x.id() < 16),
            "VEX 128-bit mem cannot encode Xmm16..31: reg={reg:?} vvvv={vvvv:?} op={op:#x}"
        );
        let (x_hi, b_hi) = match mem {
            Mem::BaseDisp { base, .. } => (0, base.hi()),
            Mem::BaseIndexDisp { base, index, .. } => (index.hi(), base.hi()),
        };
        let r_inv = u8::from(reg.hi() == 0);
        let x_inv = u8::from(x_hi == 0);
        let b_inv = u8::from(b_hi == 0);
        let v = vvvv.map_or(0x0f, |x| (!x.id()) & 0x0f);
        self.emit_u8(0xc4);
        self.emit_u8((r_inv << 7) | (x_inv << 6) | (b_inv << 5) | (map & 0x1f));
        self.emit_u8((u8::from(w) << 7) | (v << 3) | (pp & 0x03));
        self.emit_u8(op);
        self.modrm_mem(reg.lo(), mem);
    }

    /// Emits a 3-byte VEX prefix (`0xC4`) for 128-bit (`L=0`) RIP-relative memory instructions.
    #[allow(clippy::too_many_arguments)]
    fn vex3_xmm_rip(
        &mut self,
        map: u8,
        pp: u8,
        w: bool,
        reg: Xmm,
        vvvv: Option<Xmm>,
        op: u8,
        target: RelocTarget,
    ) {
        assert!(
            reg.id() < 16 && vvvv.is_none_or(|x| x.id() < 16),
            "VEX 128-bit rip cannot encode Xmm16..31: reg={reg:?} vvvv={vvvv:?} op={op:#x}"
        );
        let r_inv = u8::from(reg.hi() == 0);
        let v = vvvv.map_or(0x0f, |x| (!x.id()) & 0x0f);
        self.emit_u8(0xc4);
        self.emit_u8((r_inv << 7) | (1 << 6) | (1 << 5) | (map & 0x1f));
        self.emit_u8((u8::from(w) << 7) | (v << 3) | (pp & 0x03));
        self.emit_u8(op);
        self.emit_u8((reg.lo() << 3) | 5);
        let patch_off = self.pos();
        self.emit_i32(0);
        let next_ip_off = self.pos();
        self.relocs.push(Reloc {
            patch_off,
            next_ip_off,
            target,
        });
    }

    /// Emits a 3-byte VEX 128-bit instruction with `reg = Xmm`, optional `vvvv = Xmm`, `rm = Gp`.
    #[allow(clippy::too_many_arguments)]
    fn vex3_xmm_gp(
        &mut self,
        map: u8,
        pp: u8,
        w: bool,
        reg: Xmm,
        vvvv: Option<Xmm>,
        rm_gp: Gp,
        op: u8,
    ) {
        assert!(
            reg.id() < 16 && vvvv.is_none_or(|x| x.id() < 16),
            "VEX 128-bit xmm_gp cannot encode Xmm16..31"
        );
        let r_inv = u8::from(reg.hi() == 0);
        let b_inv = u8::from(rm_gp.hi() == 0);
        let v = vvvv.map_or(0x0f, |x| (!x.id()) & 0x0f);
        self.emit_u8(0xc4);
        self.emit_u8((r_inv << 7) | (1 << 6) | (b_inv << 5) | (map & 0x1f));
        self.emit_u8((u8::from(w) << 7) | (v << 3) | (pp & 0x03));
        self.emit_u8(op);
        self.modrm_reg(reg.lo(), rm_gp.lo());
    }

    /// Emits a 3-byte VEX 128-bit instruction with `reg = Gp`, `rm = Xmm` (e.g. `vpmovmskb`/`vmovmskps`/`vpextrw`).
    fn vex3_gp_xmm(&mut self, map: u8, pp: u8, w: bool, reg_gp: Gp, rm: Xmm, op: u8) {
        assert!(rm.id() < 16, "VEX 128-bit gp_xmm cannot encode Xmm16..31");
        let r_inv = u8::from(reg_gp.hi() == 0);
        let b_inv = u8::from(rm.hi() == 0);
        self.emit_u8(0xc4);
        self.emit_u8((r_inv << 7) | (1 << 6) | (b_inv << 5) | (map & 0x1f));
        self.emit_u8((u8::from(w) << 7) | (0x0f << 3) | (pp & 0x03));
        self.emit_u8(op);
        self.modrm_reg(reg_gp.lo(), rm.lo());
    }

    /// Emits a 3-byte VEX 256-bit (`L=1`) instruction with `reg = Gp`, `rm = Ymm` (e.g. `vpmovmskb r32, ymm`).
    fn vex3_gp_ymm(&mut self, map: u8, pp: u8, w: bool, reg_gp: Gp, rm: Xmm, op: u8) {
        assert!(rm.id() < 16, "VEX 256-bit gp_ymm cannot encode Xmm16..31");
        let r_inv = u8::from(reg_gp.hi() == 0);
        let b_inv = u8::from(rm.hi() == 0);
        self.emit_u8(0xc4);
        self.emit_u8((r_inv << 7) | (1 << 6) | (b_inv << 5) | (map & 0x1f));
        self.emit_u8((u8::from(w) << 7) | (0x0f << 3) | (1 << 2) | (pp & 0x03));
        self.emit_u8(op);
        self.modrm_reg(reg_gp.lo(), rm.lo());
    }

    /// Emits a 3-byte VEX 128-bit immediate shift (`VEX.128.66.0F.WIG op /reg_ext ib`).
    fn vex3_xmm_shift_imm(&mut self, op: u8, reg_ext: u8, dst: Xmm, src: Xmm, imm: u8) {
        assert!(
            dst.id() < 16 && src.id() < 16,
            "VEX 128-bit shift_imm cannot encode Xmm16..31"
        );
        let b_inv = u8::from(src.hi() == 0);
        let v = (!dst.id()) & 0x0f;
        self.emit_u8(0xc4);
        self.emit_u8((1 << 7) | (1 << 6) | (b_inv << 5) | 1);
        self.emit_u8((v << 3) | 1);
        self.emit_u8(op);
        self.modrm_reg(reg_ext, src.lo());
        self.emit_u8(imm);
    }

    /// Emits a 3-byte VEX 256-bit immediate shift (`VEX.256.66.0F.WIG op /reg_ext ib`).
    fn vex3_ymm_shift_imm(&mut self, op: u8, reg_ext: u8, dst: Xmm, src: Xmm, imm: u8) {
        assert!(
            dst.id() < 16 && src.id() < 16,
            "VEX 256-bit shift_imm cannot encode Xmm16..31"
        );
        let b_inv = u8::from(src.hi() == 0);
        let v = (!dst.id()) & 0x0f;
        self.emit_u8(0xc4);
        self.emit_u8((1 << 7) | (1 << 6) | (b_inv << 5) | 1);
        self.emit_u8((v << 3) | (1 << 2) | 1);
        self.emit_u8(op);
        self.modrm_reg(reg_ext, src.lo());
        self.emit_u8(imm);
    }

    /// Emits 128-bit VEX when all XMM operands are `< 16`, or 128-bit EVEX (`AVX-512VL`) when any operand is `Xmm16..Xmm31`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn vex_or_evex_rr(
        &mut self,
        map: u8,
        pp: u8,
        vex_w: bool,
        evex_w: bool,
        reg: Xmm,
        vvvv: Option<Xmm>,
        rm: Xmm,
        op: u8,
    ) {
        if reg.id() >= 16 || rm.id() >= 16 || vvvv.is_some_and(|x| x.id() >= 16) {
            self.evex_rr(map, pp, evex_w, 0, reg, vvvv, rm, op);
        } else {
            self.vex3_xmm_rr(map, pp, vex_w, reg, vvvv, rm, op);
        }
    }

    /// Emits 128-bit VEX memory op when all XMM operands are `< 16`, or 128-bit EVEX when any operand is `Xmm16..Xmm31`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn vex_or_evex_mem(
        &mut self,
        map: u8,
        pp: u8,
        vex_w: bool,
        evex_w: bool,
        disp8_scale: i32,
        reg: Xmm,
        vvvv: Option<Xmm>,
        mem: Mem,
        op: u8,
    ) {
        if reg.id() >= 16 || vvvv.is_some_and(|x| x.id() >= 16) {
            self.evex_mem(map, pp, evex_w, 0, disp8_scale, reg, vvvv, mem, op);
        } else {
            self.vex3_xmm_mem(map, pp, vex_w, reg, vvvv, mem, op);
        }
    }

    /// Emits 128-bit VEX RIP-relative op when all XMM operands are `< 16`, or 128-bit EVEX when any operand is `Xmm16..Xmm31`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn vex_or_evex_rip(
        &mut self,
        map: u8,
        pp: u8,
        vex_w: bool,
        evex_w: bool,
        reg: Xmm,
        vvvv: Option<Xmm>,
        op: u8,
        target: RelocTarget,
    ) {
        if reg.id() >= 16 || vvvv.is_some_and(|x| x.id() >= 16) {
            self.evex_rip(map, pp, evex_w, 0, reg, vvvv, op, target);
        } else {
            self.vex3_xmm_rip(map, pp, vex_w, reg, vvvv, op, target);
        }
    }

    /// Emits 128-bit VEX `reg=Xmm, rm=Gp` when all XMM operands are `< 16`, or 128-bit EVEX for `Xmm16..Xmm31`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn vex_or_evex_xmm_gp(
        &mut self,
        map: u8,
        pp: u8,
        w: bool,
        reg: Xmm,
        vvvv: Option<Xmm>,
        rm_gp: Gp,
        op: u8,
    ) {
        if reg.id() >= 16 || vvvv.is_some_and(|x| x.id() >= 16) {
            self.evex_xmm_gp(map, pp, w, reg, vvvv, rm_gp, op);
        } else {
            self.vex3_xmm_gp(map, pp, w, reg, vvvv, rm_gp, op);
        }
    }

    /// Emits 128-bit VEX `reg=Gp, rm=Xmm` when `rm < 16`, or 128-bit EVEX for `Xmm16..Xmm31`.
    pub(super) fn vex_or_evex_gp_xmm(
        &mut self,
        map: u8,
        pp: u8,
        w: bool,
        reg_gp: Gp,
        rm: Xmm,
        op: u8,
    ) {
        if rm.id() >= 16 {
            self.evex_gp_xmm(map, pp, w, reg_gp, rm, op);
        } else {
            self.vex3_gp_xmm(map, pp, w, reg_gp, rm, op);
        }
    }

    /// Emits 128-bit VEX immediate shift when both XMM operands are `< 16`, or 128-bit EVEX for `Xmm16..Xmm31`.
    fn vex_or_evex_xmm_shift_imm(
        &mut self,
        evex_w: bool,
        op: u8,
        reg_ext: u8,
        dst: Xmm,
        src: Xmm,
        imm: u8,
    ) {
        if dst.id() >= 16 || src.id() >= 16 {
            self.evex_xmm_shift_imm(evex_w, op, reg_ext, dst, src, imm);
        } else {
            self.vex3_xmm_shift_imm(op, reg_ext, dst, src, imm);
        }
    }

    // ---- AVX 128-bit 3-operand FP / SIMD instructions (L=0, auto-EVEX for Xmm16..Xmm31) ----

    pub fn vmovaps_rr(&mut self, dst: Xmm, src: Xmm) {
        if dst != src {
            self.vex_or_evex_rr(1, 0, false, false, dst, None, src, 0x28);
        }
    }
    pub fn vmovss_xm(&mut self, dst: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 2, false, false, 4, dst, None, mem, 0x10);
    }
    pub fn vmovss_mx(&mut self, mem: Mem, src: Xmm) {
        self.vex_or_evex_mem(1, 2, false, false, 4, src, None, mem, 0x11);
    }
    pub fn vmovsd_xm(&mut self, dst: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 3, false, true, 8, dst, None, mem, 0x10);
    }
    pub fn vmovsd_mx(&mut self, mem: Mem, src: Xmm) {
        self.vex_or_evex_mem(1, 3, false, true, 8, src, None, mem, 0x11);
    }
    pub fn vmovss_rip(&mut self, dst: Xmm, target: RelocTarget) {
        self.vex_or_evex_rip(1, 2, false, false, dst, None, 0x10, target);
    }
    pub fn vmovsd_rip(&mut self, dst: Xmm, target: RelocTarget) {
        self.vex_or_evex_rip(1, 3, false, true, dst, None, 0x10, target);
    }
    pub fn vmovdqu_rip(&mut self, dst: Xmm, target: RelocTarget) {
        self.vex_or_evex_rip(1, 2, false, false, dst, None, 0x6f, target);
    }
    pub fn vmovd_xr(&mut self, dst: Xmm, src: Gp) {
        self.vex_or_evex_xmm_gp(1, 1, false, dst, None, src, 0x6e);
    }
    pub fn vmovq_xr(&mut self, dst: Xmm, src: Gp) {
        self.vex_or_evex_xmm_gp(1, 1, true, dst, None, src, 0x6e);
    }
    pub fn vmovd_rx(&mut self, dst: Gp, src: Xmm) {
        self.vex_or_evex_xmm_gp(1, 1, false, src, None, dst, 0x7e);
    }
    pub fn vmovq_rx(&mut self, dst: Gp, src: Xmm) {
        self.vex_or_evex_xmm_gp(1, 1, true, src, None, dst, 0x7e);
    }
    pub fn vmovdqu_xm(&mut self, dst: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 2, false, false, 16, dst, None, mem, 0x6f);
    }
    pub fn vmovdqu_mx(&mut self, mem: Mem, src: Xmm) {
        self.vex_or_evex_mem(1, 2, false, false, 16, src, None, mem, 0x7f);
    }
    /// `vpshufd xmm, xmm, imm8` (`VEX.128.66.0F.WIG 70 /r ib` or `EVEX.128.66.0F.W0 70 /r ib`).
    pub fn vpshufd(&mut self, d: Xmm, s: Xmm, imm: u8) {
        self.vex_or_evex_rr(1, 1, false, false, d, None, s, 0x70);
        self.emit_u8(imm);
    }
    pub fn vaddps_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 0, false, false, d, Some(a), b, 0x58);
    }
    pub fn vsubps_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 0, false, false, d, Some(a), b, 0x5c);
    }
    pub fn vmulps_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 0, false, false, d, Some(a), b, 0x59);
    }
    pub fn vdivps_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 0, false, false, d, Some(a), b, 0x5e);
    }
    pub fn vminps_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 0, false, false, d, Some(a), b, 0x5d);
    }
    pub fn vmaxps_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 0, false, false, d, Some(a), b, 0x5f);
    }
    pub fn vaddps_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 0, false, false, 16, d, Some(a), mem, 0x58);
    }
    pub fn vsubps_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 0, false, false, 16, d, Some(a), mem, 0x5c);
    }
    pub fn vmulps_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 0, false, false, 16, d, Some(a), mem, 0x59);
    }
    pub fn vdivps_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 0, false, false, 16, d, Some(a), mem, 0x5e);
    }
    pub fn vminps_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 0, false, false, 16, d, Some(a), mem, 0x5d);
    }
    pub fn vmaxps_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 0, false, false, 16, d, Some(a), mem, 0x5f);
    }
    pub fn vsqrtps_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(1, 0, false, false, d, None, s, 0x51);
    }
    pub fn vsqrtpd_yy(&mut self, dst: Xmm, src: Xmm) {
        self.vex3_ymm_rr(1, 1, false, dst, None, src, 0x51);
    }
    pub fn vsqrtpd_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(1, 1, false, true, d, None, s, 0x51);
    }
    pub fn vcmpps_xxxi(&mut self, d: Xmm, a: Xmm, b: Xmm, pred: u8) {
        self.vex3_xmm_rr(1, 0, false, d, Some(a), b, 0xc2);
        self.emit_u8(pred);
    }
    pub fn vcmppd_xxxi(&mut self, d: Xmm, a: Xmm, b: Xmm, pred: u8) {
        self.vex3_xmm_rr(1, 1, false, d, Some(a), b, 0xc2);
        self.emit_u8(pred);
    }
    pub fn vandps_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 0, false, false, d, Some(a), b, 0x54);
    }
    pub fn vandnps_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 0, false, false, d, Some(a), b, 0x55);
    }
    pub fn vorps_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 0, false, false, d, Some(a), b, 0x56);
    }
    pub fn vxorps_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 0, false, false, d, Some(a), b, 0x57);
    }
    pub fn vandps_xx_rip(&mut self, d: Xmm, a: Xmm, target: RelocTarget) {
        self.vex_or_evex_rip(1, 0, false, false, d, Some(a), 0x54, target);
    }
    pub fn vxorps_xx_rip(&mut self, d: Xmm, a: Xmm, target: RelocTarget) {
        self.vex_or_evex_rip(1, 0, false, false, d, Some(a), 0x57, target);
    }
    pub fn vandpd_xx_rip(&mut self, d: Xmm, a: Xmm, target: RelocTarget) {
        self.vex_or_evex_rip(1, 1, false, true, d, Some(a), 0x54, target);
    }
    pub fn vxorpd_xx_rip(&mut self, d: Xmm, a: Xmm, target: RelocTarget) {
        self.vex_or_evex_rip(1, 1, false, true, d, Some(a), 0x57, target);
    }
    pub fn vroundps_xxi(&mut self, d: Xmm, s: Xmm, mode: u8) {
        self.vex3_xmm_rr(3, 1, false, d, None, s, 0x08);
        self.emit_u8(mode);
    }
    pub fn vroundpd_xxi(&mut self, d: Xmm, s: Xmm, mode: u8) {
        self.vex3_xmm_rr(3, 1, false, d, None, s, 0x09);
        self.emit_u8(mode);
    }
    pub fn vcvtdq2ps_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(1, 0, false, false, d, None, s, 0x5b);
    }
    pub fn vcvttps2dq_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(1, 2, false, false, d, None, s, 0x5b);
    }
    pub fn vcvtdq2pd_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(1, 2, false, false, d, None, s, 0xe6);
    }
    pub fn vcvttpd2dq_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(1, 1, false, true, d, None, s, 0xe6);
    }
    pub fn vcvtps2pd_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(1, 0, false, false, d, None, s, 0x5a);
    }
    pub fn vcvtpd2ps_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(1, 1, false, true, d, None, s, 0x5a);
    }
    pub fn vaddpd_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 1, false, true, 16, d, Some(a), mem, 0x58);
    }
    pub fn vsubpd_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 1, false, true, 16, d, Some(a), mem, 0x5c);
    }
    pub fn vmulpd_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 1, false, true, 16, d, Some(a), mem, 0x59);
    }
    pub fn vdivpd_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 1, false, true, 16, d, Some(a), mem, 0x5e);
    }
    pub fn vminpd_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 1, false, true, 16, d, Some(a), mem, 0x5d);
    }
    pub fn vmaxpd_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 1, false, true, 16, d, Some(a), mem, 0x5f);
    }
    // VEX/EVEX 128-bit integer arithmetic / bitwise / cmp / shuffle / broadcast / shift
    pub fn vpand_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xdb);
    }
    pub fn vpandn_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xdf);
    }
    pub fn vpor_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xeb);
    }
    pub fn vpxor_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xef);
    }
    pub fn vpand_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 1, false, false, 16, d, Some(a), mem, 0xdb);
    }
    pub fn vpandn_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 1, false, false, 16, d, Some(a), mem, 0xdf);
    }
    pub fn vpor_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 1, false, false, 16, d, Some(a), mem, 0xeb);
    }
    pub fn vpxor_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 1, false, false, 16, d, Some(a), mem, 0xef);
    }
    pub fn vpaddb_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xfc);
    }
    pub fn vpaddw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xfd);
    }
    pub fn vpaddd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xfe);
    }
    pub fn vpaddq_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, true, d, Some(a), b, 0xd4);
    }
    pub fn vpaddb_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 1, false, false, 16, d, Some(a), mem, 0xfc);
    }
    pub fn vpaddw_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 1, false, false, 16, d, Some(a), mem, 0xfd);
    }
    pub fn vpaddd_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 1, false, false, 16, d, Some(a), mem, 0xfe);
    }
    pub fn vpaddq_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 1, false, true, 16, d, Some(a), mem, 0xd4);
    }
    pub fn vpsubb_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xf8);
    }
    pub fn vpsubw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xf9);
    }
    pub fn vpsubd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xfa);
    }
    pub fn vpsubq_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, true, d, Some(a), b, 0xfb);
    }
    pub fn vpsubb_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 1, false, false, 16, d, Some(a), mem, 0xf8);
    }
    pub fn vpsubw_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 1, false, false, 16, d, Some(a), mem, 0xf9);
    }
    pub fn vpsubd_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 1, false, false, 16, d, Some(a), mem, 0xfa);
    }
    pub fn vpsubq_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 1, false, true, 16, d, Some(a), mem, 0xfb);
    }
    pub fn vpaddsb_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xec);
    }
    pub fn vpaddsw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xed);
    }
    pub fn vpaddusb_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xdc);
    }
    pub fn vpaddusw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xdd);
    }
    pub fn vpsubsb_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xe8);
    }
    pub fn vpsubsw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xe9);
    }
    pub fn vpsubusb_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xd8);
    }
    pub fn vpsubusw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xd9);
    }
    pub fn vpmullw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xd5);
    }
    pub fn vpmullw_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 1, false, false, 16, d, Some(a), mem, 0xd5);
    }
    pub fn vpmulld_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, Some(a), b, 0x40);
    }
    pub fn vpmulld_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(2, 1, false, false, 16, d, Some(a), mem, 0x40);
    }
    pub fn vpmuldq_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(2, 1, false, true, d, Some(a), b, 0x28);
    }
    pub fn vpmuludq_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, true, d, Some(a), b, 0xf4);
    }
    pub fn vpmulhrsw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, Some(a), b, 0x0b);
    }
    pub fn vpmaddwd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xf5);
    }
    pub fn vpmaddubsw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, Some(a), b, 0x04);
    }
    pub fn vpsadbw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xf6);
    }
    pub fn vpminsb_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, Some(a), b, 0x38);
    }
    pub fn vpminub_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xda);
    }
    pub fn vpminsw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xea);
    }
    pub fn vpminuw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, Some(a), b, 0x3a);
    }
    pub fn vpminsd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, Some(a), b, 0x39);
    }
    pub fn vpminud_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, Some(a), b, 0x3b);
    }
    pub fn vpmaxsb_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, Some(a), b, 0x3c);
    }
    pub fn vpmaxub_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xde);
    }
    pub fn vpmaxsw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xee);
    }
    pub fn vpmaxuw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, Some(a), b, 0x3e);
    }
    pub fn vpmaxsd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, Some(a), b, 0x3d);
    }
    pub fn vpmaxud_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, Some(a), b, 0x3f);
    }
    pub fn vpavgb_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xe0);
    }
    pub fn vpavgw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0xe3);
    }
    pub fn vpabsb_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, None, s, 0x1c);
    }
    pub fn vpabsw_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, None, s, 0x1d);
    }
    pub fn vpabsd_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, None, s, 0x1e);
    }
    pub fn vpcmpeqb_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_xmm_rr(1, 1, false, d, Some(a), b, 0x74);
    }
    pub fn vpcmpeqw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_xmm_rr(1, 1, false, d, Some(a), b, 0x75);
    }
    pub fn vpcmpeqd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_xmm_rr(1, 1, false, d, Some(a), b, 0x76);
    }
    pub fn vpcmpeqq_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_xmm_rr(2, 1, false, d, Some(a), b, 0x29);
    }
    pub fn vpcmpgtb_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_xmm_rr(1, 1, false, d, Some(a), b, 0x64);
    }
    pub fn vpcmpgtw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_xmm_rr(1, 1, false, d, Some(a), b, 0x65);
    }
    pub fn vpcmpgtd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_xmm_rr(1, 1, false, d, Some(a), b, 0x66);
    }
    pub fn vpcmpgtq_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex3_xmm_rr(2, 1, false, d, Some(a), b, 0x37);
    }
    pub fn vpacksswb_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0x63);
    }
    pub fn vpackuswb_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0x67);
    }
    pub fn vpackssdw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0x6b);
    }
    pub fn vpackusdw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, Some(a), b, 0x2b);
    }
    pub fn vpmovsxbw_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, None, s, 0x20);
    }
    pub fn vpmovzxbw_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, None, s, 0x30);
    }
    pub fn vpmovzxbd_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, None, s, 0x31);
    }
    pub fn vpmovsxwd_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, None, s, 0x23);
    }
    pub fn vpmovzxwd_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, None, s, 0x33);
    }
    pub fn vpmovsxdq_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, None, s, 0x25);
    }
    pub fn vpmovzxdq_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, None, s, 0x35);
    }
    pub fn vpmovsxbw_xm(&mut self, d: Xmm, mem: Mem) {
        self.vex_or_evex_mem(2, 1, false, false, 8, d, None, mem, 0x20);
    }
    pub fn vpmovzxbw_xm(&mut self, d: Xmm, mem: Mem) {
        self.vex_or_evex_mem(2, 1, false, false, 8, d, None, mem, 0x30);
    }
    pub fn vpmovsxwd_xm(&mut self, d: Xmm, mem: Mem) {
        self.vex_or_evex_mem(2, 1, false, false, 8, d, None, mem, 0x23);
    }
    pub fn vpmovzxwd_xm(&mut self, d: Xmm, mem: Mem) {
        self.vex_or_evex_mem(2, 1, false, false, 8, d, None, mem, 0x33);
    }
    pub fn vpmovsxdq_xm(&mut self, d: Xmm, mem: Mem) {
        self.vex_or_evex_mem(2, 1, false, false, 8, d, None, mem, 0x25);
    }
    pub fn vpmovzxdq_xm(&mut self, d: Xmm, mem: Mem) {
        self.vex_or_evex_mem(2, 1, false, false, 8, d, None, mem, 0x35);
    }
    pub fn vunpcklps_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 0, false, false, d, Some(a), b, 0x14);
    }
    pub fn vunpckhps_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 0, false, false, d, Some(a), b, 0x15);
    }
    pub fn vunpcklpd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, true, d, Some(a), b, 0x14);
    }
    pub fn vunpckhpd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, true, d, Some(a), b, 0x15);
    }
    pub fn vshufps_xxxi(&mut self, d: Xmm, a: Xmm, b: Xmm, imm: u8) {
        self.vex_or_evex_rr(1, 0, false, false, d, Some(a), b, 0xc6);
        self.emit_u8(imm);
    }
    pub fn vshufpd_xxxi(&mut self, d: Xmm, a: Xmm, b: Xmm, imm: u8) {
        self.vex_or_evex_rr(1, 1, false, true, d, Some(a), b, 0xc6);
        self.emit_u8(imm);
    }
    pub fn vpunpcklbw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0x60);
    }
    pub fn vpunpckhbw_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0x68);
    }
    pub fn vpunpcklwd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0x61);
    }
    pub fn vpunpckhwd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0x69);
    }
    pub fn vpunpckldq_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0x62);
    }
    pub fn vpunpckhdq_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), b, 0x6a);
    }
    pub fn vpunpcklqdq_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, true, d, Some(a), b, 0x6c);
    }
    pub fn vpunpckhqdq_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, true, d, Some(a), b, 0x6d);
    }
    pub fn vpalignr_xxxi(&mut self, d: Xmm, hi: Xmm, lo: Xmm, imm: u8) {
        self.vex_or_evex_rr(3, 1, false, false, d, Some(hi), lo, 0x0f);
        self.emit_u8(imm);
    }
    pub fn vpshufb_xxx(&mut self, d: Xmm, a: Xmm, mask: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, Some(a), mask, 0x00);
    }
    pub fn vpshufb_xx_rip(&mut self, d: Xmm, a: Xmm, target: RelocTarget) {
        self.vex_or_evex_rip(2, 1, false, false, d, Some(a), 0x00, target);
    }
    pub fn vpaddusb_xx_rip(&mut self, d: Xmm, a: Xmm, target: RelocTarget) {
        self.vex_or_evex_rip(1, 1, false, false, d, Some(a), 0xdc, target);
    }
    pub fn vpand_xx_rip(&mut self, d: Xmm, a: Xmm, target: RelocTarget) {
        self.vex_or_evex_rip(1, 1, false, false, d, Some(a), 0xdb, target);
    }
    pub fn vmulps_xx_rip(&mut self, d: Xmm, a: Xmm, target: RelocTarget) {
        self.vex_or_evex_rip(1, 0, false, false, d, Some(a), 0x59, target);
    }
    pub fn vbroadcastss_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, None, s, 0x18);
    }
    pub fn vbroadcastss_xm(&mut self, d: Xmm, mem: Mem) {
        self.vex_or_evex_mem(2, 1, false, false, 4, d, None, mem, 0x18);
    }
    pub fn vpbroadcastb_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, None, s, 0x78);
    }
    pub fn vpbroadcastb_xm(&mut self, d: Xmm, mem: Mem) {
        self.vex_or_evex_mem(2, 1, false, false, 1, d, None, mem, 0x78);
    }
    pub fn vpbroadcastw_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, None, s, 0x79);
    }
    pub fn vpbroadcastw_xm(&mut self, d: Xmm, mem: Mem) {
        self.vex_or_evex_mem(2, 1, false, false, 2, d, None, mem, 0x79);
    }
    pub fn vpbroadcastd_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(2, 1, false, false, d, None, s, 0x58);
    }
    pub fn vpbroadcastd_xm(&mut self, d: Xmm, mem: Mem) {
        self.vex_or_evex_mem(2, 1, false, false, 4, d, None, mem, 0x58);
    }
    pub fn vpbroadcastq_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(2, 1, false, true, d, None, s, 0x59);
    }
    pub fn vmovddup_xx(&mut self, d: Xmm, s: Xmm) {
        self.vex_or_evex_rr(1, 3, false, true, d, None, s, 0x12);
    }
    pub fn vmovddup_xm(&mut self, d: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 3, false, true, 8, d, None, mem, 0x12);
    }
    pub fn vpsllw_xxx(&mut self, d: Xmm, a: Xmm, cnt: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), cnt, 0xf1);
    }
    pub fn vpsrlw_xxx(&mut self, d: Xmm, a: Xmm, cnt: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), cnt, 0xd1);
    }
    pub fn vpsraw_xxx(&mut self, d: Xmm, a: Xmm, cnt: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), cnt, 0xe1);
    }
    pub fn vpslld_xxx(&mut self, d: Xmm, a: Xmm, cnt: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), cnt, 0xf2);
    }
    pub fn vpsrld_xxx(&mut self, d: Xmm, a: Xmm, cnt: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), cnt, 0xd2);
    }
    pub fn vpsrad_xxx(&mut self, d: Xmm, a: Xmm, cnt: Xmm) {
        self.vex_or_evex_rr(1, 1, false, false, d, Some(a), cnt, 0xe2);
    }
    pub fn vpsllq_xxx(&mut self, d: Xmm, a: Xmm, cnt: Xmm) {
        self.vex_or_evex_rr(1, 1, false, true, d, Some(a), cnt, 0xf3);
    }
    pub fn vpsrlq_xxx(&mut self, d: Xmm, a: Xmm, cnt: Xmm) {
        self.vex_or_evex_rr(1, 1, false, true, d, Some(a), cnt, 0xd3);
    }
    pub fn vpsllw_xxi(&mut self, d: Xmm, s: Xmm, imm: u8) {
        self.vex_or_evex_xmm_shift_imm(false, 0x71, 6, d, s, imm);
    }
    pub fn vpsrlw_xxi(&mut self, d: Xmm, s: Xmm, imm: u8) {
        self.vex_or_evex_xmm_shift_imm(false, 0x71, 2, d, s, imm);
    }
    pub fn vpsraw_xxi(&mut self, d: Xmm, s: Xmm, imm: u8) {
        self.vex_or_evex_xmm_shift_imm(false, 0x71, 4, d, s, imm);
    }
    pub fn vpslld_xxi(&mut self, d: Xmm, s: Xmm, imm: u8) {
        self.vex_or_evex_xmm_shift_imm(false, 0x72, 6, d, s, imm);
    }
    pub fn vpsrld_xxi(&mut self, d: Xmm, s: Xmm, imm: u8) {
        self.vex_or_evex_xmm_shift_imm(false, 0x72, 2, d, s, imm);
    }
    pub fn vpsrad_xxi(&mut self, d: Xmm, s: Xmm, imm: u8) {
        self.vex_or_evex_xmm_shift_imm(false, 0x72, 4, d, s, imm);
    }
    pub fn vpsllq_xxi(&mut self, d: Xmm, s: Xmm, imm: u8) {
        self.vex_or_evex_xmm_shift_imm(true, 0x73, 6, d, s, imm);
    }
    pub fn vpsrlq_xxi(&mut self, d: Xmm, s: Xmm, imm: u8) {
        self.vex_or_evex_xmm_shift_imm(true, 0x73, 2, d, s, imm);
    }
    pub fn vpsrldq_xxi(&mut self, d: Xmm, s: Xmm, imm_bytes: u8) {
        self.vex_or_evex_xmm_shift_imm(false, 0x73, 3, d, s, imm_bytes);
    }
    pub fn vptest(&mut self, a: Xmm, b: Xmm) {
        self.vex3_xmm_rr(2, 1, false, a, None, b, 0x17);
    }
    pub fn vpmovmskb(&mut self, dst: Gp, src: Xmm) {
        self.vex3_gp_xmm(1, 1, false, dst, src, 0xd7);
    }
    pub fn vmovmskps(&mut self, dst: Gp, src: Xmm) {
        self.vex3_gp_xmm(1, 0, false, dst, src, 0x50);
    }
    pub fn vmovmskpd(&mut self, dst: Gp, src: Xmm) {
        self.vex3_gp_xmm(1, 1, false, dst, src, 0x50);
    }
    pub fn vpinsrb(&mut self, d: Xmm, v: Xmm, src: Gp, lane: u8) {
        self.vex_or_evex_xmm_gp(3, 1, false, d, Some(v), src, 0x20);
        self.emit_u8(lane & 15);
    }
    pub fn vpinsrw(&mut self, d: Xmm, v: Xmm, src: Gp, lane: u8) {
        self.vex_or_evex_xmm_gp(1, 1, false, d, Some(v), src, 0xc4);
        self.emit_u8(lane & 7);
    }
    pub fn vpinsrd(&mut self, d: Xmm, v: Xmm, src: Gp, lane: u8) {
        self.vex_or_evex_xmm_gp(3, 1, false, d, Some(v), src, 0x22);
        self.emit_u8(lane & 3);
    }
    pub fn vpinsrq(&mut self, d: Xmm, v: Xmm, src: Gp, lane: u8) {
        self.vex_or_evex_xmm_gp(3, 1, true, d, Some(v), src, 0x22);
        self.emit_u8(lane & 1);
    }
    pub fn vpextrb(&mut self, dst: Gp, src: Xmm, lane: u8) {
        self.vex_or_evex_xmm_gp(3, 1, false, src, None, dst, 0x14);
        self.emit_u8(lane & 15);
    }
    pub fn vpextrw(&mut self, dst: Gp, src: Xmm, lane: u8) {
        self.vex_or_evex_gp_xmm(1, 1, false, dst, src, 0xc5);
        self.emit_u8(lane & 7);
    }
    pub fn vpextrd(&mut self, dst: Gp, src: Xmm, lane: u8) {
        self.vex_or_evex_xmm_gp(3, 1, false, src, None, dst, 0x16);
        self.emit_u8(lane & 3);
    }
    pub fn vpextrq(&mut self, dst: Gp, src: Xmm, lane: u8) {
        self.vex_or_evex_xmm_gp(3, 1, true, src, None, dst, 0x16);
        self.emit_u8(lane & 1);
    }
    pub fn vaddss_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 2, false, false, d, Some(a), b, 0x58);
    }
    pub fn vsubss_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 2, false, false, d, Some(a), b, 0x5c);
    }
    pub fn vmulss_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 2, false, false, d, Some(a), b, 0x59);
    }
    pub fn vdivss_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 2, false, false, d, Some(a), b, 0x5e);
    }
    pub fn vaddss_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 2, false, false, 4, d, Some(a), mem, 0x58);
    }
    pub fn vsubss_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 2, false, false, 4, d, Some(a), mem, 0x5c);
    }
    pub fn vmulss_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 2, false, false, 4, d, Some(a), mem, 0x59);
    }
    pub fn vdivss_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 2, false, false, 4, d, Some(a), mem, 0x5e);
    }
    pub fn vaddsd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 3, false, true, d, Some(a), b, 0x58);
    }
    pub fn vsubsd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 3, false, true, d, Some(a), b, 0x5c);
    }
    pub fn vmulsd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 3, false, true, d, Some(a), b, 0x59);
    }
    pub fn vdivsd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 3, false, true, d, Some(a), b, 0x5e);
    }
    pub fn vaddsd_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 3, false, true, 8, d, Some(a), mem, 0x58);
    }
    pub fn vsubsd_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 3, false, true, 8, d, Some(a), mem, 0x5c);
    }
    pub fn vmulsd_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 3, false, true, 8, d, Some(a), mem, 0x59);
    }
    pub fn vdivsd_xxm(&mut self, d: Xmm, a: Xmm, mem: Mem) {
        self.vex_or_evex_mem(1, 3, false, true, 8, d, Some(a), mem, 0x5e);
    }
    pub fn vaddpd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, true, d, Some(a), b, 0x58);
    }
    pub fn vsubpd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, true, d, Some(a), b, 0x5c);
    }
    pub fn vmulpd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, true, d, Some(a), b, 0x59);
    }
    pub fn vdivpd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, true, d, Some(a), b, 0x5e);
    }
    pub fn vminpd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, true, d, Some(a), b, 0x5d);
    }
    pub fn vmaxpd_xxx(&mut self, d: Xmm, a: Xmm, b: Xmm) {
        self.vex_or_evex_rr(1, 1, false, true, d, Some(a), b, 0x5f);
    }

    // ---- AVX2 256-bit YMM byte-stencil & f64x4 instructions ----

    /// `vpbroadcastw ymm, xmm` (`VEX.256.66.0F38.W0 79 /r`).
    pub fn vpbroadcastw_yx(&mut self, dst: Xmm, src: Xmm) {
        self.vex3_ymm_rr(2, 1, false, dst, None, src, 0x79);
    }
    /// `vpmovzxbw ymm, m128` (`VEX.256.66.0F38.WIG 30 /r`).
    pub fn vpmovzxbw_ym(&mut self, dst: Xmm, mem: Mem) {
        self.vex3_ymm_mem(2, 1, false, dst, None, mem, 0x30);
    }
    /// `vpaddw ymm, ymm, ymm` (`VEX.256.66.0F.WIG FD /r`).
    pub fn vpaddw_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 1, false, dst, Some(a), b, 0xfd);
    }
    /// `vpmulhuw ymm, ymm, ymm` (`VEX.256.66.0F.WIG E4 /r`).
    pub fn vpmulhuw_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 1, false, dst, Some(a), b, 0xe4);
    }
    /// `vpsrlw ymm, ymm, imm8` (`VEX.256.66.0F.WIG 71 /2 ib`).
    pub fn vpsrlw_yyi(&mut self, dst: Xmm, src: Xmm, imm: u8) {
        self.vex3_ymm_shift_imm(0x71, 2, dst, src, imm);
    }
    /// `vpackuswb ymm, ymm, ymm` (`VEX.256.66.0F.WIG 67 /r`).
    pub fn vpackuswb_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 1, false, dst, Some(a), b, 0x67);
    }
    /// `vpermq ymm, ymm, imm8` (`VEX.256.66.0F3A.W1 00 /r ib`).
    pub fn vpermq_yyi(&mut self, dst: Xmm, src: Xmm, imm: u8) {
        self.vex3_ymm_rr(3, 1, true, dst, None, src, 0x00);
        self.emit_u8(imm);
    }
    /// `vbroadcastsd ymm, xmm` (`VEX.256.66.0F38.W0 19 /r`).
    pub fn vbroadcastsd_yx(&mut self, dst: Xmm, src: Xmm) {
        self.vex3_ymm_rr(2, 1, false, dst, None, src, 0x19);
    }
    /// `vmovupd ymm, m256` (`VEX.256.66.0F.WIG 10 /r`).
    pub fn vmovupd_ym(&mut self, dst: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 1, false, dst, None, mem, 0x10);
    }
    /// `vmovupd m256, ymm` (`VEX.256.66.0F.WIG 11 /r`).
    pub fn vmovupd_my(&mut self, mem: Mem, src: Xmm) {
        self.vex3_ymm_mem(1, 1, false, src, None, mem, 0x11);
    }
    pub fn vaddpd_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 1, false, dst, Some(a), mem, 0x58);
    }
    pub fn vsubpd_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 1, false, dst, Some(a), mem, 0x5c);
    }
    pub fn vmulpd_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 1, false, dst, Some(a), mem, 0x59);
    }
    pub fn vdivpd_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 1, false, dst, Some(a), mem, 0x5e);
    }
    pub fn vaddpd_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 1, false, dst, Some(a), b, 0x58);
    }
    pub fn vsubpd_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 1, false, dst, Some(a), b, 0x5c);
    }
    pub fn vmulpd_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 1, false, dst, Some(a), b, 0x59);
    }
    pub fn vdivpd_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 1, false, dst, Some(a), b, 0x5e);
    }

    /// `vzeroupper` (`C5 F8 77`): clears upper 128 bits of all YMM0..YMM15, eliminating AVX-SSE stalls.
    pub fn vzeroupper(&mut self) {
        self.emit_u8(0xc5);
        self.emit_u8(0xf8);
        self.emit_u8(0x77);
    }

    // ---- Additional AVX2 256-bit YMM vector encoders (`x64-v3`) ----

    pub fn vbroadcastss_yx(&mut self, dst: Xmm, src: Xmm) {
        self.vex3_ymm_rr(2, 1, false, dst, None, src, 0x18);
    }
    pub fn vpbroadcastd_yx(&mut self, dst: Xmm, src: Xmm) {
        self.vex3_ymm_rr(2, 1, false, dst, None, src, 0x58);
    }
    pub fn vpbroadcastq_yx(&mut self, dst: Xmm, src: Xmm) {
        self.vex3_ymm_rr(2, 1, false, dst, None, src, 0x59);
    }
    /// `vpmovzxdq ymm, xmm` (`VEX.256.66.0F38.WIG 35 /r`).
    pub fn vpmovzxdq_yx(&mut self, dst: Xmm, src: Xmm) {
        self.vex3_ymm_rr(2, 1, false, dst, None, src, 0x35);
    }
    pub fn vmovups_ym(&mut self, dst: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 0, false, dst, None, mem, 0x10);
    }
    pub fn vmovups_my(&mut self, mem: Mem, src: Xmm) {
        self.vex3_ymm_mem(1, 0, false, src, None, mem, 0x11);
    }
    pub fn vaddps_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 0, false, dst, Some(a), b, 0x58);
    }
    pub fn vsubps_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 0, false, dst, Some(a), b, 0x5c);
    }
    pub fn vmulps_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 0, false, dst, Some(a), b, 0x59);
    }
    pub fn vdivps_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 0, false, dst, Some(a), b, 0x5e);
    }
    pub fn vmovaps_yy(&mut self, dst: Xmm, src: Xmm) {
        if dst != src {
            self.vex3_ymm_rr(1, 0, false, dst, None, src, 0x28);
        }
    }
    pub fn vsqrtps_yy(&mut self, dst: Xmm, src: Xmm) {
        self.vex3_ymm_rr(1, 0, false, dst, None, src, 0x51);
    }
    pub fn vcvtdq2ps_yy(&mut self, dst: Xmm, src: Xmm) {
        self.vex3_ymm_rr(1, 0, false, dst, None, src, 0x5b);
    }
    pub fn vcmpps_yyyi(&mut self, dst: Xmm, a: Xmm, b: Xmm, pred: u8) {
        self.vex3_ymm_rr(1, 0, false, dst, Some(a), b, 0xc2);
        self.emit_u8(pred);
    }
    pub fn vpcmpgtd_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 1, false, dst, Some(a), b, 0x66);
    }
    pub fn vptest_yy(&mut self, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(2, 1, false, a, None, b, 0x17);
    }
    pub fn vaddps_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 0, false, dst, Some(a), mem, 0x58);
    }
    pub fn vsubps_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 0, false, dst, Some(a), mem, 0x5c);
    }
    pub fn vmulps_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 0, false, dst, Some(a), mem, 0x59);
    }
    pub fn vdivps_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 0, false, dst, Some(a), mem, 0x5e);
    }
    pub fn vpaddd_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 1, false, dst, Some(a), b, 0xfe);
    }
    pub fn vpsubd_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 1, false, dst, Some(a), b, 0xfa);
    }
    pub fn vpmulld_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(2, 1, false, dst, Some(a), b, 0x40);
    }
    pub fn vpand_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 1, false, dst, Some(a), b, 0xdb);
    }
    pub fn vpor_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 1, false, dst, Some(a), b, 0xeb);
    }
    /// `vinserti128 ymm, ymm, xmm, imm8` (`VEX.256.66.0F3A.W0 38 /r ib`).
    pub fn vinserti128_yyx(&mut self, dst: Xmm, src_lo: Xmm, src_hi: Xmm, imm: u8) {
        self.vex3_ymm_rr(3, 1, false, dst, Some(src_lo), src_hi, 0x38);
        self.emit_u8(imm & 1);
    }
    /// `vpcmpeqb ymm, ymm, m256` (`VEX.256.66.0F.WIG 74 /r`).
    pub fn vpcmpeqb_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 1, false, dst, Some(a), mem, 0x74);
    }
    /// `vpminub ymm, ymm, ymm` (`VEX.256.66.0F.WIG DA /r`).
    pub fn vpminub_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 1, false, dst, Some(a), b, 0xda);
    }
    /// `vpmaxub ymm, ymm, ymm` (`VEX.256.66.0F.WIG DE /r`).
    pub fn vpmaxub_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 1, false, dst, Some(a), b, 0xde);
    }
    /// `vpmovmskb r32, ymm` (`VEX.256.66.0F.WIG D7 /r`).
    pub fn vpmovmskb_ymm(&mut self, dst: Gp, src: Xmm) {
        self.vex3_gp_ymm(1, 1, false, dst, src, 0xd7);
    }
    pub fn vpsubq_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 1, false, dst, Some(a), b, 0xfb);
    }
    pub fn vpaddd_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 1, false, dst, Some(a), mem, 0xfe);
    }
    pub fn vpsubd_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 1, false, dst, Some(a), mem, 0xfa);
    }
    pub fn vpmulld_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(2, 1, false, dst, Some(a), mem, 0x40);
    }
    pub fn vpand_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 1, false, dst, Some(a), mem, 0xdb);
    }
    pub fn vpor_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 1, false, dst, Some(a), mem, 0xeb);
    }
    pub fn vpxor_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 1, false, dst, Some(a), mem, 0xef);
    }
    pub fn vpaddq_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 1, false, dst, Some(a), mem, 0xd4);
    }
    pub fn vpsubq_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(1, 1, false, dst, Some(a), mem, 0xfb);
    }
    /// `vfmadd231ps ymm, ymm, ymm` (`VEX.256.66.0F38.W0 B8 /r`).
    pub fn vfmadd231ps_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(2, 1, false, dst, Some(a), b, 0xb8);
    }
    /// `vfmadd231ps ymm, ymm, m256` (`VEX.256.66.0F38.W0 B8 /r`).
    pub fn vfmadd231ps_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(2, 1, false, dst, Some(a), mem, 0xb8);
    }
    /// `vfnmadd231ps ymm, ymm, ymm` (`VEX.256.66.0F38.W0 BC /r`).
    pub fn vfnmadd231ps_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(2, 1, false, dst, Some(a), b, 0xbc);
    }
    /// `vfnmadd231ps ymm, ymm, m256` (`VEX.256.66.0F38.W0 BC /r`).
    pub fn vfnmadd231ps_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(2, 1, false, dst, Some(a), mem, 0xbc);
    }
    /// `vfmadd231pd ymm, ymm, ymm` (`VEX.256.66.0F38.W1 B8 /r`).
    pub fn vfmadd231pd_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(2, 1, true, dst, Some(a), b, 0xb8);
    }
    /// `vfmadd231pd ymm, ymm, m256` (`VEX.256.66.0F38.W1 B8 /r`).
    pub fn vfmadd231pd_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(2, 1, true, dst, Some(a), mem, 0xb8);
    }
    /// `vfnmadd231pd ymm, ymm, ymm` (`VEX.256.66.0F38.W1 BC /r`).
    pub fn vfnmadd231pd_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(2, 1, true, dst, Some(a), b, 0xbc);
    }
    /// `vfnmadd231pd ymm, ymm, m256` (`VEX.256.66.0F38.W1 BC /r`).
    pub fn vfnmadd231pd_yym(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.vex3_ymm_mem(2, 1, true, dst, Some(a), mem, 0xbc);
    }
    /// `vinsertf128 ymm, ymm, xmm, imm8` (`VEX.256.66.0F3A.W0 18 /r ib`).
    pub fn vinsertf128_yyx(&mut self, dst: Xmm, a: Xmm, b: Xmm, imm: u8) {
        self.vex3_ymm_rr(3, 1, false, dst, Some(a), b, 0x18);
        self.emit_u8(imm & 1);
    }
    /// `vcmpeqps ymm, ymm, ymm` (`VEX.256.0F.WIG C2 /r 00`).
    pub fn vcmpeqps_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 0, false, dst, Some(a), b, 0xc2);
        self.emit_u8(0);
    }
    /// `vcmpeqpd ymm, ymm, ymm` (`VEX.256.66.0F.WIG C2 /r 00`).
    pub fn vcmpeqpd_yyy(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex3_ymm_rr(1, 1, false, dst, Some(a), b, 0xc2);
        self.emit_u8(0);
    }
    /// `vblendvps ymm, ymm, ymm, ymm` (`VEX.256.66.0F3A.W0 4A /r /is4`).
    pub fn vblendvps_yyyy(&mut self, dst: Xmm, a: Xmm, b: Xmm, mask: Xmm) {
        assert!(mask.id() < 16);
        self.vex3_ymm_rr(3, 1, false, dst, Some(a), b, 0x4a);
        self.emit_u8(mask.id() << 4);
    }
    /// `vblendvpd ymm, ymm, ymm, ymm` (`VEX.256.66.0F3A.W0 4B /r /is4`).
    pub fn vblendvpd_yyyy(&mut self, dst: Xmm, a: Xmm, b: Xmm, mask: Xmm) {
        assert!(mask.id() < 16);
        self.vex3_ymm_rr(3, 1, false, dst, Some(a), b, 0x4b);
        self.emit_u8(mask.id() << 4);
    }
    /// `vblendvps xmm, xmm, xmm, xmm` (`VEX.128.66.0F3A.W0 4A /r /is4`).
    pub fn vblendvps_xxxx(&mut self, dst: Xmm, a: Xmm, b: Xmm, mask: Xmm) {
        assert!(mask.id() < 16);
        self.vex3_xmm_rr(3, 1, false, dst, Some(a), b, 0x4a);
        self.emit_u8(mask.id() << 4);
    }
    /// `vblendvpd xmm, xmm, xmm, xmm` (`VEX.128.66.0F3A.W0 4B /r /is4`).
    pub fn vblendvpd_xxxx(&mut self, dst: Xmm, a: Xmm, b: Xmm, mask: Xmm) {
        assert!(mask.id() < 16);
        self.vex3_xmm_rr(3, 1, false, dst, Some(a), b, 0x4b);
        self.emit_u8(mask.id() << 4);
    }
}
