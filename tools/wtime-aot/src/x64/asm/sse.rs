use super::{Asm, Gp, Mem, Reloc, RelocTarget, Xmm};

impl Asm {
    // ---- SSE2 / SSE4.1 FP & V128 ----

    fn sse_rr(&mut self, prefix: Option<u8>, op: u8, dst: Xmm, src: Xmm) {
        self.maybe_vzeroupper();
        assert!(
            dst.id() < 16 && src.id() < 16,
            "legacy SSE encoder cannot encode Xmm16..31: dst={dst:?} src={src:?} op={op:#x}"
        );
        if let Some(p) = prefix {
            self.emit_u8(p);
        }
        self.rex(false, dst.hi(), 0, src.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(op);
        self.modrm_reg(dst.lo(), src.lo());
    }

    pub fn movaps_rr(&mut self, dst: Xmm, src: Xmm) {
        if dst != src {
            if self.use_vex {
                self.vmovaps_rr(dst, src);
            } else {
                self.sse_rr(None, 0x28, dst, src);
            }
        }
    }

    pub fn movss_xm(&mut self, dst: Xmm, mem: Mem) {
        if self.use_vex {
            self.vmovss_xm(dst, mem);
            return;
        }
        self.emit_u8(0xf3);
        self.rex_mem(false, dst.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0x10);
        self.modrm_mem(dst.lo(), mem);
    }

    pub fn movss_mx(&mut self, mem: Mem, src: Xmm) {
        if self.use_vex {
            self.vmovss_mx(mem, src);
            return;
        }
        self.emit_u8(0xf3);
        self.rex_mem(false, src.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0x11);
        self.modrm_mem(src.lo(), mem);
    }

    pub fn movsd_xm(&mut self, dst: Xmm, mem: Mem) {
        if self.use_vex {
            self.vmovsd_xm(dst, mem);
            return;
        }
        self.emit_u8(0xf2);
        self.rex_mem(false, dst.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0x10);
        self.modrm_mem(dst.lo(), mem);
    }

    pub fn movsd_mx(&mut self, mem: Mem, src: Xmm) {
        if self.use_vex {
            self.vmovsd_mx(mem, src);
            return;
        }
        self.emit_u8(0xf2);
        self.rex_mem(false, src.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0x11);
        self.modrm_mem(src.lo(), mem);
    }

    pub fn movdqu_xm(&mut self, dst: Xmm, mem: Mem) {
        if self.use_vex {
            self.vmovdqu_xm(dst, mem);
            return;
        }
        self.emit_u8(0xf3);
        self.rex_mem(false, dst.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0x6f);
        self.modrm_mem(dst.lo(), mem);
    }

    pub fn movdqu_mx(&mut self, mem: Mem, src: Xmm) {
        if self.use_vex {
            self.vmovdqu_mx(mem, src);
            return;
        }
        self.emit_u8(0xf3);
        self.rex_mem(false, src.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0x7f);
        self.modrm_mem(src.lo(), mem);
    }

    pub fn movd_xr(&mut self, dst: Xmm, src: Gp) {
        if self.use_vex {
            self.vmovd_xr(dst, src);
            return;
        }
        self.emit_u8(0x66);
        self.rex(false, dst.hi(), 0, src.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x6e);
        self.modrm_reg(dst.lo(), src.lo());
    }

    pub fn movq_xr(&mut self, dst: Xmm, src: Gp) {
        if self.use_vex {
            self.vmovq_xr(dst, src);
            return;
        }
        self.emit_u8(0x66);
        self.rex(true, dst.hi(), 0, src.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x6e);
        self.modrm_reg(dst.lo(), src.lo());
    }

    pub fn movd_rx(&mut self, dst: Gp, src: Xmm) {
        if self.use_vex {
            self.vmovd_rx(dst, src);
            return;
        }
        self.emit_u8(0x66);
        self.rex(false, src.hi(), 0, dst.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x7e);
        self.modrm_reg(src.lo(), dst.lo());
    }

    pub fn movq_rx(&mut self, dst: Gp, src: Xmm) {
        if self.use_vex {
            self.vmovq_rx(dst, src);
            return;
        }
        self.emit_u8(0x66);
        self.rex(true, src.hi(), 0, dst.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x7e);
        self.modrm_reg(src.lo(), dst.lo());
    }

    fn sse_xm(&mut self, prefix: Option<u8>, op: u8, dst: Xmm, mem: Mem) {
        self.maybe_vzeroupper();
        assert!(
            dst.id() < 16,
            "legacy SSE memory encoder cannot encode Xmm16..31: dst={dst:?} op={op:#x}"
        );
        if let Some(p) = prefix {
            self.emit_u8(p);
        }
        self.rex_mem(false, dst.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(op);
        self.modrm_mem(dst.lo(), mem);
    }

    pub fn addss_xm(&mut self, d: Xmm, m: Mem) {
        if self.use_vex {
            self.vex_or_evex_mem(1, 2, false, false, 4, d, Some(d), m, 0x58);
            return;
        }
        self.sse_xm(Some(0xf3), 0x58, d, m);
    }
    pub fn subss_xm(&mut self, d: Xmm, m: Mem) {
        if self.use_vex {
            self.vex_or_evex_mem(1, 2, false, false, 4, d, Some(d), m, 0x5c);
            return;
        }
        self.sse_xm(Some(0xf3), 0x5c, d, m);
    }
    pub fn mulss_xm(&mut self, d: Xmm, m: Mem) {
        if self.use_vex {
            self.vex_or_evex_mem(1, 2, false, false, 4, d, Some(d), m, 0x59);
            return;
        }
        self.sse_xm(Some(0xf3), 0x59, d, m);
    }
    pub fn divss_xm(&mut self, d: Xmm, m: Mem) {
        if self.use_vex {
            self.vex_or_evex_mem(1, 2, false, false, 4, d, Some(d), m, 0x5e);
            return;
        }
        self.sse_xm(Some(0xf3), 0x5e, d, m);
    }
    pub fn minss_xm(&mut self, d: Xmm, m: Mem) {
        if self.use_vex {
            self.vex_or_evex_mem(1, 2, false, false, 4, d, Some(d), m, 0x5d);
            return;
        }
        self.sse_xm(Some(0xf3), 0x5d, d, m);
    }
    pub fn maxss_xm(&mut self, d: Xmm, m: Mem) {
        if self.use_vex {
            self.vex_or_evex_mem(1, 2, false, false, 4, d, Some(d), m, 0x5f);
            return;
        }
        self.sse_xm(Some(0xf3), 0x5f, d, m);
    }
    pub fn ucomiss_xm(&mut self, a: Xmm, m: Mem) {
        if self.use_vex {
            self.vex_or_evex_mem(1, 0, false, false, 4, a, None, m, 0x2e);
            return;
        }
        self.sse_xm(None, 0x2e, a, m);
    }

    pub fn addsd_xm(&mut self, d: Xmm, m: Mem) {
        if self.use_vex {
            self.vex_or_evex_mem(1, 3, false, true, 8, d, Some(d), m, 0x58);
            return;
        }
        self.sse_xm(Some(0xf2), 0x58, d, m);
    }
    pub fn subsd_xm(&mut self, d: Xmm, m: Mem) {
        if self.use_vex {
            self.vex_or_evex_mem(1, 3, false, true, 8, d, Some(d), m, 0x5c);
            return;
        }
        self.sse_xm(Some(0xf2), 0x5c, d, m);
    }
    pub fn mulsd_xm(&mut self, d: Xmm, m: Mem) {
        if self.use_vex {
            self.vex_or_evex_mem(1, 3, false, true, 8, d, Some(d), m, 0x59);
            return;
        }
        self.sse_xm(Some(0xf2), 0x59, d, m);
    }
    pub fn divsd_xm(&mut self, d: Xmm, m: Mem) {
        if self.use_vex {
            self.vex_or_evex_mem(1, 3, false, true, 8, d, Some(d), m, 0x5e);
            return;
        }
        self.sse_xm(Some(0xf2), 0x5e, d, m);
    }
    pub fn minsd_xm(&mut self, d: Xmm, m: Mem) {
        if self.use_vex {
            self.vex_or_evex_mem(1, 3, false, true, 8, d, Some(d), m, 0x5d);
            return;
        }
        self.sse_xm(Some(0xf2), 0x5d, d, m);
    }
    pub fn maxsd_xm(&mut self, d: Xmm, m: Mem) {
        if self.use_vex {
            self.vex_or_evex_mem(1, 3, false, true, 8, d, Some(d), m, 0x5f);
            return;
        }
        self.sse_xm(Some(0xf2), 0x5f, d, m);
    }
    pub fn ucomisd_xm(&mut self, a: Xmm, m: Mem) {
        if self.use_vex {
            self.vex_or_evex_mem(1, 1, false, true, 8, a, None, m, 0x2e);
            return;
        }
        self.sse_xm(Some(0x66), 0x2e, a, m);
    }

    pub fn addss(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vex_or_evex_rr(1, 2, false, false, d, Some(d), s, 0x58);
            return;
        }
        self.sse_rr(Some(0xf3), 0x58, d, s);
    }
    pub fn subss(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vex_or_evex_rr(1, 2, false, false, d, Some(d), s, 0x5c);
            return;
        }
        self.sse_rr(Some(0xf3), 0x5c, d, s);
    }
    pub fn mulss(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vex_or_evex_rr(1, 2, false, false, d, Some(d), s, 0x59);
            return;
        }
        self.sse_rr(Some(0xf3), 0x59, d, s);
    }
    pub fn divss(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vex_or_evex_rr(1, 2, false, false, d, Some(d), s, 0x5e);
            return;
        }
        self.sse_rr(Some(0xf3), 0x5e, d, s);
    }
    pub fn sqrtss(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vex_or_evex_rr(1, 2, false, false, d, Some(d), s, 0x51);
            return;
        }
        self.sse_rr(Some(0xf3), 0x51, d, s);
    }
    pub fn minss(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vex_or_evex_rr(1, 2, false, false, d, Some(d), s, 0x5d);
            return;
        }
        self.sse_rr(Some(0xf3), 0x5d, d, s);
    }
    pub fn maxss(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vex_or_evex_rr(1, 2, false, false, d, Some(d), s, 0x5f);
            return;
        }
        self.sse_rr(Some(0xf3), 0x5f, d, s);
    }
    pub fn ucomiss(&mut self, a: Xmm, b: Xmm) {
        if self.use_vex {
            self.vex_or_evex_rr(1, 0, false, false, a, None, b, 0x2e);
            return;
        }
        self.sse_rr(None, 0x2e, a, b);
    }

    pub fn addsd(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vex_or_evex_rr(1, 3, false, true, d, Some(d), s, 0x58);
            return;
        }
        self.sse_rr(Some(0xf2), 0x58, d, s);
    }
    pub fn subsd(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vex_or_evex_rr(1, 3, false, true, d, Some(d), s, 0x5c);
            return;
        }
        self.sse_rr(Some(0xf2), 0x5c, d, s);
    }
    pub fn mulsd(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vex_or_evex_rr(1, 3, false, true, d, Some(d), s, 0x59);
            return;
        }
        self.sse_rr(Some(0xf2), 0x59, d, s);
    }
    pub fn divsd(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vex_or_evex_rr(1, 3, false, true, d, Some(d), s, 0x5e);
            return;
        }
        self.sse_rr(Some(0xf2), 0x5e, d, s);
    }
    pub fn sqrtsd(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vex_or_evex_rr(1, 3, false, true, d, Some(d), s, 0x51);
            return;
        }
        self.sse_rr(Some(0xf2), 0x51, d, s);
    }
    pub fn minsd(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vex_or_evex_rr(1, 3, false, true, d, Some(d), s, 0x5d);
            return;
        }
        self.sse_rr(Some(0xf2), 0x5d, d, s);
    }
    pub fn maxsd(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vex_or_evex_rr(1, 3, false, true, d, Some(d), s, 0x5f);
            return;
        }
        self.sse_rr(Some(0xf2), 0x5f, d, s);
    }
    pub fn ucomisd(&mut self, a: Xmm, b: Xmm) {
        if self.use_vex {
            self.vex_or_evex_rr(1, 1, false, true, a, None, b, 0x2e);
            return;
        }
        self.sse_rr(Some(0x66), 0x2e, a, b);
    }

    pub fn andps(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vandps_xxx(d, d, s);
            return;
        }
        self.sse_rr(None, 0x54, d, s);
    }
    pub fn andnps(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vandnps_xxx(d, d, s);
            return;
        }
        self.sse_rr(None, 0x55, d, s);
    }
    pub fn orps(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vorps_xxx(d, d, s);
            return;
        }
        self.sse_rr(None, 0x56, d, s);
    }
    pub fn xorps(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vxorps_xxx(d, d, s);
            return;
        }
        self.sse_rr(None, 0x57, d, s);
    }

    pub fn cvtss2sd(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vex_or_evex_rr(1, 2, false, false, d, Some(d), s, 0x5a);
            return;
        }
        self.sse_rr(Some(0xf3), 0x5a, d, s);
    }
    pub fn cvtsd2ss(&mut self, d: Xmm, s: Xmm) {
        if self.use_vex {
            self.vex_or_evex_rr(1, 3, false, true, d, Some(d), s, 0x5a);
            return;
        }
        self.sse_rr(Some(0xf2), 0x5a, d, s);
    }

    pub fn cvtsi2ss(&mut self, is64: bool, d: Xmm, s: Gp) {
        if self.use_vex {
            self.vex_or_evex_xmm_gp(1, 2, is64, d, Some(d), s, 0x2a);
            return;
        }
        assert!(d.id() < 16, "SSE cvtsi2ss cannot encode Xmm16..31");
        self.emit_u8(0xf3);
        self.rex(is64, d.hi(), 0, s.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x2a);
        self.modrm_reg(d.lo(), s.lo());
    }

    pub fn cvtsi2sd(&mut self, is64: bool, d: Xmm, s: Gp) {
        if self.use_vex {
            self.vex_or_evex_xmm_gp(1, 3, is64, d, Some(d), s, 0x2a);
            return;
        }
        assert!(d.id() < 16, "SSE cvtsi2sd cannot encode Xmm16..31");
        self.emit_u8(0xf2);
        self.rex(is64, d.hi(), 0, s.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x2a);
        self.modrm_reg(d.lo(), s.lo());
    }

    pub fn cvttss2si(&mut self, is64: bool, d: Gp, s: Xmm) {
        if self.use_vex {
            self.vex_or_evex_gp_xmm(1, 2, is64, d, s, 0x2c);
            return;
        }
        assert!(s.id() < 16, "SSE cvttss2si cannot encode Xmm16..31");
        self.emit_u8(0xf3);
        self.rex(is64, d.hi(), 0, s.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x2c);
        self.modrm_reg(d.lo(), s.lo());
    }

    pub fn cvttsd2si(&mut self, is64: bool, d: Gp, s: Xmm) {
        if self.use_vex {
            self.vex_or_evex_gp_xmm(1, 3, is64, d, s, 0x2c);
            return;
        }
        assert!(s.id() < 16, "SSE cvttsd2si cannot encode Xmm16..31");
        self.emit_u8(0xf2);
        self.rex(is64, d.hi(), 0, s.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x2c);
        self.modrm_reg(d.lo(), s.lo());
    }

    /// SSE4.1 `roundss dst, src, imm8` (`0x08`=nearest, `0x09`=floor, `0x0a`=ceil, `0x0b`=trunc).
    pub fn roundss(&mut self, d: Xmm, s: Xmm, mode: u8) {
        self.maybe_vzeroupper();
        assert!(
            d.id() < 16 && s.id() < 16,
            "roundss cannot encode Xmm16..31"
        );
        self.emit_u8(0x66);
        self.rex(false, d.hi(), 0, s.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x3a);
        self.emit_u8(0x0a);
        self.modrm_reg(d.lo(), s.lo());
        self.emit_u8(mode);
    }

    /// SSE4.1 `roundsd dst, src, imm8` (`0x08`=nearest, `0x09`=floor, `0x0a`=ceil, `0x0b`=trunc).
    pub fn roundsd(&mut self, d: Xmm, s: Xmm, mode: u8) {
        self.maybe_vzeroupper();
        assert!(
            d.id() < 16 && s.id() < 16,
            "roundsd cannot encode Xmm16..31"
        );
        self.emit_u8(0x66);
        self.rex(false, d.hi(), 0, s.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x3a);
        self.emit_u8(0x0b);
        self.modrm_reg(d.lo(), s.lo());
        self.emit_u8(mode);
    }

    // ---- Complete SSE2 / SSSE3 / SSE4.1 / SSE4.2 SIMD encoders ----

    fn sse_38_rr(&mut self, prefix: Option<u8>, op: u8, dst: Xmm, src: Xmm) {
        self.maybe_vzeroupper();
        assert!(
            dst.id() < 16 && src.id() < 16,
            "legacy SSE 0F38 encoder cannot encode Xmm16..31: dst={dst:?} src={src:?} op={op:#x}"
        );
        if let Some(p) = prefix {
            self.emit_u8(p);
        }
        self.rex(false, dst.hi(), 0, src.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x38);
        self.emit_u8(op);
        self.modrm_reg(dst.lo(), src.lo());
    }

    fn sse_38_xm(&mut self, prefix: Option<u8>, op: u8, dst: Xmm, mem: Mem) {
        self.maybe_vzeroupper();
        assert!(
            dst.id() < 16,
            "legacy SSE 0F38 mem encoder cannot encode Xmm16..31: dst={dst:?} op={op:#x}"
        );
        if let Some(p) = prefix {
            self.emit_u8(p);
        }
        self.rex_mem(false, dst.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0x38);
        self.emit_u8(op);
        self.modrm_mem(dst.lo(), mem);
    }

    fn sse_rri(&mut self, prefix: Option<u8>, op: u8, dst: Xmm, src: Xmm, imm: u8) {
        self.sse_rr(prefix, op, dst, src);
        self.emit_u8(imm);
    }

    fn sse_3a_rri(&mut self, prefix: Option<u8>, op: u8, dst: Xmm, src: Xmm, imm: u8) {
        self.maybe_vzeroupper();
        assert!(
            dst.id() < 16 && src.id() < 16,
            "legacy SSE 0F3A encoder cannot encode Xmm16..31: dst={dst:?} src={src:?} op={op:#x}"
        );
        if let Some(p) = prefix {
            self.emit_u8(p);
        }
        self.rex(false, dst.hi(), 0, src.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x3a);
        self.emit_u8(op);
        self.modrm_reg(dst.lo(), src.lo());
        self.emit_u8(imm);
    }

    fn sse_shift_imm(&mut self, op: u8, ext: u8, dst: Xmm, imm: u8) {
        self.maybe_vzeroupper();
        assert!(
            dst.id() < 16,
            "legacy SSE shift_imm cannot encode Xmm16..31"
        );
        self.emit_u8(0x66);
        self.rex(false, 0, 0, dst.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(op);
        self.modrm_reg(ext, dst.lo());
        self.emit_u8(imm);
    }

    pub fn punpcklbw(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x60, d, s);
    }
    pub fn punpckhbw(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x68, d, s);
    }
    pub fn punpcklwd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x61, d, s);
    }
    pub fn punpckhwd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x69, d, s);
    }
    pub fn punpckldq(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x62, d, s);
    }
    pub fn punpckhdq(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x6a, d, s);
    }
    pub fn punpcklqdq(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x6c, d, s);
    }
    pub fn punpckhqdq(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x6d, d, s);
    }
    pub fn palignr(&mut self, d: Xmm, s: Xmm, imm: u8) {
        self.sse_3a_rri(Some(0x66), 0x0f, d, s, imm);
    }
    pub fn unpcklps(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(None, 0x14, d, s);
    }
    pub fn unpckhps(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(None, 0x15, d, s);
    }
    pub fn unpcklpd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x14, d, s);
    }
    pub fn unpckhpd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x15, d, s);
    }
    pub fn movddup_xm(&mut self, d: Xmm, m: Mem) {
        self.sse_xm(Some(0xf2), 0x12, d, m);
    }
    pub fn movhlps(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(None, 0x12, d, s);
    }
    pub fn movlhps(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(None, 0x16, d, s);
    }
    pub fn shufps(&mut self, d: Xmm, s: Xmm, imm: u8) {
        self.sse_rri(None, 0xc6, d, s, imm);
    }
    pub fn shufpd(&mut self, d: Xmm, s: Xmm, imm: u8) {
        self.sse_rri(Some(0x66), 0xc6, d, s, imm);
    }
    pub fn pshufd(&mut self, d: Xmm, s: Xmm, imm: u8) {
        self.sse_rri(Some(0x66), 0x70, d, s, imm);
    }
    pub fn pshuflw(&mut self, d: Xmm, s: Xmm, imm: u8) {
        self.sse_rri(Some(0xf2), 0x70, d, s, imm);
    }
    pub fn pshufhw(&mut self, d: Xmm, s: Xmm, imm: u8) {
        self.sse_rri(Some(0xf3), 0x70, d, s, imm);
    }
    pub fn pshufb(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x00, d, s);
    }
    pub fn pshufb_rip(&mut self, dst: Xmm, target: RelocTarget) {
        if self.use_vex {
            self.vex_or_evex_rip(2, 1, false, false, dst, Some(dst), 0x00, target);
            return;
        }
        self.maybe_vzeroupper();
        assert!(dst.id() < 16, "SSE pshufb_rip cannot encode Xmm16..31");
        self.emit_u8(0x66);
        self.rex(false, dst.hi(), 0, 0, false);
        self.emit_u8(0x0f);
        self.emit_u8(0x38);
        self.emit_u8(0x00);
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

    // Bitwise integer SIMD
    pub fn pand(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xdb, d, s);
    }
    pub fn pandn(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xdf, d, s);
    }
    pub fn por(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xeb, d, s);
    }
    pub fn pxor(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xef, d, s);
    }
    pub fn andpd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x54, d, s);
    }
    pub fn andnpd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x55, d, s);
    }
    pub fn orpd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x56, d, s);
    }
    pub fn xorpd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x57, d, s);
    }
    pub fn ptest(&mut self, a: Xmm, b: Xmm) {
        self.sse_38_rr(Some(0x66), 0x17, a, b);
    }
    pub fn pmovmskb(&mut self, dst: Gp, src: Xmm) {
        self.maybe_vzeroupper();
        self.emit_u8(0x66);
        self.rex(false, dst.hi(), 0, src.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0xd7);
        self.modrm_reg(dst.lo(), src.lo());
    }
    pub fn movmskps(&mut self, dst: Gp, src: Xmm) {
        self.maybe_vzeroupper();
        self.rex(false, dst.hi(), 0, src.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x50);
        self.modrm_reg(dst.lo(), src.lo());
    }
    pub fn movmskpd(&mut self, dst: Gp, src: Xmm) {
        self.maybe_vzeroupper();
        self.emit_u8(0x66);
        self.rex(false, dst.hi(), 0, src.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x50);
        self.modrm_reg(dst.lo(), src.lo());
    }

    // Integer comparisons
    pub fn pcmpeqb(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x74, d, s);
    }
    pub fn pcmpeqw(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x75, d, s);
    }
    pub fn pcmpeqd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x76, d, s);
    }
    pub fn pcmpeqq(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x29, d, s);
    }
    pub fn pcmpgtb(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x64, d, s);
    }
    pub fn pcmpgtw(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x65, d, s);
    }
    pub fn pcmpgtd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x66, d, s);
    }
    pub fn pcmpgtq(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x37, d, s);
    }

    // Integer arithmetic / sat / min / max / abs / avg / mul / dot
    pub fn paddb(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xfc, d, s);
    }
    pub fn paddw(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xfd, d, s);
    }
    pub fn paddd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xfe, d, s);
    }
    pub fn paddq(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xd4, d, s);
    }
    pub fn psubb(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xf8, d, s);
    }
    pub fn psubw(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xf9, d, s);
    }
    pub fn psubd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xfa, d, s);
    }
    pub fn psubq(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xfb, d, s);
    }
    pub fn paddsb(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xec, d, s);
    }
    pub fn paddsw(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xed, d, s);
    }
    pub fn paddusb(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xdc, d, s);
    }
    pub fn paddusw(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xdd, d, s);
    }
    pub fn psubsb(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xe8, d, s);
    }
    pub fn psubsw(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xe9, d, s);
    }
    pub fn psubusb(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xd8, d, s);
    }
    pub fn psubusw(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xd9, d, s);
    }
    pub fn pminsb(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x38, d, s);
    }
    pub fn pminub(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xda, d, s);
    }
    pub fn pminsw(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xea, d, s);
    }
    pub fn pminuw(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x3a, d, s);
    }
    pub fn pminsd(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x39, d, s);
    }
    pub fn pminud(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x3b, d, s);
    }
    pub fn pmaxsb(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x3c, d, s);
    }
    pub fn pmaxub(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xde, d, s);
    }
    pub fn pmaxsw(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xee, d, s);
    }
    pub fn pmaxuw(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x3e, d, s);
    }
    pub fn pmaxsd(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x3d, d, s);
    }
    pub fn pmaxud(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x3f, d, s);
    }
    pub fn pabsb(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x1c, d, s);
    }
    pub fn pabsw(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x1d, d, s);
    }
    pub fn pabsd(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x1e, d, s);
    }
    pub fn pavgb(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xe0, d, s);
    }
    pub fn pavgw(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xe3, d, s);
    }
    pub fn pmullw(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xd5, d, s);
    }
    pub fn pmulld(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x40, d, s);
    }
    pub fn pmuldq(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x28, d, s);
    }
    pub fn pmuludq(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xf4, d, s);
    }
    pub fn pmulhuw(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xe4, d, s);
    }
    pub fn pmulhrsw(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x0b, d, s);
    }
    pub fn pmaddwd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xf5, d, s);
    }
    pub fn pmaddubsw(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x04, d, s);
    }
    pub fn psadbw(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xf6, d, s);
    }

    // Narrowing / extending
    pub fn packsswb(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x63, d, s);
    }
    pub fn packuswb(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x67, d, s);
    }
    pub fn packssdw(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x6b, d, s);
    }
    pub fn packusdw(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x2b, d, s);
    }
    pub fn pmovsxbw(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x20, d, s);
    }
    pub fn pmovzxbw(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x30, d, s);
    }
    pub fn pmovzxbd(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x31, d, s);
    }
    pub fn pmovsxwd(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x23, d, s);
    }
    pub fn pmovzxwd(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x33, d, s);
    }
    pub fn pmovsxdq(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x25, d, s);
    }
    pub fn pmovzxdq(&mut self, d: Xmm, s: Xmm) {
        self.sse_38_rr(Some(0x66), 0x35, d, s);
    }
    pub fn pmovsxbw_xm(&mut self, d: Xmm, m: Mem) {
        self.sse_38_xm(Some(0x66), 0x20, d, m);
    }
    pub fn pmovzxbw_xm(&mut self, d: Xmm, m: Mem) {
        self.sse_38_xm(Some(0x66), 0x30, d, m);
    }
    pub fn pmovsxwd_xm(&mut self, d: Xmm, m: Mem) {
        self.sse_38_xm(Some(0x66), 0x23, d, m);
    }
    pub fn pmovzxwd_xm(&mut self, d: Xmm, m: Mem) {
        self.sse_38_xm(Some(0x66), 0x33, d, m);
    }
    pub fn pmovsxdq_xm(&mut self, d: Xmm, m: Mem) {
        self.sse_38_xm(Some(0x66), 0x25, d, m);
    }
    pub fn pmovzxdq_xm(&mut self, d: Xmm, m: Mem) {
        self.sse_38_xm(Some(0x66), 0x35, d, m);
    }

    // Shifts (register count in xmm + immediate count)
    pub fn psllw(&mut self, d: Xmm, cnt: Xmm) {
        self.sse_rr(Some(0x66), 0xf1, d, cnt);
    }
    pub fn psrlw(&mut self, d: Xmm, cnt: Xmm) {
        self.sse_rr(Some(0x66), 0xd1, d, cnt);
    }
    pub fn psraw(&mut self, d: Xmm, cnt: Xmm) {
        self.sse_rr(Some(0x66), 0xe1, d, cnt);
    }
    pub fn pslld(&mut self, d: Xmm, cnt: Xmm) {
        self.sse_rr(Some(0x66), 0xf2, d, cnt);
    }
    pub fn psrld(&mut self, d: Xmm, cnt: Xmm) {
        self.sse_rr(Some(0x66), 0xd2, d, cnt);
    }
    pub fn psrad(&mut self, d: Xmm, cnt: Xmm) {
        self.sse_rr(Some(0x66), 0xe2, d, cnt);
    }
    pub fn psllq(&mut self, d: Xmm, cnt: Xmm) {
        self.sse_rr(Some(0x66), 0xf3, d, cnt);
    }
    pub fn psrlq(&mut self, d: Xmm, cnt: Xmm) {
        self.sse_rr(Some(0x66), 0xd3, d, cnt);
    }
    pub fn psllw_imm(&mut self, d: Xmm, imm: u8) {
        self.sse_shift_imm(0x71, 6, d, imm);
    }
    pub fn psrlw_imm(&mut self, d: Xmm, imm: u8) {
        self.sse_shift_imm(0x71, 2, d, imm);
    }
    pub fn psraw_imm(&mut self, d: Xmm, imm: u8) {
        self.sse_shift_imm(0x71, 4, d, imm);
    }
    pub fn pslld_imm(&mut self, d: Xmm, imm: u8) {
        self.sse_shift_imm(0x72, 6, d, imm);
    }
    pub fn psrld_imm(&mut self, d: Xmm, imm: u8) {
        self.sse_shift_imm(0x72, 2, d, imm);
    }
    pub fn psrad_imm(&mut self, d: Xmm, imm: u8) {
        self.sse_shift_imm(0x72, 4, d, imm);
    }
    pub fn psllq_imm(&mut self, d: Xmm, imm: u8) {
        self.sse_shift_imm(0x73, 6, d, imm);
    }
    pub fn psrlq_imm(&mut self, d: Xmm, imm: u8) {
        self.sse_shift_imm(0x73, 2, d, imm);
    }
    pub fn psrldq_imm(&mut self, d: Xmm, imm_bytes: u8) {
        self.sse_shift_imm(0x73, 3, d, imm_bytes);
    }
    pub fn pslldq_imm(&mut self, d: Xmm, imm_bytes: u8) {
        self.sse_shift_imm(0x73, 7, d, imm_bytes);
    }

    // Packed float arithmetic / comparisons / rounding / conversions
    pub fn addps(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(None, 0x58, d, s);
    }
    pub fn subps(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(None, 0x5c, d, s);
    }
    pub fn mulps(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(None, 0x59, d, s);
    }
    pub fn divps(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(None, 0x5e, d, s);
    }
    pub fn sqrtps(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(None, 0x51, d, s);
    }
    pub fn minps(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(None, 0x5d, d, s);
    }
    pub fn maxps(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(None, 0x5f, d, s);
    }
    pub fn minps_xm(&mut self, d: Xmm, m: Mem) {
        self.sse_xm(None, 0x5d, d, m);
    }
    pub fn maxps_xm(&mut self, d: Xmm, m: Mem) {
        self.sse_xm(None, 0x5f, d, m);
    }
    pub fn andps_xm(&mut self, d: Xmm, m: Mem) {
        self.sse_xm(None, 0x54, d, m);
    }
    pub fn andnps_xm(&mut self, d: Xmm, m: Mem) {
        self.sse_xm(None, 0x55, d, m);
    }
    pub fn orps_xm(&mut self, d: Xmm, m: Mem) {
        self.sse_xm(None, 0x56, d, m);
    }
    pub fn cmpps(&mut self, d: Xmm, s: Xmm, pred: u8) {
        self.sse_rri(None, 0xc2, d, s, pred);
    }
    pub fn roundps(&mut self, d: Xmm, s: Xmm, mode: u8) {
        self.sse_3a_rri(Some(0x66), 0x08, d, s, mode);
    }
    pub fn addpd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x58, d, s);
    }
    pub fn subpd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x5c, d, s);
    }
    pub fn mulpd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x59, d, s);
    }
    pub fn divpd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x5e, d, s);
    }
    pub fn sqrtpd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x51, d, s);
    }
    pub fn minpd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x5d, d, s);
    }
    pub fn maxpd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x5f, d, s);
    }
    pub fn minpd_xm(&mut self, d: Xmm, m: Mem) {
        self.sse_xm(Some(0x66), 0x5d, d, m);
    }
    pub fn maxpd_xm(&mut self, d: Xmm, m: Mem) {
        self.sse_xm(Some(0x66), 0x5f, d, m);
    }
    pub fn andpd_xm(&mut self, d: Xmm, m: Mem) {
        self.sse_xm(Some(0x66), 0x54, d, m);
    }
    pub fn andnpd_xm(&mut self, d: Xmm, m: Mem) {
        self.sse_xm(Some(0x66), 0x55, d, m);
    }
    pub fn orpd_xm(&mut self, d: Xmm, m: Mem) {
        self.sse_xm(Some(0x66), 0x56, d, m);
    }
    pub fn cmppd(&mut self, d: Xmm, s: Xmm, pred: u8) {
        self.sse_rri(Some(0x66), 0xc2, d, s, pred);
    }
    pub fn roundpd(&mut self, d: Xmm, s: Xmm, mode: u8) {
        self.sse_3a_rri(Some(0x66), 0x09, d, s, mode);
    }
    pub fn cvtdq2ps(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(None, 0x5b, d, s);
    }
    pub fn cvttps2dq(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0xf3), 0x5b, d, s);
    }
    pub fn cvtdq2pd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0xf3), 0xe6, d, s);
    }
    pub fn cvttpd2dq(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0xe6, d, s);
    }
    pub fn cvtps2pd(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(None, 0x5a, d, s);
    }
    pub fn cvtpd2ps(&mut self, d: Xmm, s: Xmm) {
        self.sse_rr(Some(0x66), 0x5a, d, s);
    }

    // Lane extract / insert (SSE2/SSE4.1)
    pub fn pextrb(&mut self, dst: Gp, src: Xmm, lane: u8) {
        self.maybe_vzeroupper();
        assert!(src.id() < 16, "SSE pextrb cannot encode Xmm16..31");
        self.emit_u8(0x66);
        self.rex(false, src.hi(), 0, dst.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x3a);
        self.emit_u8(0x14);
        self.modrm_reg(src.lo(), dst.lo());
        self.emit_u8(lane & 15);
    }
    pub fn pextrw(&mut self, dst: Gp, src: Xmm, lane: u8) {
        self.maybe_vzeroupper();
        assert!(src.id() < 16, "SSE pextrw cannot encode Xmm16..31");
        self.emit_u8(0x66);
        self.rex(false, dst.hi(), 0, src.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0xc5);
        self.modrm_reg(dst.lo(), src.lo());
        self.emit_u8(lane & 7);
    }
    pub fn pextrd(&mut self, dst: Gp, src: Xmm, lane: u8) {
        self.maybe_vzeroupper();
        assert!(src.id() < 16, "SSE pextrd cannot encode Xmm16..31");
        self.emit_u8(0x66);
        self.rex(false, src.hi(), 0, dst.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x3a);
        self.emit_u8(0x16);
        self.modrm_reg(src.lo(), dst.lo());
        self.emit_u8(lane & 3);
    }
    pub fn pextrq(&mut self, dst: Gp, src: Xmm, lane: u8) {
        self.maybe_vzeroupper();
        assert!(src.id() < 16, "SSE pextrq cannot encode Xmm16..31");
        self.emit_u8(0x66);
        self.rex(true, src.hi(), 0, dst.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x3a);
        self.emit_u8(0x16);
        self.modrm_reg(src.lo(), dst.lo());
        self.emit_u8(lane & 1);
    }
    pub fn pinsrb(&mut self, dst: Xmm, src: Gp, lane: u8) {
        self.maybe_vzeroupper();
        assert!(dst.id() < 16, "SSE pinsrb cannot encode Xmm16..31");
        self.emit_u8(0x66);
        self.rex(false, dst.hi(), 0, src.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x3a);
        self.emit_u8(0x20);
        self.modrm_reg(dst.lo(), src.lo());
        self.emit_u8(lane & 15);
    }
    pub fn pinsrw(&mut self, dst: Xmm, src: Gp, lane: u8) {
        self.maybe_vzeroupper();
        assert!(dst.id() < 16, "SSE pinsrw cannot encode Xmm16..31");
        self.emit_u8(0x66);
        self.rex(false, dst.hi(), 0, src.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0xc4);
        self.modrm_reg(dst.lo(), src.lo());
        self.emit_u8(lane & 7);
    }
    pub fn pinsrd(&mut self, dst: Xmm, src: Gp, lane: u8) {
        self.maybe_vzeroupper();
        assert!(dst.id() < 16, "SSE pinsrd cannot encode Xmm16..31");
        self.emit_u8(0x66);
        self.rex(false, dst.hi(), 0, src.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x3a);
        self.emit_u8(0x22);
        self.modrm_reg(dst.lo(), src.lo());
        self.emit_u8(lane & 3);
    }
    pub fn pinsrq(&mut self, dst: Xmm, src: Gp, lane: u8) {
        self.maybe_vzeroupper();
        assert!(dst.id() < 16, "SSE pinsrq cannot encode Xmm16..31");
        self.emit_u8(0x66);
        self.rex(true, dst.hi(), 0, src.hi(), false);
        self.emit_u8(0x0f);
        self.emit_u8(0x3a);
        self.emit_u8(0x22);
        self.modrm_reg(dst.lo(), src.lo());
        self.emit_u8(lane & 1);
    }

    // Memory-lane extract/insert (SSE4.1 / AVX / AVX-512VL+BW+DQ)
    pub fn pinsrb_xm(&mut self, dst: Xmm, mem: Mem, lane: u8) {
        if self.use_vex {
            self.vex_or_evex_mem(3, 1, false, false, 1, dst, Some(dst), mem, 0x20);
            self.emit_u8(lane & 15);
            return;
        }
        self.maybe_vzeroupper();
        assert!(dst.id() < 16, "SSE pinsrb_xm cannot encode Xmm16..31");
        self.emit_u8(0x66);
        self.rex_mem(false, dst.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0x3a);
        self.emit_u8(0x20);
        self.modrm_mem(dst.lo(), mem);
        self.emit_u8(lane & 15);
    }
    pub fn pinsrw_xm(&mut self, dst: Xmm, mem: Mem, lane: u8) {
        if self.use_vex {
            self.vex_or_evex_mem(1, 1, false, false, 2, dst, Some(dst), mem, 0xc4);
            self.emit_u8(lane & 7);
            return;
        }
        self.maybe_vzeroupper();
        assert!(dst.id() < 16, "SSE pinsrw_xm cannot encode Xmm16..31");
        self.emit_u8(0x66);
        self.rex_mem(false, dst.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0xc4);
        self.modrm_mem(dst.lo(), mem);
        self.emit_u8(lane & 7);
    }
    pub fn pinsrd_xm(&mut self, dst: Xmm, mem: Mem, lane: u8) {
        if self.use_vex {
            self.vex_or_evex_mem(3, 1, false, false, 4, dst, Some(dst), mem, 0x22);
            self.emit_u8(lane & 3);
            return;
        }
        self.maybe_vzeroupper();
        assert!(dst.id() < 16, "SSE pinsrd_xm cannot encode Xmm16..31");
        self.emit_u8(0x66);
        self.rex_mem(false, dst.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0x3a);
        self.emit_u8(0x22);
        self.modrm_mem(dst.lo(), mem);
        self.emit_u8(lane & 3);
    }
    pub fn pinsrq_xm(&mut self, dst: Xmm, mem: Mem, lane: u8) {
        if self.use_vex {
            self.vex_or_evex_mem(3, 1, true, true, 8, dst, Some(dst), mem, 0x22);
            self.emit_u8(lane & 1);
            return;
        }
        self.maybe_vzeroupper();
        assert!(dst.id() < 16, "SSE pinsrq_xm cannot encode Xmm16..31");
        self.emit_u8(0x66);
        self.rex_mem(true, dst.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0x3a);
        self.emit_u8(0x22);
        self.modrm_mem(dst.lo(), mem);
        self.emit_u8(lane & 1);
    }
    pub fn pextrb_mx(&mut self, mem: Mem, src: Xmm, lane: u8) {
        if self.use_vex {
            self.vex_or_evex_mem(3, 1, false, false, 1, src, None, mem, 0x14);
            self.emit_u8(lane & 15);
            return;
        }
        self.maybe_vzeroupper();
        assert!(src.id() < 16, "SSE pextrb_mx cannot encode Xmm16..31");
        self.emit_u8(0x66);
        self.rex_mem(false, src.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0x3a);
        self.emit_u8(0x14);
        self.modrm_mem(src.lo(), mem);
        self.emit_u8(lane & 15);
    }
    pub fn pextrw_mx(&mut self, mem: Mem, src: Xmm, lane: u8) {
        if self.use_vex {
            self.vex_or_evex_mem(3, 1, false, false, 2, src, None, mem, 0x15);
            self.emit_u8(lane & 7);
            return;
        }
        self.maybe_vzeroupper();
        assert!(src.id() < 16, "SSE pextrw_mx cannot encode Xmm16..31");
        self.emit_u8(0x66);
        self.rex_mem(false, src.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0x3a);
        self.emit_u8(0x15);
        self.modrm_mem(src.lo(), mem);
        self.emit_u8(lane & 7);
    }
    pub fn pextrd_mx(&mut self, mem: Mem, src: Xmm, lane: u8) {
        if self.use_vex {
            self.vex_or_evex_mem(3, 1, false, false, 4, src, None, mem, 0x16);
            self.emit_u8(lane & 3);
            return;
        }
        self.maybe_vzeroupper();
        assert!(src.id() < 16, "SSE pextrd_mx cannot encode Xmm16..31");
        self.emit_u8(0x66);
        self.rex_mem(false, src.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0x3a);
        self.emit_u8(0x16);
        self.modrm_mem(src.lo(), mem);
        self.emit_u8(lane & 3);
    }
    pub fn pextrq_mx(&mut self, mem: Mem, src: Xmm, lane: u8) {
        if self.use_vex {
            self.vex_or_evex_mem(3, 1, true, true, 8, src, None, mem, 0x16);
            self.emit_u8(lane & 1);
            return;
        }
        self.maybe_vzeroupper();
        assert!(src.id() < 16, "SSE pextrq_mx cannot encode Xmm16..31");
        self.emit_u8(0x66);
        self.rex_mem(true, src.hi(), mem, false);
        self.emit_u8(0x0f);
        self.emit_u8(0x3a);
        self.emit_u8(0x16);
        self.modrm_mem(src.lo(), mem);
        self.emit_u8(lane & 1);
    }
}
