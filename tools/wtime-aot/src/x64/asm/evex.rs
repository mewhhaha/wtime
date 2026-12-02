use super::{Asm, Gp, Mem, Reloc, RelocTarget, Xmm};

impl Asm {
    // ---- AVX-512 (EVEX 512-bit ZMM + 128-bit VL `vpternlogd`) Encoders (`x64-v4`) ----

    /// ModRM + SIB + EVEX `disp8*N` compressed displacement encoder.
    fn modrm_mem_evex(&mut self, reg_lo: u8, mem: Mem, disp8_scale: i32) {
        let reg_bits = (reg_lo & 7) << 3;
        let pick_disp = |disp: i32, blo: u8| -> (u8, u8, u8) {
            if disp == 0 && blo != 5 {
                (0x00, 0, 0)
            } else if disp8_scale > 0
                && disp % disp8_scale == 0
                && let Ok(d8) = i8::try_from(disp / disp8_scale)
            {
                (0x40, 1, d8 as u8)
            } else {
                (0x80, 4, 0)
            }
        };
        match mem {
            Mem::BaseDisp { base, disp } => {
                let blo = base.lo();
                let need_sib = blo == 4;
                let (m, dlen, d8) = pick_disp(disp, blo);
                self.code.push(m | reg_bits | blo);
                if need_sib {
                    self.code.push(0x24);
                }
                match dlen {
                    1 => self.code.push(d8),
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
                let (m, dlen, d8) = pick_disp(disp, blo);
                self.code.push(m | reg_bits | 4);
                self.code.push((sbits << 6) | (ilo << 3) | blo);
                match dlen {
                    1 => self.code.push(d8),
                    4 => self.emit_i32(disp),
                    _ => {}
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn evex_rr_mask(
        &mut self,
        map: u8,
        pp: u8,
        w: bool,
        ll: u8,
        k_mask: u8,
        reg: Xmm,
        vvvv: Option<Xmm>,
        rm: Xmm,
        op: u8,
    ) {
        let r_inv = u8::from(reg.hi() == 0);
        let x_inv = u8::from(rm.hi4() == 0); // EVEX.X = ~rm[4] for reg-reg
        let b_inv = u8::from(rm.hi() == 0);
        let rp_inv = u8::from(reg.hi4() == 0); // EVEX.R' = ~reg[4]
        let v = vvvv.map_or(0x0f, |x| (!x.id()) & 0x0f);
        let vp_inv = vvvv.map_or(1u8, |x| u8::from(x.hi4() == 0)); // EVEX.V' = ~vvvv[4]
        self.emit_u8(0x62);
        self.emit_u8((r_inv << 7) | (x_inv << 6) | (b_inv << 5) | (rp_inv << 4) | (map & 0x03));
        self.emit_u8((u8::from(w) << 7) | (v << 3) | (1 << 2) | (pp & 0x03));
        self.emit_u8(((ll & 0x03) << 5) | (vp_inv << 3) | (k_mask & 0x07));
        self.emit_u8(op);
        self.modrm_reg(reg.lo(), rm.lo());
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn evex_rr(
        &mut self,
        map: u8,
        pp: u8,
        w: bool,
        ll: u8,
        reg: Xmm,
        vvvv: Option<Xmm>,
        rm: Xmm,
        op: u8,
    ) {
        self.evex_rr_mask(map, pp, w, ll, 0, reg, vvvv, rm, op);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn evex_mem(
        &mut self,
        map: u8,
        pp: u8,
        w: bool,
        ll: u8,
        disp8_scale: i32,
        reg: Xmm,
        vvvv: Option<Xmm>,
        mem: Mem,
        op: u8,
    ) {
        let (x_hi, b_hi) = match mem {
            Mem::BaseDisp { base, .. } => (0, base.hi()),
            Mem::BaseIndexDisp { base, index, .. } => (index.hi(), base.hi()),
        };
        let r_inv = u8::from(reg.hi() == 0);
        let x_inv = u8::from(x_hi == 0);
        let b_inv = u8::from(b_hi == 0);
        let rp_inv = u8::from(reg.hi4() == 0);
        let v = vvvv.map_or(0x0f, |x| (!x.id()) & 0x0f);
        let vp_inv = vvvv.map_or(1u8, |x| u8::from(x.hi4() == 0));
        self.emit_u8(0x62);
        self.emit_u8((r_inv << 7) | (x_inv << 6) | (b_inv << 5) | (rp_inv << 4) | (map & 0x03));
        self.emit_u8((u8::from(w) << 7) | (v << 3) | (1 << 2) | (pp & 0x03));
        self.emit_u8(((ll & 0x03) << 5) | (vp_inv << 3));
        self.emit_u8(op);
        self.modrm_mem_evex(reg.lo(), mem, disp8_scale);
    }

    /// Emits a 4-byte EVEX RIP-relative memory instruction (full 5-bit `reg` / `vvvv`, raw `disp32`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn evex_rip(
        &mut self,
        map: u8,
        pp: u8,
        w: bool,
        ll: u8,
        reg: Xmm,
        vvvv: Option<Xmm>,
        op: u8,
        target: RelocTarget,
    ) {
        let r_inv = u8::from(reg.hi() == 0);
        let rp_inv = u8::from(reg.hi4() == 0);
        let v = vvvv.map_or(0x0f, |x| (!x.id()) & 0x0f);
        let vp_inv = vvvv.map_or(1u8, |x| u8::from(x.hi4() == 0));
        self.emit_u8(0x62);
        self.emit_u8((r_inv << 7) | (1 << 6) | (1 << 5) | (rp_inv << 4) | (map & 0x03));
        self.emit_u8((u8::from(w) << 7) | (v << 3) | (1 << 2) | (pp & 0x03));
        self.emit_u8(((ll & 0x03) << 5) | (vp_inv << 3));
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

    /// Emits a 4-byte EVEX 128-bit instruction with `reg = Xmm`, optional `vvvv = Xmm`, `rm = Gp`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn evex_xmm_gp(
        &mut self,
        map: u8,
        pp: u8,
        w: bool,
        reg: Xmm,
        vvvv: Option<Xmm>,
        rm_gp: Gp,
        op: u8,
    ) {
        let r_inv = u8::from(reg.hi() == 0);
        let b_inv = u8::from(rm_gp.hi() == 0);
        let rp_inv = u8::from(reg.hi4() == 0);
        let v = vvvv.map_or(0x0f, |x| (!x.id()) & 0x0f);
        let vp_inv = vvvv.map_or(1u8, |x| u8::from(x.hi4() == 0));
        self.emit_u8(0x62);
        self.emit_u8((r_inv << 7) | (1 << 6) | (b_inv << 5) | (rp_inv << 4) | (map & 0x03));
        self.emit_u8((u8::from(w) << 7) | (v << 3) | (1 << 2) | (pp & 0x03));
        self.emit_u8(vp_inv << 3);
        self.emit_u8(op);
        self.modrm_reg(reg.lo(), rm_gp.lo());
    }

    /// Emits a 4-byte EVEX 128-bit instruction with `reg = Gp`, `rm = Xmm` (e.g. `vcvttss2si`, `vpextrw`).
    pub(super) fn evex_gp_xmm(&mut self, map: u8, pp: u8, w: bool, reg_gp: Gp, rm: Xmm, op: u8) {
        let r_inv = u8::from(reg_gp.hi() == 0);
        let x_inv = u8::from(rm.hi4() == 0);
        let b_inv = u8::from(rm.hi() == 0);
        self.emit_u8(0x62);
        self.emit_u8((r_inv << 7) | (x_inv << 6) | (b_inv << 5) | (1 << 4) | (map & 0x03));
        self.emit_u8((u8::from(w) << 7) | (0x0f << 3) | (1 << 2) | (pp & 0x03));
        self.emit_u8(1 << 3);
        self.emit_u8(op);
        self.modrm_reg(reg_gp.lo(), rm.lo());
    }

    /// Emits a 4-byte EVEX 128-bit immediate shift (`EVEX.128.66.0F.{W0/W1} op /reg_ext ib`, `vvvv=dst`, `rm=src`).
    pub(super) fn evex_xmm_shift_imm(
        &mut self,
        w: bool,
        op: u8,
        reg_ext: u8,
        dst: Xmm,
        src: Xmm,
        imm: u8,
    ) {
        let x_inv = u8::from(src.hi4() == 0);
        let b_inv = u8::from(src.hi() == 0);
        let v = (!dst.id()) & 0x0f;
        let vp_inv = u8::from(dst.hi4() == 0);
        self.emit_u8(0x62);
        self.emit_u8((1 << 7) | (x_inv << 6) | (b_inv << 5) | (1 << 4) | 1);
        self.emit_u8((u8::from(w) << 7) | (v << 3) | (1 << 2) | 1);
        self.emit_u8(vp_inv << 3);
        self.emit_u8(op);
        self.modrm_reg(reg_ext, src.lo());
        self.emit_u8(imm);
    }

    /// `vpternlogd xmm, xmm, xmm, imm8` (`EVEX.128.66.0F3A.W0 25 /r ib`; AVX-512VL).
    pub fn vpternlogd_xxx(&mut self, dst: Xmm, vsrc: Xmm, rm: Xmm, imm: u8) {
        self.evex_rr(3, 1, false, 0, dst, Some(vsrc), rm, 0x25);
        self.emit_u8(imm);
    }
    /// `vcvtudq2ps xmm, xmm` (`EVEX.128.F2.0F.W0 7A /r`; AVX-512VL).
    pub fn vcvtudq2ps_xx(&mut self, dst: Xmm, src: Xmm) {
        self.evex_rr(1, 3, false, 0, dst, None, src, 0x7a);
    }
    /// `vbroadcastsd zmm, xmm` (`EVEX.512.66.0F38.W1 19 /r`).
    pub fn vbroadcastsd_zx(&mut self, dst: Xmm, src: Xmm) {
        self.evex_rr(2, 1, true, 2, dst, None, src, 0x19);
    }
    /// `vbroadcastss zmm, xmm` (`EVEX.512.66.0F38.W0 18 /r`).
    pub fn vbroadcastss_zx(&mut self, dst: Xmm, src: Xmm) {
        self.evex_rr(2, 1, false, 2, dst, None, src, 0x18);
    }
    /// `vpbroadcastb zmm, xmm` (`EVEX.512.66.0F38.W0 78 /r`; AVX-512BW).
    pub fn vpbroadcastb_zx(&mut self, dst: Xmm, src: Xmm) {
        self.evex_rr(2, 1, false, 2, dst, None, src, 0x78);
    }
    /// `vpbroadcastd zmm, xmm` (`EVEX.512.66.0F38.W0 58 /r`).
    pub fn vpbroadcastd_zx(&mut self, dst: Xmm, src: Xmm) {
        self.evex_rr(2, 1, false, 2, dst, None, src, 0x58);
    }
    /// `vpbroadcastq zmm, xmm` (`EVEX.512.66.0F38.W1 59 /r`).
    pub fn vpbroadcastq_zx(&mut self, dst: Xmm, src: Xmm) {
        self.evex_rr(2, 1, true, 2, dst, None, src, 0x59);
    }
    /// `vpmovzxdq zmm, ymm` (`EVEX.512.66.0F38.WIG 35 /r`).
    pub fn vpmovzxdq_zy(&mut self, dst: Xmm, src: Xmm) {
        self.evex_rr(2, 1, false, 2, dst, None, src, 0x35);
    }
    /// `vmovupd zmm, m512` (`EVEX.512.66.0F.W1 10 /r`).
    pub fn vmovupd_zm(&mut self, dst: Xmm, mem: Mem) {
        self.evex_mem(1, 1, true, 2, 64, dst, None, mem, 0x10);
    }
    /// `vmovupd m512, zmm` (`EVEX.512.66.0F.W1 11 /r`).
    pub fn vmovupd_mz(&mut self, mem: Mem, src: Xmm) {
        self.evex_mem(1, 1, true, 2, 64, src, None, mem, 0x11);
    }
    /// `vmovups zmm, m512` (`EVEX.512.0F.W0 10 /r`).
    pub fn vmovups_zm(&mut self, dst: Xmm, mem: Mem) {
        self.evex_mem(1, 0, false, 2, 64, dst, None, mem, 0x10);
    }
    /// `vmovups m512, zmm` (`EVEX.512.0F.W0 11 /r`).
    pub fn vmovups_mz(&mut self, mem: Mem, src: Xmm) {
        self.evex_mem(1, 0, false, 2, 64, src, None, mem, 0x11);
    }
    /// `vmovdqu32 zmm, m512` (`EVEX.512.F3.0F.W0 6F /r`).
    pub fn vmovdqu32_zm(&mut self, dst: Xmm, mem: Mem) {
        self.evex_mem(1, 2, false, 2, 64, dst, None, mem, 0x6f);
    }
    /// `vmovdqu32 m512, zmm` (`EVEX.512.F3.0F.W0 7F /r`).
    pub fn vmovdqu32_mz(&mut self, mem: Mem, src: Xmm) {
        self.evex_mem(1, 2, false, 2, 64, src, None, mem, 0x7f);
    }
    /// `vmovdqu64 zmm, m512` (`EVEX.512.F3.0F.W1 6F /r`).
    pub fn vmovdqu64_zm(&mut self, dst: Xmm, mem: Mem) {
        self.evex_mem(1, 2, true, 2, 64, dst, None, mem, 0x6f);
    }
    /// `vmovdqu64 m512, zmm` (`EVEX.512.F3.0F.W1 7F /r`).
    pub fn vmovdqu64_mz(&mut self, mem: Mem, src: Xmm) {
        self.evex_mem(1, 2, true, 2, 64, src, None, mem, 0x7f);
    }
    pub fn vaddpd_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(1, 1, true, 2, dst, Some(a), b, 0x58);
    }
    pub fn vsubpd_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(1, 1, true, 2, dst, Some(a), b, 0x5c);
    }
    pub fn vmulpd_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(1, 1, true, 2, dst, Some(a), b, 0x59);
    }
    pub fn vdivpd_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(1, 1, true, 2, dst, Some(a), b, 0x5e);
    }
    pub fn vaddpd_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(1, 1, true, 2, 64, dst, Some(a), mem, 0x58);
    }
    pub fn vsubpd_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(1, 1, true, 2, 64, dst, Some(a), mem, 0x5c);
    }
    pub fn vmulpd_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(1, 1, true, 2, 64, dst, Some(a), mem, 0x59);
    }
    pub fn vdivpd_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(1, 1, true, 2, 64, dst, Some(a), mem, 0x5e);
    }
    pub fn vaddps_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(1, 0, false, 2, dst, Some(a), b, 0x58);
    }
    pub fn vsubps_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(1, 0, false, 2, dst, Some(a), b, 0x5c);
    }
    pub fn vmulps_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(1, 0, false, 2, dst, Some(a), b, 0x59);
    }
    pub fn vdivps_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(1, 0, false, 2, dst, Some(a), b, 0x5e);
    }
    pub fn vaddps_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(1, 0, false, 2, 64, dst, Some(a), mem, 0x58);
    }
    pub fn vsubps_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(1, 0, false, 2, 64, dst, Some(a), mem, 0x5c);
    }
    pub fn vmulps_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(1, 0, false, 2, 64, dst, Some(a), mem, 0x59);
    }
    pub fn vdivps_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(1, 0, false, 2, 64, dst, Some(a), mem, 0x5e);
    }
    pub fn vpaddd_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(1, 1, false, 2, dst, Some(a), b, 0xfe);
    }
    pub fn vpsubd_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(1, 1, false, 2, dst, Some(a), b, 0xfa);
    }
    pub fn vpmulld_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(2, 1, false, 2, dst, Some(a), b, 0x40);
    }
    pub fn vpandd_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(1, 1, false, 2, dst, Some(a), b, 0xdb);
    }
    pub fn vpord_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(1, 1, false, 2, dst, Some(a), b, 0xeb);
    }
    pub fn vpxord_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(1, 1, false, 2, dst, Some(a), b, 0xef);
    }
    pub fn vpaddd_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(1, 1, false, 2, 64, dst, Some(a), mem, 0xfe);
    }
    pub fn vpsubd_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(1, 1, false, 2, 64, dst, Some(a), mem, 0xfa);
    }
    pub fn vpmulld_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(2, 1, false, 2, 64, dst, Some(a), mem, 0x40);
    }
    pub fn vpandd_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(1, 1, false, 2, 64, dst, Some(a), mem, 0xdb);
    }
    pub fn vpord_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(1, 1, false, 2, 64, dst, Some(a), mem, 0xeb);
    }
    pub fn vpxord_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(1, 1, false, 2, 64, dst, Some(a), mem, 0xef);
    }
    pub fn vpaddq_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(1, 1, true, 2, dst, Some(a), b, 0xd4);
    }
    pub fn vpsubq_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(1, 1, true, 2, dst, Some(a), b, 0xfb);
    }
    pub fn vpandq_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(1, 1, true, 2, dst, Some(a), b, 0xdb);
    }
    pub fn vporq_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(1, 1, true, 2, dst, Some(a), b, 0xeb);
    }
    pub fn vpxorq_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(1, 1, true, 2, dst, Some(a), b, 0xef);
    }
    pub fn vpaddq_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(1, 1, true, 2, 64, dst, Some(a), mem, 0xd4);
    }
    pub fn vpsubq_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(1, 1, true, 2, 64, dst, Some(a), mem, 0xfb);
    }
    pub fn vpandq_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(1, 1, true, 2, 64, dst, Some(a), mem, 0xdb);
    }
    pub fn vporq_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(1, 1, true, 2, 64, dst, Some(a), mem, 0xeb);
    }
    pub fn vpxorq_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(1, 1, true, 2, 64, dst, Some(a), mem, 0xef);
    }
    /// `vpsadbw zmm, zmm, m512` (`EVEX.512.66.0F.WIG F6 /r`; AVX-512BW).
    pub fn vpsadbw_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(1, 1, false, 2, 64, dst, Some(a), mem, 0xf6);
    }
    /// `vextracti64x4 ymm, zmm, imm8` (`EVEX.512.66.0F3A.W1 3B /r ib`; `reg = src`, `rm = dst`).
    pub fn vextracti64x4_yz(&mut self, dst: Xmm, src: Xmm, imm: u8) {
        self.evex_rr(3, 1, true, 2, src, None, dst, 0x3b);
        self.emit_u8(imm & 1);
    }
    /// `vshufi32x4 zmm, zmm, zmm, imm8` (`EVEX.512.66.0F3A.W0 43 /r ib`).
    pub fn vshufi32x4_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm, imm: u8) {
        self.evex_rr(3, 1, false, 2, dst, Some(a), b, 0x43);
        self.emit_u8(imm);
    }
    /// `vinsertf32x4 ymm, ymm, xmm, imm8` (`EVEX.256.66.0F3A.W0 18 /r ib`; AVX-512VL).
    pub fn vinsertf32x4_yyx(&mut self, dst: Xmm, a: Xmm, b: Xmm, imm: u8) {
        self.evex_rr(3, 1, false, 1, dst, Some(a), b, 0x18);
        self.emit_u8(imm & 1);
    }
    /// `vfmadd231ps zmm, zmm, zmm` (`EVEX.512.66.0F38.W0 B8 /r`).
    pub fn vfmadd231ps_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(2, 1, false, 2, dst, Some(a), b, 0xb8);
    }
    /// `vfmadd231ps zmm, zmm, m512` (`EVEX.512.66.0F38.W0 B8 /r`).
    pub fn vfmadd231ps_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(2, 1, false, 2, 64, dst, Some(a), mem, 0xb8);
    }
    /// `vfnmadd231ps zmm, zmm, zmm` (`EVEX.512.66.0F38.W0 BC /r`).
    pub fn vfnmadd231ps_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(2, 1, false, 2, dst, Some(a), b, 0xbc);
    }
    /// `vfnmadd231ps zmm, zmm, m512` (`EVEX.512.66.0F38.W0 BC /r`).
    pub fn vfnmadd231ps_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(2, 1, false, 2, 64, dst, Some(a), mem, 0xbc);
    }
    /// `vfmadd231pd zmm, zmm, zmm` (`EVEX.512.66.0F38.W1 B8 /r`).
    pub fn vfmadd231pd_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(2, 1, true, 2, dst, Some(a), b, 0xb8);
    }
    /// `vfmadd231pd zmm, zmm, m512` (`EVEX.512.66.0F38.W1 B8 /r`).
    pub fn vfmadd231pd_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(2, 1, true, 2, 64, dst, Some(a), mem, 0xb8);
    }
    /// `vfnmadd231pd zmm, zmm, zmm` (`EVEX.512.66.0F38.W1 BC /r`).
    pub fn vfnmadd231pd_zzz(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr(2, 1, true, 2, dst, Some(a), b, 0xbc);
    }
    /// `vfnmadd231pd zmm, zmm, m512` (`EVEX.512.66.0F38.W1 BC /r`).
    pub fn vfnmadd231pd_zzm(&mut self, dst: Xmm, a: Xmm, mem: Mem) {
        self.evex_mem(2, 1, true, 2, 64, dst, Some(a), mem, 0xbc);
    }
    /// `vcmpps k1, zmm/ymm/xmm, zmm/ymm/xmm, imm8` (`EVEX.{128,256,512}.0F.W0 C2 /r ib`; `ll`: 0=128, 1=256, 2=512).
    pub fn vcmpps_k1_evex(&mut self, ll: u8, a: Xmm, b: Xmm, imm: u8) {
        self.evex_rr(1, 0, false, ll, Xmm::Xmm1, Some(a), b, 0xc2);
        self.emit_u8(imm);
    }
    /// `vcmppd k1, zmm/ymm/xmm, zmm/ymm/xmm, imm8` (`EVEX.{128,256,512}.66.0F.W1 C2 /r ib`; `ll`: 0=128, 1=256, 2=512).
    pub fn vcmppd_k1_evex(&mut self, ll: u8, a: Xmm, b: Xmm, imm: u8) {
        self.evex_rr(1, 1, true, ll, Xmm::Xmm1, Some(a), b, 0xc2);
        self.emit_u8(imm);
    }
    /// `vmovaps zmm/ymm/xmm {k1}, zmm/ymm/xmm` (`EVEX.{128,256,512}.0F.W0 28 /r`, merge-masked with `k1`).
    pub fn vmovaps_k1_evex(&mut self, ll: u8, dst: Xmm, src: Xmm) {
        self.evex_rr_mask(1, 0, false, ll, 1, dst, None, src, 0x28);
    }
    /// `vmovapd zmm/ymm/xmm {k1}, zmm/ymm/xmm` (`EVEX.{128,256,512}.66.0F.W1 28 /r`, merge-masked with `k1`).
    pub fn vmovapd_k1_evex(&mut self, ll: u8, dst: Xmm, src: Xmm) {
        self.evex_rr_mask(1, 1, true, ll, 1, dst, None, src, 0x28);
    }
    /// `vmovaps zmm, zmm` (`EVEX.512.0F.W0 28 /r`).
    pub fn vmovaps_zz(&mut self, dst: Xmm, src: Xmm) {
        if dst != src {
            self.evex_rr(1, 0, false, 2, dst, None, src, 0x28);
        }
    }
    /// `vsqrtps zmm, zmm` (`EVEX.512.0F.W0 51 /r`).
    pub fn vsqrtps_zz(&mut self, dst: Xmm, src: Xmm) {
        self.evex_rr(1, 0, false, 2, dst, None, src, 0x51);
    }
    /// `vcvtdq2ps zmm, zmm` (`EVEX.512.0F.W0 5B /r`).
    pub fn vcvtdq2ps_zz(&mut self, dst: Xmm, src: Xmm) {
        self.evex_rr(1, 0, false, 2, dst, None, src, 0x5b);
    }
    /// `vcmpps k1 {k1}, zmm, zmm, imm8` (`EVEX.512.0F.W0 C2 /r ib`, masked by `k1` so `k1 &= cmp(a, b)`).
    pub fn vcmpps_k1_k1_z(&mut self, a: Xmm, b: Xmm, imm: u8) {
        self.evex_rr_mask(1, 0, false, 2, 1, Xmm::Xmm1, Some(a), b, 0xc2);
        self.emit_u8(imm);
    }
    /// `vpaddd zmm {k1}, zmm, zmm` (`EVEX.512.66.0F.W0 FE /r`, merge-masked by `k1`).
    pub fn vpaddd_zzz_k1(&mut self, dst: Xmm, a: Xmm, b: Xmm) {
        self.evex_rr_mask(1, 1, false, 2, 1, dst, Some(a), b, 0xfe);
    }
    /// `kmovw k1, r32` (`VEX.L0.0F.W0 92 /r`).
    pub fn kmovw_k1_r32(&mut self, src: Gp) {
        if src.hi() == 0 {
            self.emit_u8(0xc5);
            self.emit_u8(0xf8);
        } else {
            self.emit_u8(0xc4);
            self.emit_u8(0xc1);
            self.emit_u8(0x78);
        }
        self.emit_u8(0x92);
        self.modrm_reg(1, src.lo());
    }
    /// `kortestw k1, k1` (`VEX.L0.0F.W0 98 /r`): sets `ZF = 1` iff `k1 == 0`.
    pub fn kortestw_k1_k1(&mut self) {
        self.emit_u8(0xc5);
        self.emit_u8(0xf8);
        self.emit_u8(0x98);
        self.emit_u8(0xc9);
    }
}
