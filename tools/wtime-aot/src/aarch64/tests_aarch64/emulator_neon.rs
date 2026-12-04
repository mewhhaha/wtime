use super::{A64Vm, wasm_f32_max, wasm_f32_min, wasm_f64_max, wasm_f64_min};

impl A64Vm {
    pub(super) fn step_neon(&mut self, insn: u32) -> Result<(), String> {
        let rd = (insn & 31) as usize;
        let rn = ((insn >> 5) & 31) as usize;
        let rm = ((insn >> 16) & 31) as usize;
        if (insn & 0xffff_ffe0) == 0x4f00_0400 {
            // MOVI Vd.16B, #0
            self.v[rd] = [0; 16];
        } else if (insn & 0xfff8_fc00) == 0x4f00_e400 {
            // MOVI Vd.16B, #imm8
            let abc = ((insn >> 16) & 7) as u8;
            let defgh = ((insn >> 5) & 0x1f) as u8;
            self.v[rd] = [(abc << 5) | defgh; 16];
        } else if (insn & 0xbfff_fc00) == 0x0e20_5800 {
            // CNT Vd.8B / 16B
            let q = ((insn >> 30) & 1) != 0;
            let len = if q { 16 } else { 8 };
            let src = self.v[rn];
            let mut out = [0u8; 16];
            for i in 0..len {
                out[i] = src[i].count_ones() as u8;
            }
            self.v[rd] = out;
        } else if (insn & 0xffff_fc00) == 0x0e31_b800 {
            // ADDV Bd, Vn.8B
            let sum: u8 = self.v[rn][0..8].iter().fold(0u8, |a, &b| a.wrapping_add(b));
            self.v[rd] = [0; 16];
            self.v[rd][0] = sum;
        } else if (insn & 0xff3f_fc00) == 0x4e31_b800 {
            // ADDV Vd, Vn.<T> (128-bit)
            let size = (insn >> 22) & 3;
            let src = self.v[rn];
            let mut out = [0u8; 16];
            match size {
                0 => out[0] = src.iter().fold(0u8, |a, &b| a.wrapping_add(b)),
                1 => {
                    let s = (0..8).fold(0u16, |acc, i| {
                        acc.wrapping_add(u16::from_le_bytes(
                            src[2 * i..2 * i + 2].try_into().unwrap(),
                        ))
                    });
                    out[0..2].copy_from_slice(&s.to_le_bytes());
                }
                2 => {
                    let s = (0..4).fold(0u32, |acc, i| {
                        acc.wrapping_add(u32::from_le_bytes(
                            src[4 * i..4 * i + 4].try_into().unwrap(),
                        ))
                    });
                    out[0..4].copy_from_slice(&s.to_le_bytes());
                }
                _ => return Err(format!("A64Vm: bad addv size {size}")),
            }
            self.v[rd] = out;
        } else if (insn & 0xff3f_fc00) == 0x6e30_a800 {
            // UMAXV Vd, Vn.<T> (128-bit)
            let size = (insn >> 22) & 3;
            let src = self.v[rn];
            let mut out = [0u8; 16];
            match size {
                0 => out[0] = *src.iter().max().unwrap(),
                1 => {
                    let m = (0..8)
                        .map(|i| u16::from_le_bytes(src[2 * i..2 * i + 2].try_into().unwrap()))
                        .max()
                        .unwrap();
                    out[0..2].copy_from_slice(&m.to_le_bytes());
                }
                2 => {
                    let m = (0..4)
                        .map(|i| u32::from_le_bytes(src[4 * i..4 * i + 4].try_into().unwrap()))
                        .max()
                        .unwrap();
                    out[0..4].copy_from_slice(&m.to_le_bytes());
                }
                _ => return Err(format!("A64Vm: bad umaxv size {size}")),
            }
            self.v[rd] = out;
        } else if (insn & 0xff3f_fc00) == 0x4e20_9800 {
            // CMEQ Vd.<T>, Vn.<T>, #0 (128-bit)
            let size = (insn >> 22) & 3;
            let src = self.v[rn];
            let mut out = [0u8; 16];
            let elem = 1usize << size;
            for i in 0..(16 / elem) {
                let is_zero = src[i * elem..(i + 1) * elem].iter().all(|&b| b == 0);
                if is_zero {
                    out[i * elem..(i + 1) * elem].fill(0xff);
                }
            }
            self.v[rd] = out;
        } else if (insn & 0xdf3f_ec00) == 0x4e20_0800 {
            // REV64 (U=0, bit12=0), REV32 (U=1, bit12=0), REV16 (U=0, bit12=1) 128-bit
            let u = ((insn >> 29) & 1) != 0;
            let bit12 = ((insn >> 12) & 1) != 0;
            let size = (insn >> 22) & 3;
            let elem = 1usize << size;
            let container = match (u, bit12) {
                (false, false) => 8usize, // REV64
                (true, false) => 4usize,  // REV32
                (false, true) => 2usize,  // REV16
                _ => return Err(format!("A64Vm: invalid rev encoding {insn:#010x}")),
            };
            let src = self.v[rn];
            let mut out = [0u8; 16];
            let elems_per = container / elem;
            for c in 0..(16 / container) {
                let cbase = c * container;
                for e in 0..elems_per {
                    let src_e = elems_per - 1 - e;
                    out[cbase + e * elem..cbase + (e + 1) * elem]
                        .copy_from_slice(&src[cbase + src_e * elem..cbase + (src_e + 1) * elem]);
                }
            }
            self.v[rd] = out;
        } else if (insn & 0xffe0_9c00) == 0x4e00_0000 {
            // TBL Vd.16B, {Vn.16B [, ...]}, Vm.16B (1-reg len=0, 2-reg len=1)
            let len = ((insn >> 13) & 3) as usize;
            let nregs = len + 1;
            let mut tbl = [[0u8; 16]; 4];
            for (k, slot) in tbl.iter_mut().enumerate().take(nregs) {
                *slot = self.v[(rn + k) & 31];
            }
            let idx = self.v[rm];
            let mut out = [0u8; 16];
            let limit = (nregs * 16) as u8;
            for i in 0..16 {
                out[i] = if idx[i] < limit {
                    tbl[(idx[i] >> 4) as usize][(idx[i] & 15) as usize]
                } else {
                    0
                };
            }
            self.v[rd] = out;
        } else if (insn & 0xff20_8c00) == 0x4e00_0800
            && matches!((insn >> 12) & 7, 1 | 2 | 3 | 5 | 6 | 7)
        {
            // AdvSIMD 128-bit permute: UZP1(1), TRN1(2), ZIP1(3), UZP2(5), TRN2(6), ZIP2(7)
            let size = ((insn >> 22) & 3) as usize;
            let op = (insn >> 12) & 7;
            let elem = 1usize << size;
            let n = 16 / elem;
            let half = n / 2;
            let a = self.v[rn];
            let b = self.v[rm];
            let mut out = [0u8; 16];
            for i in 0..n {
                let src_idx = match op {
                    1 => {
                        if i < half {
                            2 * i
                        } else {
                            n + 2 * (i - half)
                        }
                    }
                    5 => {
                        if i < half {
                            2 * i + 1
                        } else {
                            n + 2 * (i - half) + 1
                        }
                    }
                    2 => {
                        if (i & 1) == 0 {
                            i
                        } else {
                            n + (i - 1)
                        }
                    }
                    6 => {
                        if (i & 1) == 0 {
                            i + 1
                        } else {
                            n + i
                        }
                    }
                    3 => {
                        if (i & 1) == 0 {
                            i / 2
                        } else {
                            n + (i / 2)
                        }
                    }
                    7 => {
                        if (i & 1) == 0 {
                            half + i / 2
                        } else {
                            n + half + i / 2
                        }
                    }
                    _ => unreachable!(),
                };
                let (src, idx) = if src_idx < n {
                    (&a, src_idx)
                } else {
                    (&b, src_idx - n)
                };
                out[i * elem..(i + 1) * elem].copy_from_slice(&src[idx * elem..(idx + 1) * elem]);
            }
            self.v[rd] = out;
        } else if (insn & 0xffe0_8400) == 0x6e00_0000 {
            // EXT Vd.16B, Vn.16B, Vm.16B, #imm4
            let imm4 = ((insn >> 11) & 15) as usize;
            let a = self.v[rn];
            let b = self.v[rm];
            let mut out = [0u8; 16];
            for i in 0..16 {
                out[i] = if imm4 + i < 16 {
                    a[imm4 + i]
                } else {
                    b[imm4 + i - 16]
                };
            }
            self.v[rd] = out;
        } else if (insn & 0xff20_fc00) == 0x4e20_cc00 {
            // FMLA (bit 23 == 0) / FMLS (bit 23 == 1) Vd.{4S,2D}, Vn, Vm
            let is_sub = ((insn >> 23) & 1) != 0;
            let is64 = ((insn >> 22) & 1) != 0;
            let acc = self.v[rd];
            let a = self.v[rn];
            let b = self.v[rm];
            let mut out = [0u8; 16];
            if is64 {
                for i in 0..2 {
                    let va = f64::from_le_bytes(a[i * 8..i * 8 + 8].try_into().unwrap());
                    let vb = f64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap());
                    let vc = f64::from_le_bytes(acc[i * 8..i * 8 + 8].try_into().unwrap());
                    let res = if is_sub {
                        (-va).mul_add(vb, vc)
                    } else {
                        va.mul_add(vb, vc)
                    };
                    out[i * 8..i * 8 + 8].copy_from_slice(&res.to_le_bytes());
                }
            } else {
                for i in 0..4 {
                    let va = f32::from_le_bytes(a[i * 4..i * 4 + 4].try_into().unwrap());
                    let vb = f32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap());
                    let vc = f32::from_le_bytes(acc[i * 4..i * 4 + 4].try_into().unwrap());
                    let res = if is_sub {
                        (-va).mul_add(vb, vc)
                    } else {
                        va.mul_add(vb, vc)
                    };
                    out[i * 4..i * 4 + 4].copy_from_slice(&res.to_le_bytes());
                }
            }
            self.v[rd] = out;
        } else if (insn & 0xff3f_fc00) == 0x6e20_6800 {
            // UADALP Vd.<T>, Vn.<2T> (128-bit)
            let size = (insn >> 22) & 3;
            let src = self.v[rn];
            let acc = self.v[rd];
            let mut out = [0u8; 16];
            match size {
                0 => {
                    for i in 0..8 {
                        let a = u16::from_le_bytes(acc[2 * i..2 * i + 2].try_into().unwrap());
                        let s = a
                            .wrapping_add(u16::from(src[2 * i]))
                            .wrapping_add(u16::from(src[2 * i + 1]));
                        out[2 * i..2 * i + 2].copy_from_slice(&s.to_le_bytes());
                    }
                }
                1 => {
                    for i in 0..4 {
                        let cur = u32::from_le_bytes(acc[4 * i..4 * i + 4].try_into().unwrap());
                        let a = u16::from_le_bytes(src[4 * i..4 * i + 2].try_into().unwrap());
                        let b = u16::from_le_bytes(src[4 * i + 2..4 * i + 4].try_into().unwrap());
                        let s = cur.wrapping_add(u32::from(a)).wrapping_add(u32::from(b));
                        out[4 * i..4 * i + 4].copy_from_slice(&s.to_le_bytes());
                    }
                }
                2 => {
                    for i in 0..2 {
                        let cur = u64::from_le_bytes(acc[8 * i..8 * i + 8].try_into().unwrap());
                        let a = u32::from_le_bytes(src[8 * i..8 * i + 4].try_into().unwrap());
                        let b = u32::from_le_bytes(src[8 * i + 4..8 * i + 8].try_into().unwrap());
                        let s = cur.wrapping_add(u64::from(a)).wrapping_add(u64::from(b));
                        out[8 * i..8 * i + 8].copy_from_slice(&s.to_le_bytes());
                    }
                }
                _ => return Err(format!("A64Vm: bad uadalp size {size}")),
            }
            self.v[rd] = out;
        } else if (insn & 0xdf3f_fc00) == 0x4e20_2800 {
            // SADDLP (U=0) / UADDLP (U=1) 128-bit
            let unsigned = ((insn >> 29) & 1) != 0;
            let size = (insn >> 22) & 3;
            let src = self.v[rn];
            let mut out = [0u8; 16];
            match (unsigned, size) {
                (true, 0) => {
                    for i in 0..8 {
                        let s = u16::from(src[2 * i]) + u16::from(src[2 * i + 1]);
                        out[2 * i..2 * i + 2].copy_from_slice(&s.to_le_bytes());
                    }
                }
                (false, 0) => {
                    for i in 0..8 {
                        let s = i16::from(src[2 * i] as i8) + i16::from(src[2 * i + 1] as i8);
                        out[2 * i..2 * i + 2].copy_from_slice(&s.to_le_bytes());
                    }
                }
                (true, 1) => {
                    for i in 0..4 {
                        let a = u16::from_le_bytes(src[4 * i..4 * i + 2].try_into().unwrap());
                        let b = u16::from_le_bytes(src[4 * i + 2..4 * i + 4].try_into().unwrap());
                        out[4 * i..4 * i + 4]
                            .copy_from_slice(&(u32::from(a) + u32::from(b)).to_le_bytes());
                    }
                }
                (false, 1) => {
                    for i in 0..4 {
                        let a = i16::from_le_bytes(src[4 * i..4 * i + 2].try_into().unwrap());
                        let b = i16::from_le_bytes(src[4 * i + 2..4 * i + 4].try_into().unwrap());
                        out[4 * i..4 * i + 4]
                            .copy_from_slice(&(i32::from(a) + i32::from(b)).to_le_bytes());
                    }
                }
                (true, 2) => {
                    for i in 0..2 {
                        let a = u32::from_le_bytes(src[8 * i..8 * i + 4].try_into().unwrap());
                        let b = u32::from_le_bytes(src[8 * i + 4..8 * i + 8].try_into().unwrap());
                        out[8 * i..8 * i + 8]
                            .copy_from_slice(&(u64::from(a) + u64::from(b)).to_le_bytes());
                    }
                }
                (false, 2) => {
                    for i in 0..2 {
                        let a = i32::from_le_bytes(src[8 * i..8 * i + 4].try_into().unwrap());
                        let b = i32::from_le_bytes(src[8 * i + 4..8 * i + 8].try_into().unwrap());
                        out[8 * i..8 * i + 8]
                            .copy_from_slice(&(i64::from(a) + i64::from(b)).to_le_bytes());
                    }
                }
                _ => return Err(format!("A64Vm: bad addlp size {size}")),
            }
            self.v[rd] = out;
        } else if (insn & 0xff3f_fc00) == 0x6e31_a800 {
            // UMINV Vd, Vn (128-bit)
            let size = (insn >> 22) & 3;
            let src = self.v[rn];
            let mut out = [0u8; 16];
            match size {
                0 => out[0] = *src.iter().min().unwrap(),
                1 => {
                    let m = (0..8)
                        .map(|i| u16::from_le_bytes(src[2 * i..2 * i + 2].try_into().unwrap()))
                        .min()
                        .unwrap();
                    out[0..2].copy_from_slice(&m.to_le_bytes());
                }
                2 => {
                    let m = (0..4)
                        .map(|i| u32::from_le_bytes(src[4 * i..4 * i + 4].try_into().unwrap()))
                        .min()
                        .unwrap();
                    out[0..4].copy_from_slice(&m.to_le_bytes());
                }
                _ => return Err(format!("A64Vm: bad uminv size {size}")),
            }
            self.v[rd] = out;
        } else if (insn & 0xdf3f_fc00) == 0x4e20_b800 {
            // ABS (U=0) / NEG (U=1) 128-bit integer
            let is_neg = ((insn >> 29) & 1) != 0;
            let size = (insn >> 22) & 3;
            let src = self.v[rn];
            let mut out = [0u8; 16];
            match size {
                0 => {
                    for i in 0..16 {
                        let x = src[i] as i8;
                        out[i] = (if is_neg {
                            x.wrapping_neg()
                        } else {
                            x.wrapping_abs()
                        }) as u8;
                    }
                }
                1 => {
                    for i in 0..8 {
                        let x = i16::from_le_bytes(src[2 * i..2 * i + 2].try_into().unwrap());
                        let r = if is_neg {
                            x.wrapping_neg()
                        } else {
                            x.wrapping_abs()
                        };
                        out[2 * i..2 * i + 2].copy_from_slice(&r.to_le_bytes());
                    }
                }
                2 => {
                    for i in 0..4 {
                        let x = i32::from_le_bytes(src[4 * i..4 * i + 4].try_into().unwrap());
                        let r = if is_neg {
                            x.wrapping_neg()
                        } else {
                            x.wrapping_abs()
                        };
                        out[4 * i..4 * i + 4].copy_from_slice(&r.to_le_bytes());
                    }
                }
                3 => {
                    for i in 0..2 {
                        let x = i64::from_le_bytes(src[8 * i..8 * i + 8].try_into().unwrap());
                        let r = if is_neg {
                            x.wrapping_neg()
                        } else {
                            x.wrapping_abs()
                        };
                        out[8 * i..8 * i + 8].copy_from_slice(&r.to_le_bytes());
                    }
                }
                _ => unreachable!(),
            }
            self.v[rd] = out;
        } else if (insn & 0xff20_fc00) == 0x4e20_bc00 {
            // ADDP 128-bit pairwise add
            let size = (insn >> 22) & 3;
            let (a, b) = (self.v[rn], self.v[rm]);
            let mut out = [0u8; 16];
            match size {
                0 => {
                    for i in 0..8 {
                        out[i] = a[2 * i].wrapping_add(a[2 * i + 1]);
                        out[8 + i] = b[2 * i].wrapping_add(b[2 * i + 1]);
                    }
                }
                1 => {
                    for i in 0..4 {
                        let x0 = u16::from_le_bytes(a[4 * i..4 * i + 2].try_into().unwrap());
                        let x1 = u16::from_le_bytes(a[4 * i + 2..4 * i + 4].try_into().unwrap());
                        let y0 = u16::from_le_bytes(b[4 * i..4 * i + 2].try_into().unwrap());
                        let y1 = u16::from_le_bytes(b[4 * i + 2..4 * i + 4].try_into().unwrap());
                        out[2 * i..2 * i + 2].copy_from_slice(&x0.wrapping_add(x1).to_le_bytes());
                        out[8 + 2 * i..8 + 2 * i + 2]
                            .copy_from_slice(&y0.wrapping_add(y1).to_le_bytes());
                    }
                }
                2 => {
                    for i in 0..2 {
                        let x0 = u32::from_le_bytes(a[8 * i..8 * i + 4].try_into().unwrap());
                        let x1 = u32::from_le_bytes(a[8 * i + 4..8 * i + 8].try_into().unwrap());
                        let y0 = u32::from_le_bytes(b[8 * i..8 * i + 4].try_into().unwrap());
                        let y1 = u32::from_le_bytes(b[8 * i + 4..8 * i + 8].try_into().unwrap());
                        out[4 * i..4 * i + 4].copy_from_slice(&x0.wrapping_add(x1).to_le_bytes());
                        out[8 + 4 * i..8 + 4 * i + 4]
                            .copy_from_slice(&y0.wrapping_add(y1).to_le_bytes());
                    }
                }
                3 => {
                    let x0 = u64::from_le_bytes(a[0..8].try_into().unwrap());
                    let x1 = u64::from_le_bytes(a[8..16].try_into().unwrap());
                    let y0 = u64::from_le_bytes(b[0..8].try_into().unwrap());
                    let y1 = u64::from_le_bytes(b[8..16].try_into().unwrap());
                    out[0..8].copy_from_slice(&x0.wrapping_add(x1).to_le_bytes());
                    out[8..16].copy_from_slice(&y0.wrapping_add(y1).to_le_bytes());
                }
                _ => unreachable!(),
            }
            self.v[rd] = out;
        } else if (insn & 0xdf20_fc00) == 0x4e20_0c00
            || (insn & 0xdf20_fc00) == 0x4e20_2c00
            || (insn & 0xdf20_fc00) == 0x4e20_3400
            || (insn & 0xdf20_fc00) == 0x4e20_3c00
            || (insn & 0xdf20_fc00) == 0x4e20_4400
            || (insn & 0xdf20_fc00) == 0x4e20_6400
            || (insn & 0xdf20_fc00) == 0x4e20_6c00
            || (insn & 0xff20_fc00) == 0x6e20_8c00
            || (insn & 0xff20_fc00) == 0x6e20_1400
            || (insn & 0xff20_fc00) == 0x6e20_b400
        {
            // Three-same 128-bit integer ops: SQADD/UQADD/SQSUB/UQSUB/CMEQ/CMGT/CMGE/CMHI/CMHS/
            // SSHL/USHL/SMAX/UMAX/SMIN/UMIN/URHADD/SQRDMULH
            let u = ((insn >> 29) & 1) != 0;
            let size = (insn >> 22) & 3;
            let opc = (insn >> 11) & 31;
            let (a, b) = (self.v[rn], self.v[rm]);
            let mut out = [0u8; 16];
            let lane_bytes = 1usize << size;
            let n_lanes = 16 / lane_bytes;
            for i in 0..n_lanes {
                let s = i * lane_bytes;
                match size {
                    0 => {
                        let (au, bu) = (a[s], b[s]);
                        let (ai, bi) = (au as i8, bu as i8);
                        out[s] = match (u, opc) {
                            (false, 0b00001) => ai.saturating_add(bi) as u8,
                            (true, 0b00001) => au.saturating_add(bu),
                            (false, 0b00101) => ai.saturating_sub(bi) as u8,
                            (true, 0b00101) => au.saturating_sub(bu),
                            (true, 0b10001) => {
                                if au == bu {
                                    0xff
                                } else {
                                    0
                                }
                            }
                            (false, 0b00110) => {
                                if ai > bi {
                                    0xff
                                } else {
                                    0
                                }
                            }
                            (false, 0b00111) => {
                                if ai >= bi {
                                    0xff
                                } else {
                                    0
                                }
                            }
                            (true, 0b00110) => {
                                if au > bu {
                                    0xff
                                } else {
                                    0
                                }
                            }
                            (true, 0b00111) => {
                                if au >= bu {
                                    0xff
                                } else {
                                    0
                                }
                            }
                            (false, 0b01100) => ai.max(bi) as u8,
                            (true, 0b01100) => au.max(bu),
                            (false, 0b01101) => ai.min(bi) as u8,
                            (true, 0b01101) => au.min(bu),
                            (true, 0b00010) => ((u16::from(au) + u16::from(bu) + 1) >> 1) as u8,
                            (false, 0b01000) => {
                                let sh = bi;
                                if sh >= 0 {
                                    if sh >= 8 { 0 } else { (ai << sh) as u8 }
                                } else {
                                    let r = (-sh).min(7);
                                    (ai >> r) as u8
                                }
                            }
                            (true, 0b01000) => {
                                let sh = bi;
                                if sh >= 0 {
                                    if sh >= 8 { 0 } else { au << sh }
                                } else if -sh >= 8 {
                                    0
                                } else {
                                    au >> (-sh)
                                }
                            }
                            _ => return Err(format!("A64Vm: bad neon3s8 u={u} opc={opc:#x}")),
                        };
                    }
                    1 => {
                        let au = u16::from_le_bytes(a[s..s + 2].try_into().unwrap());
                        let bu = u16::from_le_bytes(b[s..s + 2].try_into().unwrap());
                        let (ai, bi) = (au as i16, bu as i16);
                        let r: u16 = match (u, opc) {
                            (false, 0b00001) => ai.saturating_add(bi) as u16,
                            (true, 0b00001) => au.saturating_add(bu),
                            (false, 0b00101) => ai.saturating_sub(bi) as u16,
                            (true, 0b00101) => au.saturating_sub(bu),
                            (true, 0b10001) => {
                                if au == bu {
                                    u16::MAX
                                } else {
                                    0
                                }
                            }
                            (false, 0b00110) => {
                                if ai > bi {
                                    u16::MAX
                                } else {
                                    0
                                }
                            }
                            (false, 0b00111) => {
                                if ai >= bi {
                                    u16::MAX
                                } else {
                                    0
                                }
                            }
                            (true, 0b00110) => {
                                if au > bu {
                                    u16::MAX
                                } else {
                                    0
                                }
                            }
                            (true, 0b00111) => {
                                if au >= bu {
                                    u16::MAX
                                } else {
                                    0
                                }
                            }
                            (false, 0b01100) => ai.max(bi) as u16,
                            (true, 0b01100) => au.max(bu),
                            (false, 0b01101) => ai.min(bi) as u16,
                            (true, 0b01101) => au.min(bu),
                            (true, 0b00010) => ((u32::from(au) + u32::from(bu) + 1) >> 1) as u16,
                            (true, 0b10110) => {
                                // SQRDMULH
                                let prod = i32::from(ai) * i32::from(bi);
                                let rounded = (prod + 0x4000) >> 15;
                                rounded.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
                                    as u16
                            }
                            (false, 0b01000) => {
                                let sh = (bu & 0xff) as i8;
                                if sh >= 0 {
                                    if sh >= 16 { 0 } else { (ai << sh) as u16 }
                                } else {
                                    let r = (-sh).min(15);
                                    (ai >> r) as u16
                                }
                            }
                            (true, 0b01000) => {
                                let sh = (bu & 0xff) as i8;
                                if sh >= 0 {
                                    if sh >= 16 { 0 } else { au << sh }
                                } else if -sh >= 16 {
                                    0
                                } else {
                                    au >> (-sh)
                                }
                            }
                            _ => return Err(format!("A64Vm: bad neon3s16 u={u} opc={opc:#x}")),
                        };
                        out[s..s + 2].copy_from_slice(&r.to_le_bytes());
                    }
                    2 => {
                        let au = u32::from_le_bytes(a[s..s + 4].try_into().unwrap());
                        let bu = u32::from_le_bytes(b[s..s + 4].try_into().unwrap());
                        let (ai, bi) = (au as i32, bu as i32);
                        let r: u32 = match (u, opc) {
                            (true, 0b10001) => {
                                if au == bu {
                                    u32::MAX
                                } else {
                                    0
                                }
                            }
                            (false, 0b00110) => {
                                if ai > bi {
                                    u32::MAX
                                } else {
                                    0
                                }
                            }
                            (false, 0b00111) => {
                                if ai >= bi {
                                    u32::MAX
                                } else {
                                    0
                                }
                            }
                            (true, 0b00110) => {
                                if au > bu {
                                    u32::MAX
                                } else {
                                    0
                                }
                            }
                            (true, 0b00111) => {
                                if au >= bu {
                                    u32::MAX
                                } else {
                                    0
                                }
                            }
                            (false, 0b01100) => ai.max(bi) as u32,
                            (true, 0b01100) => au.max(bu),
                            (false, 0b01101) => ai.min(bi) as u32,
                            (true, 0b01101) => au.min(bu),
                            (false, 0b01000) => {
                                let sh = (bu & 0xff) as i8;
                                if sh >= 0 {
                                    if sh >= 32 { 0 } else { (ai << sh) as u32 }
                                } else {
                                    let r = (-sh).min(31);
                                    (ai >> r) as u32
                                }
                            }
                            (true, 0b01000) => {
                                let sh = (bu & 0xff) as i8;
                                if sh >= 0 {
                                    if sh >= 32 { 0 } else { au << sh }
                                } else if -sh >= 32 {
                                    0
                                } else {
                                    au >> (-sh)
                                }
                            }
                            _ => return Err(format!("A64Vm: bad neon3s32 u={u} opc={opc:#x}")),
                        };
                        out[s..s + 4].copy_from_slice(&r.to_le_bytes());
                    }
                    3 => {
                        let au = u64::from_le_bytes(a[s..s + 8].try_into().unwrap());
                        let bu = u64::from_le_bytes(b[s..s + 8].try_into().unwrap());
                        let (ai, bi) = (au as i64, bu as i64);
                        let r: u64 = match (u, opc) {
                            (true, 0b10001) => {
                                if au == bu {
                                    u64::MAX
                                } else {
                                    0
                                }
                            }
                            (false, 0b00110) => {
                                if ai > bi {
                                    u64::MAX
                                } else {
                                    0
                                }
                            }
                            (false, 0b00111) => {
                                if ai >= bi {
                                    u64::MAX
                                } else {
                                    0
                                }
                            }
                            (false, 0b01000) => {
                                let sh = (bu & 0xff) as i8;
                                if sh >= 0 {
                                    if sh >= 64 { 0 } else { (ai << sh) as u64 }
                                } else {
                                    let r = (-sh).min(63);
                                    (ai >> r) as u64
                                }
                            }
                            (true, 0b01000) => {
                                let sh = (bu & 0xff) as i8;
                                if sh >= 0 {
                                    if sh >= 64 { 0 } else { au << sh }
                                } else if -sh >= 64 {
                                    0
                                } else {
                                    au >> (-sh)
                                }
                            }
                            _ => return Err(format!("A64Vm: bad neon3s64 u={u} opc={opc:#x}")),
                        };
                        out[s..s + 8].copy_from_slice(&r.to_le_bytes());
                    }
                    _ => unreachable!(),
                }
            }
            self.v[rd] = out;
        } else if (insn & 0xff80_fc00) == 0x4f00_5400 && ((insn >> 19) & 15) != 0 {
            // SHL Vd.<T>, Vn.<T>, #shift (Q=1)
            let enc = (insn >> 16) & 0x7f;
            let immh = enc >> 3;
            let (size, base_w) = if (immh & 8) != 0 {
                (3, 64)
            } else if (immh & 4) != 0 {
                (2, 32)
            } else if (immh & 2) != 0 {
                (1, 16)
            } else {
                (0, 8)
            };
            let shift = enc - base_w;
            let src = self.v[rn];
            let mut out = [0u8; 16];
            match size {
                0 => {
                    for i in 0..16 {
                        out[i] = src[i].wrapping_shl(shift);
                    }
                }
                1 => {
                    for i in 0..8 {
                        let x = u16::from_le_bytes(src[2 * i..2 * i + 2].try_into().unwrap());
                        out[2 * i..2 * i + 2].copy_from_slice(&x.wrapping_shl(shift).to_le_bytes());
                    }
                }
                2 => {
                    for i in 0..4 {
                        let x = u32::from_le_bytes(src[4 * i..4 * i + 4].try_into().unwrap());
                        out[4 * i..4 * i + 4].copy_from_slice(&x.wrapping_shl(shift).to_le_bytes());
                    }
                }
                3 => {
                    for i in 0..2 {
                        let x = u64::from_le_bytes(src[8 * i..8 * i + 8].try_into().unwrap());
                        out[8 * i..8 * i + 8].copy_from_slice(&x.wrapping_shl(shift).to_le_bytes());
                    }
                }
                _ => unreachable!(),
            }
            self.v[rd] = out;
        } else if (insn & 0xdf80_fc00) == 0x4f00_0400 && ((insn >> 19) & 15) != 0 {
            // SSHR (U=0) / USHR (U=1) Vd.<T>, Vn.<T>, #shift (Q=1)
            let unsigned = ((insn >> 29) & 1) != 0;
            let enc = (insn >> 16) & 0x7f;
            let immh = enc >> 3;
            let (size, base_w) = if (immh & 8) != 0 {
                (3, 128)
            } else if (immh & 4) != 0 {
                (2, 64)
            } else if (immh & 2) != 0 {
                (1, 32)
            } else {
                (0, 16)
            };
            let shift = base_w - enc;
            let src = self.v[rn];
            let mut out = [0u8; 16];
            match size {
                0 => {
                    for i in 0..16 {
                        out[i] = if unsigned {
                            if shift >= 8 { 0 } else { src[i] >> shift }
                        } else {
                            ((src[i] as i8) >> shift.min(7)) as u8
                        };
                    }
                }
                1 => {
                    for i in 0..8 {
                        if unsigned {
                            let x = u16::from_le_bytes(src[2 * i..2 * i + 2].try_into().unwrap());
                            let r = if shift >= 16 { 0 } else { x >> shift };
                            out[2 * i..2 * i + 2].copy_from_slice(&r.to_le_bytes());
                        } else {
                            let x = i16::from_le_bytes(src[2 * i..2 * i + 2].try_into().unwrap());
                            out[2 * i..2 * i + 2]
                                .copy_from_slice(&(x >> shift.min(15)).to_le_bytes());
                        }
                    }
                }
                2 => {
                    for i in 0..4 {
                        if unsigned {
                            let x = u32::from_le_bytes(src[4 * i..4 * i + 4].try_into().unwrap());
                            let r = if shift >= 32 { 0 } else { x >> shift };
                            out[4 * i..4 * i + 4].copy_from_slice(&r.to_le_bytes());
                        } else {
                            let x = i32::from_le_bytes(src[4 * i..4 * i + 4].try_into().unwrap());
                            out[4 * i..4 * i + 4]
                                .copy_from_slice(&(x >> shift.min(31)).to_le_bytes());
                        }
                    }
                }
                3 => {
                    for i in 0..2 {
                        if unsigned {
                            let x = u64::from_le_bytes(src[8 * i..8 * i + 8].try_into().unwrap());
                            let r = if shift >= 64 { 0 } else { x >> shift };
                            out[8 * i..8 * i + 8].copy_from_slice(&r.to_le_bytes());
                        } else {
                            let x = i64::from_le_bytes(src[8 * i..8 * i + 8].try_into().unwrap());
                            out[8 * i..8 * i + 8]
                                .copy_from_slice(&(x >> shift.min(63)).to_le_bytes());
                        }
                    }
                }
                _ => unreachable!(),
            }
            self.v[rd] = out;
        } else if (insn & 0xbf20_fc00) == 0x2e20_0000 {
            // UADDL / UADDL2
            let high = ((insn >> 30) & 1) != 0;
            let size = (insn >> 22) & 3;
            let (a, b) = (self.v[rn], self.v[rm]);
            let base = if high { 8 } else { 0 };
            let mut out = [0u8; 16];
            match size {
                0 => {
                    for i in 0..8 {
                        let r = u16::from(a[base + i]) + u16::from(b[base + i]);
                        out[2 * i..2 * i + 2].copy_from_slice(&r.to_le_bytes());
                    }
                }
                1 => {
                    for i in 0..4 {
                        let x = u16::from_le_bytes(
                            a[base + 2 * i..base + 2 * i + 2].try_into().unwrap(),
                        );
                        let y = u16::from_le_bytes(
                            b[base + 2 * i..base + 2 * i + 2].try_into().unwrap(),
                        );
                        out[4 * i..4 * i + 4]
                            .copy_from_slice(&(u32::from(x) + u32::from(y)).to_le_bytes());
                    }
                }
                2 => {
                    for i in 0..2 {
                        let x = u32::from_le_bytes(
                            a[base + 4 * i..base + 4 * i + 4].try_into().unwrap(),
                        );
                        let y = u32::from_le_bytes(
                            b[base + 4 * i..base + 4 * i + 4].try_into().unwrap(),
                        );
                        out[8 * i..8 * i + 8]
                            .copy_from_slice(&(u64::from(x) + u64::from(y)).to_le_bytes());
                    }
                }
                _ => return Err(format!("A64Vm: bad uaddl size {size}")),
            }
            self.v[rd] = out;
        } else if (insn & 0xbf20_fc00) == 0x2e20_1000 {
            // UADDW / UADDW2
            let high = ((insn >> 30) & 1) != 0;
            let size = (insn >> 22) & 3;
            let (a, b) = (self.v[rn], self.v[rm]);
            let base = if high { 8 } else { 0 };
            let mut out = [0u8; 16];
            match size {
                0 => {
                    for i in 0..8 {
                        let x = u16::from_le_bytes(a[2 * i..2 * i + 2].try_into().unwrap());
                        let r = x.wrapping_add(u16::from(b[base + i]));
                        out[2 * i..2 * i + 2].copy_from_slice(&r.to_le_bytes());
                    }
                }
                1 => {
                    for i in 0..4 {
                        let x = u32::from_le_bytes(a[4 * i..4 * i + 4].try_into().unwrap());
                        let y = u16::from_le_bytes(
                            b[base + 2 * i..base + 2 * i + 2].try_into().unwrap(),
                        );
                        out[4 * i..4 * i + 4]
                            .copy_from_slice(&x.wrapping_add(u32::from(y)).to_le_bytes());
                    }
                }
                2 => {
                    for i in 0..2 {
                        let x = u64::from_le_bytes(a[8 * i..8 * i + 8].try_into().unwrap());
                        let y = u32::from_le_bytes(
                            b[base + 4 * i..base + 4 * i + 4].try_into().unwrap(),
                        );
                        out[8 * i..8 * i + 8]
                            .copy_from_slice(&x.wrapping_add(u64::from(y)).to_le_bytes());
                    }
                }
                _ => return Err(format!("A64Vm: bad uaddw size {size}")),
            }
            self.v[rd] = out;
        } else if (insn & 0x9f80_fc00) == 0x0f00_a400 {
            // SXTL / SXTL2 / UXTL / UXTL2
            let high = ((insn >> 30) & 1) != 0;
            let unsigned = ((insn >> 29) & 1) != 0;
            let immh = (insn >> 19) & 15;
            let src = self.v[rn];
            let base = if high { 8 } else { 0 };
            let mut out = [0u8; 16];
            match immh {
                1 => {
                    for i in 0..8 {
                        let b = src[base + i];
                        let w: u16 = if unsigned {
                            u16::from(b)
                        } else {
                            i16::from(b as i8) as u16
                        };
                        out[2 * i..2 * i + 2].copy_from_slice(&w.to_le_bytes());
                    }
                }
                2 => {
                    for i in 0..4 {
                        let h = u16::from_le_bytes(
                            src[base + 2 * i..base + 2 * i + 2].try_into().unwrap(),
                        );
                        let w: u32 = if unsigned {
                            u32::from(h)
                        } else {
                            i32::from(h as i16) as u32
                        };
                        out[4 * i..4 * i + 4].copy_from_slice(&w.to_le_bytes());
                    }
                }
                4 => {
                    for i in 0..2 {
                        let s = u32::from_le_bytes(
                            src[base + 4 * i..base + 4 * i + 4].try_into().unwrap(),
                        );
                        let d: u64 = if unsigned {
                            u64::from(s)
                        } else {
                            i64::from(s as i32) as u64
                        };
                        out[8 * i..8 * i + 8].copy_from_slice(&d.to_le_bytes());
                    }
                }
                _ => return Err(format!("A64Vm: bad xtl immh {immh}")),
            }
            self.v[rd] = out;
        } else if (insn & 0x9f3f_fc00) == 0x0e21_4800 || (insn & 0xbf3f_fc00) == 0x2e21_2800 {
            // SQXTN (U=0,0x4800) / UQXTN (U=1,0x4800) / SQXTUN (U=1,0x2800) + Q=1 variants
            let high = ((insn >> 30) & 1) != 0;
            let u = ((insn >> 29) & 1) != 0;
            let is_sqxtun = (insn & 0x0000_f000) == 0x0000_2000;
            let size = (insn >> 22) & 3;
            let src = self.v[rn];
            let mut out = if high { self.v[rd] } else { [0u8; 16] };
            let base = if high { 8 } else { 0 };
            match size {
                0 => {
                    for i in 0..8 {
                        let raw = u16::from_le_bytes(src[2 * i..2 * i + 2].try_into().unwrap());
                        out[base + i] = if is_sqxtun {
                            (raw as i16).clamp(0, 255) as u8
                        } else if u {
                            raw.min(255) as u8
                        } else {
                            (raw as i16).clamp(-128, 127) as i8 as u8
                        };
                    }
                }
                1 => {
                    for i in 0..4 {
                        let raw = u32::from_le_bytes(src[4 * i..4 * i + 4].try_into().unwrap());
                        let h: u16 = if is_sqxtun {
                            (raw as i32).clamp(0, 65535) as u16
                        } else if u {
                            raw.min(65535) as u16
                        } else {
                            (raw as i32).clamp(-32768, 32767) as i16 as u16
                        };
                        out[base + 2 * i..base + 2 * i + 2].copy_from_slice(&h.to_le_bytes());
                    }
                }
                2 => {
                    for i in 0..2 {
                        let raw = u64::from_le_bytes(src[8 * i..8 * i + 8].try_into().unwrap());
                        let w: u32 = if is_sqxtun {
                            (raw as i64).clamp(0, i64::from(u32::MAX)) as u32
                        } else if u {
                            raw.min(u64::from(u32::MAX)) as u32
                        } else {
                            (raw as i64).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
                                as u32
                        };
                        out[base + 4 * i..base + 4 * i + 4].copy_from_slice(&w.to_le_bytes());
                    }
                }
                _ => return Err(format!("A64Vm: bad sqxt*n/uqxtn size {size}")),
            }
            self.v[rd] = out;
        } else if (insn & 0xbf3f_fc00) == 0x0e21_2800 {
            // XTN / XTN2 (extract narrow low half of each lane)
            let high = ((insn >> 30) & 1) != 0;
            let size = (insn >> 22) & 3;
            let src = self.v[rn];
            let mut out = if high { self.v[rd] } else { [0u8; 16] };
            let base = if high { 8 } else { 0 };
            let narrow_bytes = 1usize << size;
            let wide_bytes = narrow_bytes * 2;
            let n = 16 / wide_bytes;
            for i in 0..n {
                out[base + i * narrow_bytes..base + (i + 1) * narrow_bytes]
                    .copy_from_slice(&src[i * wide_bytes..i * wide_bytes + narrow_bytes]);
            }
            self.v[rd] = out;
        } else if (insn & 0xbf3f_fc00) == 0x2e21_3800 {
            // SHLL / SHLL2 (shift left long by element width: 8/16/32)
            let high = ((insn >> 30) & 1) != 0;
            let size = (insn >> 22) & 3;
            let src = self.v[rn];
            let base = if high { 8 } else { 0 };
            let mut out = [0u8; 16];
            match size {
                0 => {
                    for i in 0..8 {
                        let r = u16::from(src[base + i]) << 8;
                        out[2 * i..2 * i + 2].copy_from_slice(&r.to_le_bytes());
                    }
                }
                1 => {
                    for i in 0..4 {
                        let h = u16::from_le_bytes(
                            src[base + 2 * i..base + 2 * i + 2].try_into().unwrap(),
                        );
                        let r = u32::from(h) << 16;
                        out[4 * i..4 * i + 4].copy_from_slice(&r.to_le_bytes());
                    }
                }
                2 => {
                    for i in 0..2 {
                        let w = u32::from_le_bytes(
                            src[base + 4 * i..base + 4 * i + 4].try_into().unwrap(),
                        );
                        let r = u64::from(w) << 32;
                        out[8 * i..8 * i + 8].copy_from_slice(&r.to_le_bytes());
                    }
                }
                _ => return Err(format!("A64Vm: bad shll size {size}")),
            }
            self.v[rd] = out;
        } else if (insn & 0xbf20_fc00) == 0x2e20_8000 {
            // UMLAL / UMLAL2 (unsigned multiply-accumulate long)
            let high = ((insn >> 30) & 1) != 0;
            let size = (insn >> 22) & 3;
            let (a, b, acc) = (self.v[rn], self.v[rm], self.v[rd]);
            let base = if high { 8 } else { 0 };
            let mut out = [0u8; 16];
            match size {
                0 => {
                    for i in 0..8 {
                        let cur = u16::from_le_bytes(acc[2 * i..2 * i + 2].try_into().unwrap());
                        let r = cur.wrapping_add(u16::from(a[base + i]) * u16::from(b[base + i]));
                        out[2 * i..2 * i + 2].copy_from_slice(&r.to_le_bytes());
                    }
                }
                1 => {
                    for i in 0..4 {
                        let cur = u32::from_le_bytes(acc[4 * i..4 * i + 4].try_into().unwrap());
                        let x = u16::from_le_bytes(
                            a[base + 2 * i..base + 2 * i + 2].try_into().unwrap(),
                        );
                        let y = u16::from_le_bytes(
                            b[base + 2 * i..base + 2 * i + 2].try_into().unwrap(),
                        );
                        let r = cur.wrapping_add(u32::from(x) * u32::from(y));
                        out[4 * i..4 * i + 4].copy_from_slice(&r.to_le_bytes());
                    }
                }
                2 => {
                    for i in 0..2 {
                        let cur = u64::from_le_bytes(acc[8 * i..8 * i + 8].try_into().unwrap());
                        let x = u32::from_le_bytes(
                            a[base + 4 * i..base + 4 * i + 4].try_into().unwrap(),
                        );
                        let y = u32::from_le_bytes(
                            b[base + 4 * i..base + 4 * i + 4].try_into().unwrap(),
                        );
                        let r = cur.wrapping_add(u64::from(x) * u64::from(y));
                        out[8 * i..8 * i + 8].copy_from_slice(&r.to_le_bytes());
                    }
                }
                _ => return Err(format!("A64Vm: bad umlal size {size}")),
            }
            self.v[rd] = out;
        } else if (insn & 0x9f20_fc00) == 0x0e20_c000 {
            // SMULL / SMULL2 / UMULL / UMULL2
            let high = ((insn >> 30) & 1) != 0;
            let unsigned = ((insn >> 29) & 1) != 0;
            let size = (insn >> 22) & 3;
            let (a, b) = (self.v[rn], self.v[rm]);
            let base = if high { 8 } else { 0 };
            let mut out = [0u8; 16];
            match size {
                0 => {
                    for i in 0..8 {
                        let r: u16 = if unsigned {
                            u16::from(a[base + i]) * u16::from(b[base + i])
                        } else {
                            (i16::from(a[base + i] as i8) * i16::from(b[base + i] as i8)) as u16
                        };
                        out[2 * i..2 * i + 2].copy_from_slice(&r.to_le_bytes());
                    }
                }
                1 => {
                    for i in 0..4 {
                        let x = u16::from_le_bytes(
                            a[base + 2 * i..base + 2 * i + 2].try_into().unwrap(),
                        );
                        let y = u16::from_le_bytes(
                            b[base + 2 * i..base + 2 * i + 2].try_into().unwrap(),
                        );
                        let r: u32 = if unsigned {
                            u32::from(x) * u32::from(y)
                        } else {
                            (i32::from(x as i16) * i32::from(y as i16)) as u32
                        };
                        out[4 * i..4 * i + 4].copy_from_slice(&r.to_le_bytes());
                    }
                }
                2 => {
                    for i in 0..2 {
                        let x = u32::from_le_bytes(
                            a[base + 4 * i..base + 4 * i + 4].try_into().unwrap(),
                        );
                        let y = u32::from_le_bytes(
                            b[base + 4 * i..base + 4 * i + 4].try_into().unwrap(),
                        );
                        let r: u64 = if unsigned {
                            u64::from(x) * u64::from(y)
                        } else {
                            (i64::from(x as i32) * i64::from(y as i32)) as u64
                        };
                        out[8 * i..8 * i + 8].copy_from_slice(&r.to_le_bytes());
                    }
                }
                _ => return Err(format!("A64Vm: bad mull size {size}")),
            }
            self.v[rd] = out;
        } else if matches!(
            insn & 0xffbf_fc00,
            0x4e21_8800
                | 0x4e21_9800
                | 0x4ea1_8800
                | 0x4ea1_9800
                | 0x4e21_d800
                | 0x6e21_d800
                | 0x4ea1_b800
                | 0x6ea1_b800
        ) {
            // Vector FP round & int<->fp convert (FRINTN/M/P/Z, SCVTF, UCVTF, FCVTZS, FCVTZU)
            let is64 = ((insn >> 22) & 1) != 0;
            let tag = insn & 0xffbf_fc00;
            let a = self.v[rn];
            let mut out = [0u8; 16];
            if is64 {
                for i in 0..2 {
                    let s = 8 * i;
                    let raw = u64::from_le_bytes(a[s..s + 8].try_into().unwrap());
                    let f = f64::from_bits(raw);
                    let bits: u64 = match tag {
                        0x4e21_8800 => f.round_ties_even().to_bits(),
                        0x4e21_9800 => f.floor().to_bits(),
                        0x4ea1_8800 => f.ceil().to_bits(),
                        0x4ea1_9800 => f.trunc().to_bits(),
                        0x4e21_d800 => ((raw as i64) as f64).to_bits(),
                        0x6e21_d800 => (raw as f64).to_bits(),
                        0x4ea1_b800 => (f as i64) as u64,
                        0x6ea1_b800 => f as u64,
                        _ => unreachable!(),
                    };
                    out[s..s + 8].copy_from_slice(&bits.to_le_bytes());
                }
            } else {
                for i in 0..4 {
                    let s = 4 * i;
                    let raw = u32::from_le_bytes(a[s..s + 4].try_into().unwrap());
                    let f = f32::from_bits(raw);
                    let bits: u32 = match tag {
                        0x4e21_8800 => f.round_ties_even().to_bits(),
                        0x4e21_9800 => f.floor().to_bits(),
                        0x4ea1_8800 => f.ceil().to_bits(),
                        0x4ea1_9800 => f.trunc().to_bits(),
                        0x4e21_d800 => ((raw as i32) as f32).to_bits(),
                        0x6e21_d800 => (raw as f32).to_bits(),
                        0x4ea1_b800 => (f as i32) as u32,
                        0x6ea1_b800 => f as u32,
                        _ => unreachable!(),
                    };
                    out[s..s + 4].copy_from_slice(&bits.to_le_bytes());
                }
            }
            self.v[rd] = out;
        } else if (insn & 0xffff_fc00) == 0x0e61_6800 {
            // FCVTN Vd.2S, Vn.2D (clears upper 64 bits)
            let a = self.v[rn];
            let mut out = [0u8; 16];
            for i in 0..2 {
                let d = f64::from_le_bytes(a[8 * i..8 * i + 8].try_into().unwrap());
                out[4 * i..4 * i + 4].copy_from_slice(&(d as f32).to_le_bytes());
            }
            self.v[rd] = out;
        } else if (insn & 0xffff_fc00) == 0x0e61_7800 {
            // FCVTL Vd.2D, Vn.2S
            let a = self.v[rn];
            let mut out = [0u8; 16];
            for i in 0..2 {
                let s = f32::from_le_bytes(a[4 * i..4 * i + 4].try_into().unwrap());
                out[8 * i..8 * i + 8].copy_from_slice(&f64::from(s).to_le_bytes());
            }
            self.v[rd] = out;
        } else if (insn & 0xdf20_fc00) == 0x4e20_1c00 {
            // Bitwise 16B: AND, BIC, ORR, EOR, BSL
            let u = ((insn >> 29) & 1) != 0;
            let sz = (insn >> 22) & 3;
            let (a, b, d0) = (self.v[rn], self.v[rm], self.v[rd]);
            let mut out = [0u8; 16];
            for i in 0..16 {
                out[i] = match (u, sz) {
                    (false, 0) => a[i] & b[i],
                    (false, 1) => a[i] & !b[i],
                    (false, 2) => a[i] | b[i],
                    (true, 0) => a[i] ^ b[i],
                    (true, 1) => (a[i] & d0[i]) | (b[i] & !d0[i]),
                    _ => return Err(format!("A64Vm: bad neon bitop {insn:#010x}")),
                };
            }
            self.v[rd] = out;
        } else if (insn & 0xffff_fc00) == 0x6e20_5800 {
            // NOT Vd.16B, Vn.16B
            let src = self.v[rn];
            for (dst, &s) in self.v[rd].iter_mut().zip(&src) {
                *dst = !s;
            }
        } else if (insn & 0xdf20_fc00) == 0x4e20_8400 {
            // ADD / SUB 128-bit vector
            let is_sub = ((insn >> 29) & 1) != 0;
            let size = (insn >> 22) & 3;
            let (a, b) = (self.v[rn], self.v[rm]);
            let mut out = [0u8; 16];
            match size {
                0 => {
                    for i in 0..16 {
                        out[i] = if is_sub {
                            a[i].wrapping_sub(b[i])
                        } else {
                            a[i].wrapping_add(b[i])
                        };
                    }
                }
                1 => {
                    for i in 0..8 {
                        let x = u16::from_le_bytes(a[2 * i..2 * i + 2].try_into().unwrap());
                        let y = u16::from_le_bytes(b[2 * i..2 * i + 2].try_into().unwrap());
                        let r = if is_sub {
                            x.wrapping_sub(y)
                        } else {
                            x.wrapping_add(y)
                        };
                        out[2 * i..2 * i + 2].copy_from_slice(&r.to_le_bytes());
                    }
                }
                2 => {
                    for i in 0..4 {
                        let x = u32::from_le_bytes(a[4 * i..4 * i + 4].try_into().unwrap());
                        let y = u32::from_le_bytes(b[4 * i..4 * i + 4].try_into().unwrap());
                        let r = if is_sub {
                            x.wrapping_sub(y)
                        } else {
                            x.wrapping_add(y)
                        };
                        out[4 * i..4 * i + 4].copy_from_slice(&r.to_le_bytes());
                    }
                }
                3 => {
                    for i in 0..2 {
                        let x = u64::from_le_bytes(a[8 * i..8 * i + 8].try_into().unwrap());
                        let y = u64::from_le_bytes(b[8 * i..8 * i + 8].try_into().unwrap());
                        let r = if is_sub {
                            x.wrapping_sub(y)
                        } else {
                            x.wrapping_add(y)
                        };
                        out[8 * i..8 * i + 8].copy_from_slice(&r.to_le_bytes());
                    }
                }
                _ => unreachable!(),
            }
            self.v[rd] = out;
        } else if (insn & 0xff20_fc00) == 0x4e20_9c00 {
            // MUL 128-bit vector
            let size = (insn >> 22) & 3;
            let (a, b) = (self.v[rn], self.v[rm]);
            let mut out = [0u8; 16];
            match size {
                1 => {
                    for i in 0..8 {
                        let x = u16::from_le_bytes(a[2 * i..2 * i + 2].try_into().unwrap());
                        let y = u16::from_le_bytes(b[2 * i..2 * i + 2].try_into().unwrap());
                        out[2 * i..2 * i + 2].copy_from_slice(&x.wrapping_mul(y).to_le_bytes());
                    }
                }
                2 => {
                    for i in 0..4 {
                        let x = u32::from_le_bytes(a[4 * i..4 * i + 4].try_into().unwrap());
                        let y = u32::from_le_bytes(b[4 * i..4 * i + 4].try_into().unwrap());
                        out[4 * i..4 * i + 4].copy_from_slice(&x.wrapping_mul(y).to_le_bytes());
                    }
                }
                _ => return Err(format!("A64Vm: bad neon mul size {size}")),
            }
            self.v[rd] = out;
        } else if matches!(
            insn & 0xffa0_fc00,
            0x4e20_d400
                | 0x4ea0_d400
                | 0x6e20_dc00
                | 0x6e20_fc00
                | 0x4e20_f400
                | 0x4ea0_f400
                | 0x6ea0_e400
                | 0x6e20_e400
                | 0x4e20_e400
        ) {
            // FP 128-bit binary (fadd/fsub/fmul/fdiv/fmax/fmin/fcmgt/fcmge/fcmeq)
            let is64 = ((insn >> 22) & 1) != 0;
            let op_id = insn & 0xffa0_fc00;
            let (a, b) = (self.v[rn], self.v[rm]);
            let mut out = [0u8; 16];
            if is64 {
                for i in 0..2 {
                    let x = f64::from_le_bytes(a[8 * i..8 * i + 8].try_into().unwrap());
                    let y = f64::from_le_bytes(b[8 * i..8 * i + 8].try_into().unwrap());
                    let bits: u64 = match op_id {
                        0x4e20_d400 => (x + y).to_bits(),
                        0x4ea0_d400 => (x - y).to_bits(),
                        0x6e20_dc00 => (x * y).to_bits(),
                        0x6e20_fc00 => (x / y).to_bits(),
                        0x4e20_f400 => wasm_f64_max(x, y).to_bits(),
                        0x4ea0_f400 => wasm_f64_min(x, y).to_bits(),
                        0x6ea0_e400 => {
                            if x > y {
                                u64::MAX
                            } else {
                                0
                            }
                        }
                        0x6e20_e400 => {
                            if x >= y {
                                u64::MAX
                            } else {
                                0
                            }
                        }
                        0x4e20_e400 => {
                            if x == y {
                                u64::MAX
                            } else {
                                0
                            }
                        }
                        _ => return Err(format!("A64Vm: bad neon fp64 op {op_id:#x}")),
                    };
                    out[8 * i..8 * i + 8].copy_from_slice(&bits.to_le_bytes());
                }
            } else {
                for i in 0..4 {
                    let x = f32::from_le_bytes(a[4 * i..4 * i + 4].try_into().unwrap());
                    let y = f32::from_le_bytes(b[4 * i..4 * i + 4].try_into().unwrap());
                    let bits: u32 = match op_id {
                        0x4e20_d400 => (x + y).to_bits(),
                        0x4ea0_d400 => (x - y).to_bits(),
                        0x6e20_dc00 => (x * y).to_bits(),
                        0x6e20_fc00 => (x / y).to_bits(),
                        0x4e20_f400 => wasm_f32_max(x, y).to_bits(),
                        0x4ea0_f400 => wasm_f32_min(x, y).to_bits(),
                        0x6ea0_e400 => {
                            if x > y {
                                u32::MAX
                            } else {
                                0
                            }
                        }
                        0x6e20_e400 => {
                            if x >= y {
                                u32::MAX
                            } else {
                                0
                            }
                        }
                        0x4e20_e400 => {
                            if x == y {
                                u32::MAX
                            } else {
                                0
                            }
                        }
                        _ => return Err(format!("A64Vm: bad neon fp32 op {op_id:#x}")),
                    };
                    out[4 * i..4 * i + 4].copy_from_slice(&bits.to_le_bytes());
                }
            }
            self.v[rd] = out;
        } else if (insn & 0xdfbe_fc00) == 0x4ea0_f800 {
            // FABS / FNEG / FSQRT 128-bit
            let is64 = ((insn >> 22) & 1) != 0;
            let u = ((insn >> 29) & 1) != 0;
            let sqrt = ((insn >> 16) & 1) != 0;
            let a = self.v[rn];
            let mut out = [0u8; 16];
            if is64 {
                for i in 0..2 {
                    let x = f64::from_le_bytes(a[8 * i..8 * i + 8].try_into().unwrap());
                    let r = if sqrt {
                        x.sqrt()
                    } else if u {
                        -x
                    } else {
                        x.abs()
                    };
                    out[8 * i..8 * i + 8].copy_from_slice(&r.to_le_bytes());
                }
            } else {
                for i in 0..4 {
                    let x = f32::from_le_bytes(a[4 * i..4 * i + 4].try_into().unwrap());
                    let r = if sqrt {
                        x.sqrt()
                    } else if u {
                        -x
                    } else {
                        x.abs()
                    };
                    out[4 * i..4 * i + 4].copy_from_slice(&r.to_le_bytes());
                }
            }
            self.v[rd] = out;
        } else if (insn & 0xffe0_fc00) == 0x4e00_0c00 {
            // DUP Vd.<T>, Rn
            let imm5 = (insn >> 16) & 31;
            let tz = imm5.trailing_zeros();
            let sz = 1usize << tz;
            let val = self.get_x(rn as u8, false).to_le_bytes();
            for i in 0..(16 / sz) {
                self.v[rd][i * sz..(i + 1) * sz].copy_from_slice(&val[0..sz]);
            }
        } else if (insn & 0xffe0_fc00) == 0x4e00_0400 {
            // DUP Vd.<T>, Vn.<t>[lane]
            let imm5 = (insn >> 16) & 31;
            let tz = imm5.trailing_zeros();
            let sz = 1usize << tz;
            let lane = (imm5 >> (tz + 1)) as usize;
            let elt = self.v[rn][lane * sz..(lane + 1) * sz].to_vec();
            for i in 0..(16 / sz) {
                self.v[rd][i * sz..(i + 1) * sz].copy_from_slice(&elt);
            }
        } else if (insn & 0xbfe0_ec00) == 0x0e00_2c00 {
            // UMOV / SMOV
            let is_signed = ((insn >> 12) & 1) == 0;
            let is64 = ((insn >> 30) & 1) != 0;
            let imm5 = (insn >> 16) & 31;
            let tz = imm5.trailing_zeros();
            let sz = 1usize << tz;
            let lane = (imm5 >> (tz + 1)) as usize;
            let slice = &self.v[rn][lane * sz..(lane + 1) * sz];
            let res: u64 = match (sz, is_signed, is64) {
                (1, false, _) => u64::from(slice[0]),
                (1, true, false) => u64::from((slice[0] as i8) as i32 as u32),
                (1, true, true) => (slice[0] as i8) as i64 as u64,
                (2, false, _) => u64::from(u16::from_le_bytes(slice.try_into().unwrap())),
                (2, true, false) => {
                    u64::from((i16::from_le_bytes(slice.try_into().unwrap())) as i32 as u32)
                }
                (2, true, true) => (i16::from_le_bytes(slice.try_into().unwrap())) as i64 as u64,
                (4, false, _) => u64::from(u32::from_le_bytes(slice.try_into().unwrap())),
                (4, true, _) => (i32::from_le_bytes(slice.try_into().unwrap())) as i64 as u64,
                (8, _, _) => u64::from_le_bytes(slice.try_into().unwrap()),
                _ => return Err(format!("A64Vm: bad umov/smov sz={sz}")),
            };
            self.set_x(rd as u8, res, false);
        } else if (insn & 0xffe0_fc00) == 0x4e00_1c00 {
            // INS Vd.<t>[lane], Rn
            let imm5 = (insn >> 16) & 31;
            let tz = imm5.trailing_zeros();
            let sz = 1usize << tz;
            let lane = (imm5 >> (tz + 1)) as usize;
            let val = self.get_x(rn as u8, false).to_le_bytes();
            self.v[rd][lane * sz..(lane + 1) * sz].copy_from_slice(&val[0..sz]);
        } else if (insn & 0xffe0_8400) == 0x6e00_0400 {
            // INS Vd.<t>[dst_lane], Vn.<t>[src_lane]
            let imm5 = (insn >> 16) & 31;
            let imm4 = (insn >> 11) & 15;
            let tz = imm5.trailing_zeros();
            let sz = 1usize << tz;
            let dl = (imm5 >> (tz + 1)) as usize;
            let sl = (imm4 >> tz) as usize;
            let elt = self.v[rn][sl * sz..(sl + 1) * sz].to_vec();
            self.v[rd][dl * sz..(dl + 1) * sz].copy_from_slice(&elt);
        } else {
            return Err(format!(
                "A64Vm: unimplemented AArch64 insn {insn:#010x} at pc={:#x}",
                self.pc
            ));
        }
        Ok(())
    }
}
