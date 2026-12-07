use crate::aarch64::A64CompiledImage;

#[path = "emulator_neon.rs"]
mod neon;

// ============================================================================
// Pure-Rust `#![forbid(unsafe_code)]` AArch64 User-Mode Functional Emulator
// ============================================================================

pub(super) struct A64Vm {
    /// X0..X30; X31 is SP (`sp`).
    pub(super) x: [u64; 31],
    sp: u64,
    /// V0..V31 (128-bit little-endian bytes).
    pub(super) v: [[u8; 16]; 32],
    pub(super) pc: u64,
    /// NZCV flags.
    n: bool,
    z: bool,
    c: bool,
    v_flag: bool,
    /// Virtual address space segments `(base, reserve_len, backing_bytes)`.
    /// Any address in `[base + backing_bytes.len(), base + reserve_len)` is `PROT_NONE` (guard fault).
    pub(super) segs: Vec<(u64, u64, Vec<u8>)>,
    /// Next anonymous `mmap` address.
    next_mmap: u64,
    /// Emulated exit status from `SYS_EXIT_GROUP`.
    pub(super) exited: Option<i32>,
    /// Captured stdout bytes from `SYS_WRITE(fd=1)`.
    pub(super) stdout: Vec<u8>,
    /// Captured stderr bytes from `SYS_WRITE(fd=2)`.
    pub(super) stderr: Vec<u8>,
    /// Emulated stdin bytes for `SYS_READ(fd=0)`.
    pub(super) stdin: Vec<u8>,
    stdin_pos: usize,
    /// Installed Linux arm64 `SIGSEGV` (`SA_SIGINFO`) handler address.
    pub(super) sigsegv_handler: Option<u64>,
    /// Full 32-byte `struct kernel_sigaction` currently installed for `SIGSEGV` (returned via `oldact`).
    pub(super) sigsegv_action: [u8; 32],
    /// Active `ucontext_t*` when executing inside a `SIGSEGV` handler (`rt_sigreturn` restores from it).
    sig_ucontext_ptr: Option<u64>,
    /// Pending guard-page fault address to dispatch to `sigsegv_handler`.
    pending_fault_addr: Option<u64>,
    /// Recorded `(base, len)` of every `SYS_MMAP` call (for leak-free cleanup assertions).
    pub(super) mmap_log: Vec<(u64, u64)>,
    /// Recorded `(base, len)` of every `SYS_MUNMAP` call.
    pub(super) munmap_log: Vec<(u64, u64)>,
    /// Optional 1-based `SYS_MPROTECT` call index on which to inject `-ENOMEM`.
    pub(super) fail_mprotect_at: Option<usize>,
    /// Total `SYS_MPROTECT` calls observed so far.
    mprotect_calls: usize,
}

pub(super) const RET_SENTINEL: u64 = 0xdead_beef_0000_0000;
const SIGRET_SENTINEL: u64 = 0xdead_beef_1111_0000;

impl A64Vm {
    pub(super) fn new(img: &A64CompiledImage) -> Self {
        let mut vm = Self {
            x: [0; 31],
            sp: 0,
            v: [[0; 16]; 32],
            pc: 0,
            n: false,
            z: false,
            c: false,
            v_flag: false,
            segs: Vec::new(),
            next_mmap: 0x1000_0000,
            exited: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdin: Vec::new(),
            stdin_pos: 0,
            sigsegv_handler: None,
            sigsegv_action: [0u8; 32],
            sig_ucontext_ptr: None,
            pending_fault_addr: None,
            mmap_log: Vec::new(),
            munmap_log: Vec::new(),
            fail_mprotect_at: None,
            mprotect_calls: 0,
        };
        vm.segs.push((
            img.rodata_vaddr,
            img.rodata.len() as u64,
            img.rodata.clone(),
        ));
        vm.segs
            .push((img.text_vaddr, img.text.len() as u64, img.text.clone()));
        // Also map any RW `PT_LOAD` segment (`.dynamic` + `GuardState` tail in `ET_DYN`).
        if img.elf.len() >= 64 {
            let e_phoff = u64::from_le_bytes(img.elf[32..40].try_into().unwrap()) as usize;
            let e_phentsize = u16::from_le_bytes(img.elf[54..56].try_into().unwrap()) as usize;
            let e_phnum = u16::from_le_bytes(img.elf[56..58].try_into().unwrap()) as usize;
            for i in 0..e_phnum {
                let off = e_phoff + i * e_phentsize;
                if off + 56 > img.elf.len() {
                    break;
                }
                let p_type = u32::from_le_bytes(img.elf[off..off + 4].try_into().unwrap());
                let p_flags = u32::from_le_bytes(img.elf[off + 4..off + 8].try_into().unwrap());
                if p_type == 1 && (p_flags & 2) != 0 {
                    let p_offset =
                        u64::from_le_bytes(img.elf[off + 8..off + 16].try_into().unwrap()) as usize;
                    let p_vaddr =
                        u64::from_le_bytes(img.elf[off + 16..off + 24].try_into().unwrap());
                    let p_filesz =
                        u64::from_le_bytes(img.elf[off + 32..off + 40].try_into().unwrap())
                            as usize;
                    let p_memsz =
                        u64::from_le_bytes(img.elf[off + 40..off + 48].try_into().unwrap())
                            as usize;
                    if p_memsz > 0 && p_offset + p_filesz <= img.elf.len() {
                        let mut data = vec![0u8; p_memsz.max(p_filesz)];
                        data[..p_filesz].copy_from_slice(&img.elf[p_offset..p_offset + p_filesz]);
                        vm.segs.push((p_vaddr, data.len() as u64, data));
                    }
                }
            }
        }
        // Host stack for calling exports (and `_start` argc/argv = 0).
        let host_stack_base = vm.alloc_seg(256 * 1024);
        vm.sp = host_stack_base + 256 * 1024 - 64;
        vm
    }

    pub(super) fn align_next_mmap(&mut self, addr: u64) {
        self.next_mmap = self.next_mmap.max(addr);
    }

    pub(super) fn alloc_seg(&mut self, len: usize) -> u64 {
        let al = (len as u64 + 0xffff) & !0xffff;
        let base = self.next_mmap;
        self.next_mmap += al.max(0x10000);
        let actual = len.max(1);
        self.segs.push((base, actual as u64, vec![0u8; actual]));
        base
    }

    fn alloc_guard_seg(&mut self, reserve_len: u64) -> u64 {
        let al = (reserve_len + 0xffff) & !0xffff;
        let base = self.next_mmap;
        self.next_mmap += al.max(0x10000);
        self.segs.push((base, reserve_len, Vec::new()));
        base
    }

    fn mprotect_rw(&mut self, addr: u64, len: u64) {
        if len == 0 {
            return;
        }
        for (base, reserve_len, data) in &mut self.segs {
            if addr >= *base && addr.saturating_add(len) <= base.saturating_add(*reserve_len) {
                let need = (addr - *base + len) as usize;
                if data.len() < need {
                    data.resize(need, 0);
                }
                return;
            }
        }
    }

    fn is_guard_fault(&self, addr: u64, len: usize) -> bool {
        let end = addr.saturating_add(len as u64);
        self.segs.iter().any(|(base, reserve_len, data)| {
            addr >= *base
                && end <= base.saturating_add(*reserve_len)
                && end > base.saturating_add(data.len() as u64)
        })
    }

    pub(super) fn read_bytes(&self, addr: u64, len: usize) -> Result<&[u8], String> {
        for (base, _, data) in &self.segs {
            if addr >= *base
                && let Some(off) = (addr - *base).try_into().ok()
                && let Some(end) = usize::checked_add(off, len)
                && end <= data.len()
            {
                return Ok(&data[off..end]);
            }
        }
        Err(format!(
            "A64Vm: unmapped read at {addr:#x} len={len} pc={:#x}",
            self.pc
        ))
    }

    pub(super) fn write_bytes(&mut self, addr: u64, bytes: &[u8]) -> Result<(), String> {
        for (base, _, data) in &mut self.segs {
            if addr >= *base
                && let Some(off) = (addr - *base).try_into().ok()
                && let Some(end) = usize::checked_add(off, bytes.len())
                && end <= data.len()
            {
                data[off..end].copy_from_slice(bytes);
                return Ok(());
            }
        }
        Err(format!(
            "A64Vm: unmapped write at {addr:#x} len={} pc={:#x}",
            bytes.len(),
            self.pc
        ))
    }

    fn read_bytes_checked(&mut self, addr: u64, len: usize) -> Result<Option<Vec<u8>>, String> {
        if let Ok(slice) = self.read_bytes(addr, len) {
            return Ok(Some(slice.to_vec()));
        }
        if self.sigsegv_handler.is_some() && self.is_guard_fault(addr, len) {
            self.pending_fault_addr = Some(addr);
            return Ok(None);
        }
        Err(format!(
            "A64Vm: unmapped read at {addr:#x} len={len} pc={:#x}",
            self.pc
        ))
    }

    fn write_bytes_checked(&mut self, addr: u64, bytes: &[u8]) -> Result<bool, String> {
        if self.write_bytes(addr, bytes).is_ok() {
            return Ok(true);
        }
        if self.sigsegv_handler.is_some() && self.is_guard_fault(addr, bytes.len()) {
            self.pending_fault_addr = Some(addr);
            return Ok(false);
        }
        Err(format!(
            "A64Vm: unmapped write at {addr:#x} len={} pc={:#x}",
            bytes.len(),
            self.pc
        ))
    }

    fn dispatch_sigsegv(&mut self, fault_addr: u64) -> Result<(), String> {
        let handler = self
            .sigsegv_handler
            .ok_or_else(|| format!("A64Vm: unhandled SIGSEGV at {fault_addr:#x}"))?;
        let frame = self.alloc_seg(1024);
        let siginfo_ptr = frame;
        let ucontext_ptr = frame + 128;
        // siginfo_t.si_addr at +16
        self.write_bytes(siginfo_ptr + 16, &fault_addr.to_le_bytes())?;
        // ucontext_t.uc_mcontext.fault_address at +176, regs[0..31] at +184..+432, sp at +432, pc at +440
        self.write_bytes(ucontext_ptr + 176, &fault_addr.to_le_bytes())?;
        let regs_snap = self.x;
        for (i, &rv) in regs_snap.iter().enumerate() {
            self.write_bytes(ucontext_ptr + 184 + (i as u64) * 8, &rv.to_le_bytes())?;
        }
        let sp_snap = self.sp;
        let pc_snap = self.pc;
        self.write_bytes(ucontext_ptr + 432, &sp_snap.to_le_bytes())?;
        self.write_bytes(ucontext_ptr + 440, &pc_snap.to_le_bytes())?;
        self.x[0] = 11; // SIGSEGV
        self.x[1] = siginfo_ptr;
        self.x[2] = ucontext_ptr;
        self.x[30] = SIGRET_SENTINEL;
        self.sig_ucontext_ptr = Some(ucontext_ptr);
        self.pc = handler;
        Ok(())
    }

    pub(super) fn read_u32(&self, addr: u64) -> Result<u32, String> {
        Ok(u32::from_le_bytes(
            self.read_bytes(addr, 4)?.try_into().unwrap(),
        ))
    }
    pub(super) fn read_u64(&self, addr: u64) -> Result<u64, String> {
        Ok(u64::from_le_bytes(
            self.read_bytes(addr, 8)?.try_into().unwrap(),
        ))
    }

    #[inline]
    fn get_x(&self, r: u8, sp_mode: bool) -> u64 {
        if r == 31 {
            if sp_mode { self.sp } else { 0 }
        } else {
            self.x[r as usize]
        }
    }
    #[inline]
    fn set_x(&mut self, r: u8, val: u64, sp_mode: bool) {
        if r == 31 {
            if sp_mode {
                self.sp = val;
            }
        } else {
            self.x[r as usize] = val;
        }
    }
    #[inline]
    fn set_w(&mut self, r: u8, val: u32, sp_mode: bool) {
        self.set_x(r, u64::from(val), sp_mode);
    }

    fn cond_holds(&self, cond: u8) -> bool {
        let base = match cond & 0xe {
            0x0 => self.z,
            0x2 => self.c,
            0x4 => self.n,
            0x6 => self.v_flag,
            0x8 => self.c && !self.z,
            0xa => self.n == self.v_flag,
            0xc => !self.z && (self.n == self.v_flag),
            0xe => true,
            _ => unreachable!(),
        };
        if (cond & 1) != 0 && (cond & 0xe) != 0xe {
            !base
        } else {
            base
        }
    }

    fn add_with_carry(
        &mut self,
        is64: bool,
        a: u64,
        b: u64,
        carry_in: bool,
        set_flags: bool,
    ) -> u64 {
        if is64 {
            let sum128 = u128::from(a) + u128::from(b) + u128::from(carry_in);
            let res = sum128 as u64;
            if set_flags {
                self.n = (res as i64) < 0;
                self.z = res == 0;
                self.c = (sum128 >> 64) != 0;
                let s = (a as i64 as i128) + (b as i64 as i128) + i128::from(carry_in);
                self.v_flag = s != i128::from(res as i64);
            }
            res
        } else {
            let a32 = a as u32;
            let b32 = b as u32;
            let sum64 = u64::from(a32) + u64::from(b32) + u64::from(carry_in);
            let res = sum64 as u32;
            if set_flags {
                self.n = (res as i32) < 0;
                self.z = res == 0;
                self.c = (sum64 >> 32) != 0;
                let s = i64::from(a32 as i32) + i64::from(b32 as i32) + i64::from(carry_in);
                self.v_flag = s != i64::from(res as i32);
            }
            u64::from(res)
        }
    }

    pub(super) fn run_until_ret(&mut self, entry: u64, max_steps: usize) -> Result<usize, String> {
        self.pc = entry;
        self.x[30] = RET_SENTINEL;
        for step in 0..max_steps {
            if self.pc == SIGRET_SENTINEL {
                let uctx = self
                    .sig_ucontext_ptr
                    .take()
                    .ok_or_else(|| "A64Vm: rt_sigreturn without active ucontext".to_string())?;
                for i in 0..31 {
                    self.x[i] = self.read_u64(uctx + 184 + (i as u64) * 8)?;
                }
                self.sp = self.read_u64(uctx + 432)?;
                self.pc = self.read_u64(uctx + 440)?;
                continue;
            }
            if self.pc == RET_SENTINEL || self.exited.is_some() {
                return Ok(step);
            }
            self.step()?;
        }
        Err(format!(
            "A64Vm: step limit ({max_steps}) exceeded at pc={:#x}",
            self.pc
        ))
    }

    pub(super) fn step(&mut self) -> Result<(), String> {
        let pc = self.pc;
        let insn = self.read_u32(pc)?;
        let mut next_pc = pc + 4;

        let rd = (insn & 31) as u8;
        let rn = ((insn >> 5) & 31) as u8;
        let rm = ((insn >> 16) & 31) as u8;
        let sf = (insn >> 31) != 0;

        if matches!(
            insn,
            0xd503_201f | 0xd503_203f | 0xd503_229f | 0xd503_379f | 0xd503_3f5f | 0xd503_3fdf
        ) {
            // NOP, YIELD, CLREX, and speculation barriers have no functional effect in the VM.
        } else if (insn & 0xffff_fc00) == 0xc8df_fc00 || (insn & 0xffff_fc00) == 0xc85f_fc00 {
            // LDAR / LDAXR Xt, [Xn]
            let addr = self.get_x(rn, true);
            let q = self.read_u64(addr)?;
            self.set_x(rd, q, false);
        } else if (insn & 0xffff_fc00) == 0xc89f_fc00 {
            // STLR Xt, [Xn]
            let addr = self.get_x(rn, true);
            let q = self.get_x(rd, false);
            self.write_bytes(addr, &q.to_le_bytes())?;
        } else if (insn & 0xffe0_fc00) == 0xc800_fc00 {
            // STLXR Ws, Xt, [Xn]
            let addr = self.get_x(rn, true);
            let q = self.get_x(rd, false);
            self.write_bytes(addr, &q.to_le_bytes())?;
            self.set_w(rm, 0, false); // single-threaded exclusive store always succeeds
        } else if (insn & 0xffe0_001f) == 0xd400_0001 {
            // SVC #imm16 (Linux AArch64 syscall)
            let nr = self.x[8];
            match nr {
                222 => {
                    // mmap(addr, len, prot, flags, fd, off)
                    let len = self.x[1];
                    let prot = self.x[2];
                    let ptr = if prot == 0 && len >= 0x1000_0000 {
                        self.alloc_guard_seg(len)
                    } else {
                        self.alloc_seg(len as usize)
                    };
                    self.mmap_log.push((ptr, len));
                    self.x[0] = ptr;
                }
                226 => {
                    // mprotect(addr, len, prot)
                    self.mprotect_calls += 1;
                    if self.fail_mprotect_at == Some(self.mprotect_calls) {
                        self.x[0] = (-12i64) as u64; // -ENOMEM
                    } else {
                        let addr = self.x[0];
                        let len = self.x[1];
                        let prot = self.x[2];
                        if prot != 0 {
                            self.mprotect_rw(addr, len);
                        }
                        self.x[0] = 0;
                    }
                }
                215 => {
                    // munmap(addr, len) -> ok (0)
                    self.munmap_log.push((self.x[0], self.x[1]));
                    self.x[0] = 0;
                }
                233 => {
                    // madvise(addr, len, advice) -> ok (0)
                    self.x[0] = 0;
                }
                63 => {
                    // read(fd, buf, len)
                    let fd = self.x[0];
                    let buf = self.x[1];
                    let len = self.x[2] as usize;
                    if fd == 0 {
                        let avail = self.stdin.len().saturating_sub(self.stdin_pos);
                        let take = avail.min(len);
                        if take > 0 {
                            let bytes = self.stdin[self.stdin_pos..self.stdin_pos + take].to_vec();
                            self.write_bytes(buf, &bytes)?;
                            self.stdin_pos += take;
                        }
                        self.x[0] = take as u64;
                    } else {
                        self.x[0] = (-9i64) as u64; // -EBADF
                    }
                }
                64 => {
                    // write(fd, buf, len)
                    let fd = self.x[0];
                    let buf = self.x[1];
                    let len = self.x[2] as usize;
                    let data = self.read_bytes(buf, len)?.to_vec();
                    if fd == 1 {
                        self.stdout.extend_from_slice(&data);
                    } else {
                        self.stderr.extend_from_slice(&data);
                    }
                    self.x[0] = len as u64;
                }
                113 => {
                    // clock_gettime(clk_id, ts_ptr)
                    let ts_ptr = self.x[1];
                    self.write_bytes(ts_ptr, &1000u64.to_le_bytes())?;
                    self.write_bytes(ts_ptr + 8, &123_456_789u64.to_le_bytes())?;
                    self.x[0] = 0;
                }
                134 => {
                    // rt_sigaction(sig, act, oldact, sigsetsize)
                    let sig = self.x[0];
                    let act = self.x[1];
                    let oldact = self.x[2];
                    if sig == 11 {
                        if oldact != 0 {
                            let prev = self.sigsegv_action;
                            self.write_bytes(oldact, &prev)?;
                        }
                        if act != 0 {
                            let new_sa: [u8; 32] = self.read_bytes(act, 32)?.try_into().unwrap();
                            self.sigsegv_action = new_sa;
                            let h = u64::from_le_bytes(new_sa[0..8].try_into().unwrap());
                            self.sigsegv_handler = (h != 0).then_some(h);
                        }
                    }
                    self.x[0] = 0;
                }
                94 => {
                    // exit_group(code)
                    self.exited = Some(self.x[0] as i32);
                }
                _ => return Err(format!("A64Vm: unsupported syscall {nr}")),
            }
        } else if (insn & 0x7c00_0000) == 0x1400_0000 {
            // B / BL imm26
            let is_bl = (insn >> 31) != 0;
            let imm26 = (((insn & 0x03ff_ffff) as i32) << 6) >> 6;
            if is_bl {
                self.x[30] = next_pc;
            }
            next_pc = pc.wrapping_add((i64::from(imm26) << 2) as u64);
        } else if (insn & 0xff00_0010) == 0x5400_0000 {
            // B.cond imm19
            let cond = (insn & 15) as u8;
            let imm19 = ((((insn >> 5) & 0x7_ffff) as i32) << 13) >> 13;
            if self.cond_holds(cond) {
                next_pc = pc.wrapping_add((i64::from(imm19) << 2) as u64);
            }
        } else if (insn & 0x7e00_0000) == 0x3400_0000 {
            // CBZ / CBNZ
            let is_nz = ((insn >> 24) & 1) != 0;
            let imm19 = ((((insn >> 5) & 0x7_ffff) as i32) << 13) >> 13;
            let v = self.get_x(rd, false);
            let val = if sf { v } else { u64::from(v as u32) };
            if (val != 0) == is_nz {
                next_pc = pc.wrapping_add((i64::from(imm19) << 2) as u64);
            }
        } else if (insn & 0xff9f_fc1f) == 0xd61f_0000 {
            // BR / BLR / RET
            let op = (insn >> 21) & 3;
            let target = self.get_x(rn, false);
            if op == 1 {
                self.x[30] = next_pc;
            }
            next_pc = target;
        } else if (insn & 0x1f00_0000) == 0x1000_0000 {
            // ADR / ADRP
            let is_adrp = (insn >> 31) != 0;
            let immlo = (insn >> 29) & 3;
            let immhi = (insn >> 5) & 0x7_ffff;
            let imm21 = ((((immhi << 2) | immlo) as i32) << 11) >> 11;
            let res = if is_adrp {
                (pc & !0xfff).wrapping_add((i64::from(imm21) << 12) as u64)
            } else {
                pc.wrapping_add(i64::from(imm21) as u64)
            };
            self.set_x(rd, res, false);
        } else if (insn & 0x1f80_0000) == 0x1200_0000 {
            // Logical (immediate): AND / ORR / EOR / ANDS (TST)
            let opc = (insn >> 29) & 3;
            let n_bit = (insn >> 22) & 1;
            let immr = (insn >> 16) & 63;
            let imms = (insn >> 10) & 63;
            let combined = (n_bit << 6) | ((!imms) & 63);
            if combined == 0 || (!sf && n_bit != 0) {
                return Err(format!("A64Vm: invalid logical imm {insn:#010x}"));
            }
            let len = 31 - combined.leading_zeros();
            let esize = 1u32 << len;
            let levels = esize - 1;
            let s = imms & levels;
            let r = immr & levels;
            let emask = if esize == 64 {
                u64::MAX
            } else {
                (1u64 << esize) - 1
            };
            let welem = if s + 1 == 64 {
                u64::MAX
            } else {
                (1u64 << (s + 1)) - 1
            };
            let elem = if r == 0 {
                welem
            } else {
                ((welem >> r) | (welem << (esize - r))) & emask
            };
            let mut imm = 0u64;
            let mut shift = 0u32;
            while shift < 64 {
                imm |= elem << shift;
                shift += esize;
            }
            let mask = if sf { u64::MAX } else { u64::from(u32::MAX) };
            let a = self.get_x(rn, false) & mask;
            let b = imm & mask;
            let res = match opc {
                0 | 3 => (a & b) & mask,
                1 => (a | b) & mask,
                2 => (a ^ b) & mask,
                _ => unreachable!(),
            };
            if opc == 3 {
                self.n = if sf {
                    (res as i64) < 0
                } else {
                    (res as i32) < 0
                };
                self.z = res == 0;
                self.c = false;
                self.v_flag = false;
                self.set_x(rd, res, false);
            } else {
                self.set_x(rd, res, true);
            }
        } else if (insn & 0x1f80_0000) == 0x1280_0000 {
            // MOVN / MOVZ / MOVK
            let opc = (insn >> 29) & 3;
            let hw = ((insn >> 21) & 3) * 16;
            let imm16 = u64::from((insn >> 5) & 0xffff);
            let mask = if sf { u64::MAX } else { u64::from(u32::MAX) };
            let res = match opc {
                0 => (!(imm16 << hw)) & mask,
                2 => (imm16 << hw) & mask,
                3 => {
                    let old = self.get_x(rd, false);
                    ((old & !(0xffffu64 << hw)) | (imm16 << hw)) & mask
                }
                _ => return Err(format!("A64Vm: bad mov wide {insn:#010x}")),
            };
            self.set_x(rd, res, false);
        } else if (insn & 0x1f00_0000) == 0x1100_0000 {
            // ADD / ADDS / SUB / SUBS (immediate)
            let is_sub = ((insn >> 30) & 1) != 0;
            let s_flag = ((insn >> 29) & 1) != 0;
            let sh = ((insn >> 22) & 1) * 12;
            let imm = u64::from((insn >> 10) & 0xfff) << sh;
            let a = self.get_x(rn, true);
            let b = if is_sub { !imm } else { imm };
            let res = self.add_with_carry(sf, a, b, is_sub, s_flag);
            self.set_x(rd, res, !s_flag);
        } else if (insn & 0x1f20_0000) == 0x0b00_0000 {
            // ADD / ADDS / SUB / SUBS (shifted register: LSL/LSR/ASR)
            let is_sub = ((insn >> 30) & 1) != 0;
            let s_flag = ((insn >> 29) & 1) != 0;
            let shift_ty = (insn >> 22) & 3;
            let imm6 = (insn >> 10) & 0x3f;
            let a = self.get_x(rn, false);
            let raw_b = self.get_x(rm, false);
            let shifted_b = if sf {
                match shift_ty {
                    0 => raw_b.wrapping_shl(imm6),
                    1 => raw_b.wrapping_shr(imm6),
                    2 => ((raw_b as i64).wrapping_shr(imm6)) as u64,
                    _ => return Err(format!("A64Vm: invalid add/sub shift type {shift_ty}")),
                }
            } else {
                let w = raw_b as u32;
                u64::from(match shift_ty {
                    0 => w.wrapping_shl(imm6),
                    1 => w.wrapping_shr(imm6),
                    2 => ((w as i32).wrapping_shr(imm6)) as u32,
                    _ => return Err(format!("A64Vm: invalid add/sub shift type {shift_ty}")),
                })
            };
            let b = if is_sub { !shifted_b } else { shifted_b };
            let res = self.add_with_carry(sf, a, b, is_sub, s_flag);
            self.set_x(rd, res, false);
        } else if (insn & 0x1fe0_0000) == 0x0b20_0000 {
            // ADD / SUB extended register (`SP` delta add and `ADD Xd, Xn, Wm, UXTW`)
            let is_sub = ((insn >> 30) & 1) != 0;
            let s_flag = ((insn >> 29) & 1) != 0;
            let opt = (insn >> 13) & 7;
            let shift = (insn >> 10) & 7;
            let a = self.get_x(rn, true);
            let raw_b = self.get_x(rm, false);
            let ext_b = match opt {
                0b010 => u64::from(raw_b as u32), // UXTW
                0b011 => raw_b,                   // UXTX
                0b110 => (raw_b as i32) as i64 as u64,
                0b111 => raw_b,
                _ => return Err(format!("A64Vm: unsupported ext add opt {opt}")),
            } << shift;
            let b = if is_sub { !ext_b } else { ext_b };
            let res = self.add_with_carry(sf, a, b, is_sub, s_flag);
            self.set_x(rd, res, !s_flag);
        } else if (insn & 0x1f00_0000) == 0x0a00_0000 {
            // Logical shifted reg (AND, BIC, ORR, ORN, EOR, EON, ANDS)
            let opc = (insn >> 29) & 3;
            let inv = ((insn >> 21) & 1) != 0;
            let a = self.get_x(rn, false);
            let mut b = self.get_x(rm, false);
            if inv {
                b = !b;
            }
            let mask = if sf { u64::MAX } else { u64::from(u32::MAX) };
            let res = match opc {
                0 | 3 => (a & b) & mask,
                1 => (a | b) & mask,
                2 => (a ^ b) & mask,
                _ => unreachable!(),
            };
            if opc == 3 {
                self.n = if sf {
                    (res as i64) < 0
                } else {
                    (res as i32) < 0
                };
                self.z = res == 0;
                self.c = false;
                self.v_flag = false;
            }
            self.set_x(rd, res, false);
        } else if (insn & 0xffe0_fc00) == 0x9bc0_7c00 {
            // UMULH Xd, Xn, Xm
            let a = u128::from(self.get_x(rn, false));
            let b = u128::from(self.get_x(rm, false));
            let res = ((a * b) >> 64) as u64;
            self.set_x(rd, res, false);
        } else if (insn & 0xffe0_fc00) == 0x9b40_7c00 {
            // SMULH Xd, Xn, Xm
            let a = i128::from(self.get_x(rn, false) as i64);
            let b = i128::from(self.get_x(rm, false) as i64);
            let res = ((a * b) >> 64) as u64;
            self.set_x(rd, res, false);
        } else if (insn & 0x7fe0_fc00) == 0x1a00_0000 {
            // ADC Rd, Rn, Rm
            let a = self.get_x(rn, false);
            let b = self.get_x(rm, false);
            let res = self.add_with_carry(sf, a, b, self.c, false);
            self.set_x(rd, res, false);
        } else if (insn & 0x7fe0_0000) == 0x1b00_0000 {
            // MADD / MSUB
            let o0 = ((insn >> 15) & 1) != 0;
            let ra = ((insn >> 10) & 31) as u8;
            let a = self.get_x(rn, false);
            let b = self.get_x(rm, false);
            let c = self.get_x(ra, false);
            let res = if sf {
                let p = a.wrapping_mul(b);
                if o0 {
                    c.wrapping_sub(p)
                } else {
                    c.wrapping_add(p)
                }
            } else {
                let p = (a as u32).wrapping_mul(b as u32);
                let r32 = if o0 {
                    (c as u32).wrapping_sub(p)
                } else {
                    (c as u32).wrapping_add(p)
                };
                u64::from(r32)
            };
            self.set_x(rd, res, false);
        } else if (insn & 0x7fe0_0c00) == 0x1ac0_0800 || (insn & 0x7fe0_0000) == 0x1ac0_0000 {
            // Data-processing 2-source: UDIV, SDIV, LSLV, LSRV, ASRV, RORV
            let op = (insn >> 10) & 63;
            let a = self.get_x(rn, false);
            let b = self.get_x(rm, false);
            let res = if sf {
                match op {
                    2 => a.checked_div(b).unwrap_or(0),
                    3 => {
                        let (sa, sb) = (a as i64, b as i64);
                        if sb == 0 {
                            0
                        } else if sa == i64::MIN && sb == -1 {
                            i64::MIN as u64
                        } else {
                            (sa / sb) as u64
                        }
                    }
                    8 => a.wrapping_shl(b as u32),
                    9 => a.wrapping_shr(b as u32),
                    10 => ((a as i64).wrapping_shr(b as u32)) as u64,
                    11 => a.rotate_right(b as u32),
                    _ => return Err(format!("A64Vm: unsupported dp2 op {op} insn={insn:#010x}")),
                }
            } else {
                let (a32, b32) = (a as u32, b as u32);
                let r32 = match op {
                    2 => a32.checked_div(b32).unwrap_or(0),
                    3 => {
                        let (sa, sb) = (a32 as i32, b32 as i32);
                        if sb == 0 {
                            0
                        } else if sa == i32::MIN && sb == -1 {
                            i32::MIN as u32
                        } else {
                            (sa / sb) as u32
                        }
                    }
                    8 => a32.wrapping_shl(b32),
                    9 => a32.wrapping_shr(b32),
                    10 => ((a32 as i32).wrapping_shr(b32)) as u32,
                    11 => a32.rotate_right(b32),
                    _ => return Err(format!("A64Vm: unsupported dp2 op {op}")),
                };
                u64::from(r32)
            };
            self.set_x(rd, res, false);
        } else if (insn & 0x7fff_0000) == 0x5ac0_0000 {
            // Data-processing 1-source: RBIT, CLZ
            let op = (insn >> 10) & 63;
            let a = self.get_x(rn, false);
            let res = if sf {
                match op {
                    0 => a.reverse_bits(),
                    4 => u64::from(a.leading_zeros()),
                    _ => return Err(format!("A64Vm: unsupported dp1 op {op}")),
                }
            } else {
                let a32 = a as u32;
                let r32 = match op {
                    0 => a32.reverse_bits(),
                    4 => a32.leading_zeros(),
                    _ => return Err(format!("A64Vm: unsupported dp1 op {op}")),
                };
                u64::from(r32)
            };
            self.set_x(rd, res, false);
        } else if (insn & 0x1f80_0000) == 0x1300_0000 {
            // SBFM / UBFM
            let opc = (insn >> 29) & 3;
            let immr = (insn >> 16) & 63;
            let imms = (insn >> 10) & 63;
            let w: u32 = if sf { 64 } else { 32 };
            let src = if sf {
                self.get_x(rn, false)
            } else {
                u64::from(self.get_x(rn, false) as u32)
            };
            let res = if imms >= immr {
                let width = imms - immr + 1;
                let shifted = src >> immr;
                let mask = if width == 64 {
                    u64::MAX
                } else {
                    (1u64 << width) - 1
                };
                let bits = shifted & mask;
                if opc == 0 {
                    // SBFM sign-extend bit `width - 1`
                    let sign = (bits >> (width - 1)) & 1;
                    let ext = if sign != 0 && width < 64 {
                        bits | !mask
                    } else {
                        bits
                    };
                    if sf { ext } else { u64::from(ext as u32) }
                } else {
                    if sf { bits } else { u64::from(bits as u32) }
                }
            } else {
                // LSL-style UBFM/SBFM (`imms < immr`)
                let lsh = w - immr;
                let width = imms + 1;
                let mask = if width == 64 {
                    u64::MAX
                } else {
                    (1u64 << width) - 1
                };
                let bits = (src & mask) << lsh;
                if sf { bits } else { u64::from(bits as u32) }
            };
            self.set_x(rd, res, false);
        } else if (insn & 0x7fa0_0000) == 0x1380_0000 {
            // EXTR (ROR #imms)
            let imms = (insn >> 10) & 63;
            let a = self.get_x(rn, false);
            let res = if sf {
                a.rotate_right(imms)
            } else {
                u64::from((a as u32).rotate_right(imms))
            };
            self.set_x(rd, res, false);
        } else if (insn & 0x7fe0_0800) == 0x1a80_0000 {
            // CSEL / CSINC
            let o2 = ((insn >> 10) & 1) != 0;
            let cond = ((insn >> 12) & 15) as u8;
            let a = self.get_x(rn, false);
            let b = self.get_x(rm, false);
            let raw = if self.cond_holds(cond) {
                a
            } else if o2 {
                b.wrapping_add(1)
            } else {
                b
            };
            let res = if sf { raw } else { u64::from(raw as u32) };
            self.set_x(rd, res, false);
        } else if (insn & 0x3a00_0000) == 0x2800_0000 {
            // STP / LDP (GP 64-bit & SIMD 128-bit)
            let is_q = ((insn >> 26) & 1) != 0;
            let mode = (insn >> 23) & 7;
            let is_load = ((insn >> 22) & 1) != 0;
            let imm7 = ((((insn >> 15) & 0x7f) as i32) << 25) >> 25;
            let rt2 = ((insn >> 10) & 31) as u8;
            let scale = if is_q { 16i64 } else { 8i64 };
            let delta = i64::from(imm7) * scale;
            let base = self.get_x(rn, true);
            let addr = match mode {
                0b010 => base.wrapping_add(delta as u64),
                0b011 => {
                    let na = base.wrapping_add(delta as u64);
                    self.set_x(rn, na, true);
                    na
                }
                0b001 => {
                    let na = base.wrapping_add(delta as u64);
                    self.set_x(rn, na, true);
                    base
                }
                _ => return Err(format!("A64Vm: unsupported ldp/stp mode {mode}")),
            };
            if is_q {
                if is_load {
                    let b1: [u8; 16] = self.read_bytes(addr, 16)?.try_into().unwrap();
                    let b2: [u8; 16] = self.read_bytes(addr + 16, 16)?.try_into().unwrap();
                    self.v[rd as usize] = b1;
                    self.v[rt2 as usize] = b2;
                } else {
                    let b1 = self.v[rd as usize];
                    let b2 = self.v[rt2 as usize];
                    self.write_bytes(addr, &b1)?;
                    self.write_bytes(addr + 16, &b2)?;
                }
            } else if is_load {
                let v1 = self.read_u64(addr)?;
                let v2 = self.read_u64(addr + 8)?;
                self.set_x(rd, v1, false);
                self.set_x(rt2, v2, false);
            } else {
                let v1 = self.get_x(rd, false);
                let v2 = self.get_x(rt2, false);
                self.write_bytes(addr, &v1.to_le_bytes())?;
                self.write_bytes(addr + 8, &v2.to_le_bytes())?;
            }
        } else if (insn & 0x3b00_0000) == 0x3900_0000 || (insn & 0x3b20_0c00) == 0x3820_0800 {
            // Load/Store (unsigned immediate or register offset)
            let size = (insn >> 30) & 3;
            let is_fp = ((insn >> 26) & 1) != 0;
            let opc = (insn >> 22) & 3;
            let is_uimm = ((insn >> 24) & 1) != 0;
            let base = self.get_x(rn, true);
            let addr = if is_uimm {
                let shift = if is_fp && size == 0 && opc >= 2 {
                    4
                } else {
                    size
                };
                let imm12 = u64::from((insn >> 10) & 0xfff);
                base.wrapping_add(imm12 << shift)
            } else {
                let opt = (insn >> 13) & 7;
                let s_bit = ((insn >> 12) & 1) != 0;
                let idx = self.get_x(rm, false);
                let base_off = if opt == 0b010 {
                    u64::from(idx as u32)
                } else {
                    idx
                };
                let shift = if !s_bit {
                    0
                } else if is_fp && size == 0 && opc >= 2 {
                    4
                } else {
                    size
                };
                base.wrapping_add(base_off << shift)
            };
            if is_fp {
                match (size, opc) {
                    (2, 1) => {
                        if let Some(b) = self.read_bytes_checked(addr, 4)? {
                            self.v[rd as usize] = [0; 16];
                            self.v[rd as usize][0..4].copy_from_slice(&b);
                        }
                    }
                    (2, 0) => {
                        let b = self.v[rd as usize][0..4].to_vec();
                        self.write_bytes_checked(addr, &b)?;
                    }
                    (3, 1) => {
                        if let Some(b) = self.read_bytes_checked(addr, 8)? {
                            self.v[rd as usize] = [0; 16];
                            self.v[rd as usize][0..8].copy_from_slice(&b);
                        }
                    }
                    (3, 0) => {
                        let b = self.v[rd as usize][0..8].to_vec();
                        self.write_bytes_checked(addr, &b)?;
                    }
                    (0, 3) => {
                        if let Some(b) = self.read_bytes_checked(addr, 16)? {
                            self.v[rd as usize].copy_from_slice(&b);
                        }
                    }
                    (0, 2) => {
                        let b = self.v[rd as usize];
                        self.write_bytes_checked(addr, &b)?;
                    }
                    _ => return Err(format!("A64Vm: unsupported FP ldst {insn:#010x}")),
                }
            } else {
                match (size, opc) {
                    (0, 0) => {
                        let b = self.get_x(rd, false) as u8;
                        self.write_bytes_checked(addr, &[b])?;
                    }
                    (0, 1) => {
                        if let Some(b) = self.read_bytes_checked(addr, 1)? {
                            self.set_w(rd, u32::from(b[0]), false);
                        }
                    }
                    (0, 2) => {
                        if let Some(b) = self.read_bytes_checked(addr, 1)? {
                            self.set_x(rd, i64::from(b[0] as i8) as u64, false);
                        }
                    }
                    (0, 3) => {
                        if let Some(b) = self.read_bytes_checked(addr, 1)? {
                            self.set_w(rd, i32::from(b[0] as i8) as u32, false);
                        }
                    }
                    (1, 0) => {
                        let h = (self.get_x(rd, false) as u16).to_le_bytes();
                        self.write_bytes_checked(addr, &h)?;
                    }
                    (1, 1) => {
                        if let Some(b) = self.read_bytes_checked(addr, 2)? {
                            let h = u16::from_le_bytes(b.try_into().unwrap());
                            self.set_w(rd, u32::from(h), false);
                        }
                    }
                    (1, 2) => {
                        if let Some(b) = self.read_bytes_checked(addr, 2)? {
                            let h = i16::from_le_bytes(b.try_into().unwrap());
                            self.set_x(rd, i64::from(h) as u64, false);
                        }
                    }
                    (1, 3) => {
                        if let Some(b) = self.read_bytes_checked(addr, 2)? {
                            let h = i16::from_le_bytes(b.try_into().unwrap());
                            self.set_w(rd, i32::from(h) as u32, false);
                        }
                    }
                    (2, 0) => {
                        let w = (self.get_x(rd, false) as u32).to_le_bytes();
                        self.write_bytes_checked(addr, &w)?;
                    }
                    (2, 1) => {
                        if let Some(b) = self.read_bytes_checked(addr, 4)? {
                            let w = u32::from_le_bytes(b.try_into().unwrap());
                            self.set_w(rd, w, false);
                        }
                    }
                    (2, 2) => {
                        if let Some(b) = self.read_bytes_checked(addr, 4)? {
                            let w = u32::from_le_bytes(b.try_into().unwrap()) as i32;
                            self.set_x(rd, i64::from(w) as u64, false);
                        }
                    }
                    (3, 0) => {
                        let q = self.get_x(rd, false).to_le_bytes();
                        self.write_bytes_checked(addr, &q)?;
                    }
                    (3, 1) => {
                        if let Some(b) = self.read_bytes_checked(addr, 8)? {
                            let q = u64::from_le_bytes(b.try_into().unwrap());
                            self.set_x(rd, q, false);
                        }
                    }
                    _ => return Err(format!("A64Vm: unsupported GP ldst {insn:#010x}")),
                }
            }
            if let Some(fault_addr) = self.pending_fault_addr.take() {
                self.dispatch_sigsegv(fault_addr)?;
                return Ok(());
            }
        } else if (insn & 0x5f20_0000) == 0x1e20_0000 {
            // Scalar FP data processing, compare, select, int<->fp convert/move
            let ftype = (insn >> 22) & 3;
            let is64 = ftype == 1;
            let get_f32 = |v: &[[u8; 16]; 32], r: u8| {
                f32::from_le_bytes(v[r as usize][0..4].try_into().unwrap())
            };
            let get_f64 = |v: &[[u8; 16]; 32], r: u8| {
                f64::from_le_bytes(v[r as usize][0..8].try_into().unwrap())
            };
            let set_f32 = |v: &mut [[u8; 16]; 32], r: u8, val: f32| {
                v[r as usize] = [0; 16];
                v[r as usize][0..4].copy_from_slice(&val.to_le_bytes());
            };
            let set_f64 = |v: &mut [[u8; 16]; 32], r: u8, val: f64| {
                v[r as usize] = [0; 16];
                v[r as usize][0..8].copy_from_slice(&val.to_le_bytes());
            };

            if (insn & 0x7f20_0c00) == 0x1e20_0800 {
                // Binary FP: FMUL/FDIV/FADD/FSUB/FMAX/FMIN
                let op = (insn >> 12) & 15;
                if is64 {
                    let (a, b) = (get_f64(&self.v, rn), get_f64(&self.v, rm));
                    let r = match op {
                        0 => a * b,
                        1 => a / b,
                        2 => a + b,
                        3 => a - b,
                        4 => wasm_f64_max(a, b),
                        5 => wasm_f64_min(a, b),
                        _ => return Err(format!("A64Vm: bad fp bin {op}")),
                    };
                    set_f64(&mut self.v, rd, r);
                } else {
                    let (a, b) = (get_f32(&self.v, rn), get_f32(&self.v, rm));
                    let r = match op {
                        0 => a * b,
                        1 => a / b,
                        2 => a + b,
                        3 => a - b,
                        4 => wasm_f32_max(a, b),
                        5 => wasm_f32_min(a, b),
                        _ => return Err(format!("A64Vm: bad fp bin {op}")),
                    };
                    set_f32(&mut self.v, rd, r);
                }
            } else if (insn & 0x7f20_fc00) == 0x1e20_4000 {
                // Unary FP: FMOV, FABS, FNEG, FSQRT, FCVT, FRINT*
                let op = (insn >> 15) & 63;
                match (ftype, op) {
                    (0, 5) => {
                        let a = get_f32(&self.v, rn);
                        set_f64(&mut self.v, rd, f64::from(a));
                    }
                    (1, 4) => {
                        let a = get_f64(&self.v, rn);
                        set_f32(&mut self.v, rd, a as f32);
                    }
                    (0, _) => {
                        let a = get_f32(&self.v, rn);
                        let r = match op {
                            0 => a,
                            1 => a.abs(),
                            2 => -a,
                            3 => a.sqrt(),
                            8 => a.round_ties_even(),
                            9 => a.ceil(),
                            10 => a.floor(),
                            11 => a.trunc(),
                            _ => return Err(format!("A64Vm: bad fp un {op}")),
                        };
                        set_f32(&mut self.v, rd, r);
                    }
                    (1, _) => {
                        let a = get_f64(&self.v, rn);
                        let r = match op {
                            0 => a,
                            1 => a.abs(),
                            2 => -a,
                            3 => a.sqrt(),
                            8 => a.round_ties_even(),
                            9 => a.ceil(),
                            10 => a.floor(),
                            11 => a.trunc(),
                            _ => return Err(format!("A64Vm: bad fp un {op}")),
                        };
                        set_f64(&mut self.v, rd, r);
                    }
                    _ => return Err(format!("A64Vm: bad ftype {ftype}")),
                }
            } else if (insn & 0x7f20_fc1f) == 0x1e20_2000 {
                // FCMP
                let (ord, eq, lt) = if is64 {
                    let (a, b) = (get_f64(&self.v, rn), get_f64(&self.v, rm));
                    if a.is_nan() || b.is_nan() {
                        (false, false, false)
                    } else {
                        (true, a == b, a < b)
                    }
                } else {
                    let (a, b) = (get_f32(&self.v, rn), get_f32(&self.v, rm));
                    if a.is_nan() || b.is_nan() {
                        (false, false, false)
                    } else {
                        (true, a == b, a < b)
                    }
                };
                if !ord {
                    self.n = false;
                    self.z = false;
                    self.c = true;
                    self.v_flag = true;
                } else if eq {
                    self.n = false;
                    self.z = true;
                    self.c = true;
                    self.v_flag = false;
                } else if lt {
                    self.n = true;
                    self.z = false;
                    self.c = false;
                    self.v_flag = false;
                } else {
                    self.n = false;
                    self.z = false;
                    self.c = true;
                    self.v_flag = false;
                }
            } else if (insn & 0x7f20_0c00) == 0x1e20_0c00 {
                // FCSEL
                let cond = ((insn >> 12) & 15) as u8;
                let src = if self.cond_holds(cond) { rn } else { rm };
                if is64 {
                    let val = get_f64(&self.v, src);
                    set_f64(&mut self.v, rd, val);
                } else {
                    let val = get_f32(&self.v, src);
                    set_f32(&mut self.v, rd, val);
                }
            } else if (insn & 0x7f20_fc00) == 0x1e20_0000 {
                let rmode = (insn >> 19) & 3;
                let opcode = (insn >> 16) & 7;
                match (rmode, opcode) {
                    (0, 2) => {
                        // SCVTF
                        let v = self.get_x(rn, false);
                        if is64 {
                            let f = if sf {
                                (v as i64) as f64
                            } else {
                                f64::from(v as i32)
                            };
                            set_f64(&mut self.v, rd, f);
                        } else {
                            let f = if sf {
                                (v as i64) as f32
                            } else {
                                (v as i32) as f32
                            };
                            set_f32(&mut self.v, rd, f);
                        }
                    }
                    (0, 3) => {
                        // UCVTF
                        let v = self.get_x(rn, false);
                        if is64 {
                            let f = if sf { v as f64 } else { f64::from(v as u32) };
                            set_f64(&mut self.v, rd, f);
                        } else {
                            let f = if sf { v as f32 } else { (v as u32) as f32 };
                            set_f32(&mut self.v, rd, f);
                        }
                    }
                    (3, 0) => {
                        // FCVTZS (saturating!)
                        let res = match (sf, is64) {
                            (false, false) => u64::from((get_f32(&self.v, rn) as i32) as u32),
                            (false, true) => u64::from((get_f64(&self.v, rn) as i32) as u32),
                            (true, false) => (get_f32(&self.v, rn) as i64) as u64,
                            (true, true) => (get_f64(&self.v, rn) as i64) as u64,
                        };
                        self.set_x(rd, res, false);
                    }
                    (3, 1) => {
                        // FCVTZU (saturating!)
                        let res = match (sf, is64) {
                            (false, false) => u64::from(get_f32(&self.v, rn) as u32),
                            (false, true) => u64::from(get_f64(&self.v, rn) as u32),
                            (true, false) => get_f32(&self.v, rn) as u64,
                            (true, true) => get_f64(&self.v, rn) as u64,
                        };
                        self.set_x(rd, res, false);
                    }
                    (0, 6) => {
                        // FMOV GP <- FP
                        if is64 {
                            let b =
                                u64::from_le_bytes(self.v[rn as usize][0..8].try_into().unwrap());
                            self.set_x(rd, b, false);
                        } else {
                            let b =
                                u32::from_le_bytes(self.v[rn as usize][0..4].try_into().unwrap());
                            self.set_w(rd, b, false);
                        }
                    }
                    (0, 7) => {
                        // FMOV FP <- GP
                        let v = self.get_x(rn, false);
                        self.v[rd as usize] = [0; 16];
                        if is64 {
                            self.v[rd as usize][0..8].copy_from_slice(&v.to_le_bytes());
                        } else {
                            self.v[rd as usize][0..4].copy_from_slice(&(v as u32).to_le_bytes());
                        }
                    }
                    _ => return Err(format!("A64Vm: bad fp-int op {insn:#010x}")),
                }
            } else {
                return Err(format!("A64Vm: unsupported FP insn {insn:#010x}"));
            }
        } else {
            // AdvSIMD (NEON) instructions
            self.step_neon(insn)?;
        }

        self.pc = next_pc;
        Ok(())
    }
}

fn wasm_f32_min(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::NAN
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_negative() || b.is_sign_negative() {
            -0.0
        } else {
            0.0
        }
    } else if a < b {
        a
    } else {
        b
    }
}
fn wasm_f32_max(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::NAN
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_positive() || b.is_sign_positive() {
            0.0
        } else {
            -0.0
        }
    } else if a > b {
        a
    } else {
        b
    }
}
fn wasm_f64_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_negative() || b.is_sign_negative() {
            -0.0
        } else {
            0.0
        }
    } else if a < b {
        a
    } else {
        b
    }
}
fn wasm_f64_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_positive() || b.is_sign_positive() {
            0.0
        } else {
            -0.0
        }
    } else if a > b {
        a
    } else {
        b
    }
}
