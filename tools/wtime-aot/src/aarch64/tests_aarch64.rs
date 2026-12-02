//! Verification tests for `--backend aarch64`:
//! 1. Disassembles emitted AArch64 ELF64 `ET_DYN` (`.so`) and static `ET_EXEC` binaries with
//!    `llvm-objdump --triple=aarch64 -d` to assert 100% valid ARMv8-A encodings (zero `<unknown>`).
//! 2. Executes emitted AArch64 machine code directly inside a self-contained pure-Rust
//!    (`#![forbid(unsafe_code)]`) AArch64 user-mode functional emulator and differentially verifies
//!    exact return values, linear memory bytes, and traps against `wtime-runtime` across:
//!    - Integer arithmetic, shifts, rotates, clz/ctz/popcnt, div/rem + div0/overflow traps
//!    - Floating-point (`f32`/`f64`, NaN, -0.0, min/max, rounding, all 16 trunc ops)
//!    - Linear memory (Wasm32 & `memory64`, OOB traps, bulk `copy`/`fill`, `size`/`grow`)
//!    - `br_table`, recursion, multi-value calls, `call_indirect` + traps
//!    - Real auto-vectorized kernels (`graph_bfs.wasm`, `parser_hash.wasm`, `image_filter.wasm`,
//!      plus an `f64x2` SLP + `psadbw` kernel)!

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

use wtime_runtime::{Config, Engine, External, Linker, RunOutcome, Store, Value};

use super::{A64CompileOptions, A64CompiledImage, compile_wasm_to_aarch64_for_test};
use crate::x64::module::{X64Target, x64_validate_features, x64_validate_limits};
use crate::x64::{HELPER_INITIALIZE, OFF_MEM_BASE, OFF_MEM_MAX_PAGES, OFF_STACK_FLOOR};

// ============================================================================
// Pure-Rust `#![forbid(unsafe_code)]` AArch64 User-Mode Functional Emulator
// ============================================================================

struct A64Vm {
    /// X0..X30; X31 is SP (`sp`).
    x: [u64; 31],
    sp: u64,
    /// V0..V31 (128-bit little-endian bytes).
    v: [[u8; 16]; 32],
    pc: u64,
    /// NZCV flags.
    n: bool,
    z: bool,
    c: bool,
    v_flag: bool,
    /// Virtual address space segments `(base, reserve_len, backing_bytes)`.
    /// Any address in `[base + backing_bytes.len(), base + reserve_len)` is `PROT_NONE` (guard fault).
    segs: Vec<(u64, u64, Vec<u8>)>,
    /// Next anonymous `mmap` address.
    next_mmap: u64,
    /// Emulated exit status from `SYS_EXIT_GROUP`.
    exited: Option<i32>,
    /// Captured stdout bytes from `SYS_WRITE(fd=1)`.
    stdout: Vec<u8>,
    /// Captured stderr bytes from `SYS_WRITE(fd=2)`.
    stderr: Vec<u8>,
    /// Emulated stdin bytes for `SYS_READ(fd=0)`.
    stdin: Vec<u8>,
    stdin_pos: usize,
    /// Installed Linux arm64 `SIGSEGV` (`SA_SIGINFO`) handler address.
    sigsegv_handler: Option<u64>,
    /// Full 32-byte `struct kernel_sigaction` currently installed for `SIGSEGV` (returned via `oldact`).
    sigsegv_action: [u8; 32],
    /// Active `ucontext_t*` when executing inside a `SIGSEGV` handler (`rt_sigreturn` restores from it).
    sig_ucontext_ptr: Option<u64>,
    /// Pending guard-page fault address to dispatch to `sigsegv_handler`.
    pending_fault_addr: Option<u64>,
    /// Recorded `(base, len)` of every `SYS_MMAP` call (for leak-free cleanup assertions).
    mmap_log: Vec<(u64, u64)>,
    /// Recorded `(base, len)` of every `SYS_MUNMAP` call.
    munmap_log: Vec<(u64, u64)>,
    /// Optional 1-based `SYS_MPROTECT` call index on which to inject `-ENOMEM`.
    fail_mprotect_at: Option<usize>,
    /// Total `SYS_MPROTECT` calls observed so far.
    mprotect_calls: usize,
}

const RET_SENTINEL: u64 = 0xdead_beef_0000_0000;
const SIGRET_SENTINEL: u64 = 0xdead_beef_1111_0000;

impl A64Vm {
    fn new(img: &A64CompiledImage) -> Self {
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

    fn alloc_seg(&mut self, len: usize) -> u64 {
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

    fn read_bytes(&self, addr: u64, len: usize) -> Result<&[u8], String> {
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

    fn write_bytes(&mut self, addr: u64, bytes: &[u8]) -> Result<(), String> {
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

    fn read_u32(&self, addr: u64) -> Result<u32, String> {
        Ok(u32::from_le_bytes(
            self.read_bytes(addr, 4)?.try_into().unwrap(),
        ))
    }
    fn read_u64(&self, addr: u64) -> Result<u64, String> {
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

    fn run_until_ret(&mut self, entry: u64, max_steps: usize) -> Result<usize, String> {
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

    fn step(&mut self) -> Result<(), String> {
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

    fn step_neon(&mut self, insn: u32) -> Result<(), String> {
        let rd = (insn & 31) as usize;
        let rn = ((insn >> 5) & 31) as usize;
        let rm = ((insn >> 16) & 31) as usize;
        if (insn & 0xffff_ffe0) == 0x4f00_0400 {
            // MOVI Vd.16B, #0
            self.v[rd] = [0; 16];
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
        } else if (insn & 0xffe0_fc00) == 0x4e00_0000 {
            // TBL Vd.16B, {Vn.16B}, Vm.16B
            let tbl = self.v[rn];
            let idx = self.v[rm];
            let mut out = [0u8; 16];
            for i in 0..16 {
                out[i] = if idx[i] < 16 { tbl[idx[i] as usize] } else { 0 };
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
        } else if (insn & 0xff80_fc00) == 0x4f00_0400 && ((insn >> 19) & 15) != 0 {
            // SSHR Vd.<T>, Vn.<T>, #shift (Q=1)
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
                        out[i] = ((src[i] as i8) >> shift.min(7)) as u8;
                    }
                }
                1 => {
                    for i in 0..8 {
                        let x = i16::from_le_bytes(src[2 * i..2 * i + 2].try_into().unwrap());
                        out[2 * i..2 * i + 2].copy_from_slice(&(x >> shift.min(15)).to_le_bytes());
                    }
                }
                2 => {
                    for i in 0..4 {
                        let x = i32::from_le_bytes(src[4 * i..4 * i + 4].try_into().unwrap());
                        out[4 * i..4 * i + 4].copy_from_slice(&(x >> shift.min(31)).to_le_bytes());
                    }
                }
                3 => {
                    for i in 0..2 {
                        let x = i64::from_le_bytes(src[8 * i..8 * i + 8].try_into().unwrap());
                        out[8 * i..8 * i + 8].copy_from_slice(&(x >> shift.min(63)).to_le_bytes());
                    }
                }
                _ => unreachable!(),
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
        } else if (insn & 0xbf3f_fc00) == 0x0e21_4800 || (insn & 0xbf3f_fc00) == 0x2e21_2800 {
            // SQXTN / SQXTN2 / SQXTUN / SQXTUN2
            let high = ((insn >> 30) & 1) != 0;
            let unsigned = ((insn >> 29) & 1) != 0;
            let size = (insn >> 22) & 3;
            let src = self.v[rn];
            let mut out = if high { self.v[rd] } else { [0u8; 16] };
            let base = if high { 8 } else { 0 };
            match size {
                0 => {
                    for i in 0..8 {
                        let x = i16::from_le_bytes(src[2 * i..2 * i + 2].try_into().unwrap());
                        out[base + i] = if unsigned {
                            x.clamp(0, 255) as u8
                        } else {
                            x.clamp(-128, 127) as i8 as u8
                        };
                    }
                }
                1 => {
                    for i in 0..4 {
                        let x = i32::from_le_bytes(src[4 * i..4 * i + 4].try_into().unwrap());
                        let h: u16 = if unsigned {
                            x.clamp(0, 65535) as u16
                        } else {
                            x.clamp(-32768, 32767) as i16 as u16
                        };
                        out[base + 2 * i..base + 2 * i + 2].copy_from_slice(&h.to_le_bytes());
                    }
                }
                _ => return Err(format!("A64Vm: bad sqxt*n size {size}")),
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

fn verify_disasm_aarch64(label: &str, elf_bytes: &[u8]) {
    let dir = std::env::temp_dir().join(format!("wtime-a64-test-{}-{}", std::process::id(), label));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("out.elf");
    std::fs::write(&path, elf_bytes).unwrap();
    let out = Command::new("llvm-objdump")
        .args(["--triple=aarch64", "-d", "-h", path.to_str().unwrap()])
        .output()
        .expect("llvm-objdump must be installed to verify AArch64 encodings");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "llvm-objdump failed on {label}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("elf64-littleaarch64"),
        "expected elf64-littleaarch64 header for {label}, got:\n{}",
        &stdout[..stdout.len().min(400)]
    );
    for line in stdout.lines() {
        assert!(
            !line.contains("<unknown>") && !line.contains(".word"),
            "invalid AArch64 encoding in {label}: {line}"
        );
    }
}

#[test]
fn aarch64_spectre_mitigations_emit_barrier_pairs_and_preserve_results() {
    let wasm = crate::x64::tests_unit::spectre_mitigations_wasm();
    let mut barrier = 0xd503_379fu32.to_le_bytes().to_vec();
    barrier.extend_from_slice(&0xd503_3fdfu32.to_le_bytes());
    for spectre_mitigations in [false, true] {
        let img = compile_wasm_to_aarch64_for_test(
            &wasm,
            &A64CompileOptions {
                spectre_mitigations,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            img.text.windows(8).step_by(4).any(|bytes| bytes == barrier),
            spectre_mitigations
        );
        let calls = [0, 1, 5, 6, 65536].map(|arg| ("run", Value::I32(arg)));
        assert_aarch64_image_matches_oracle("spectre mitigations", &wasm, &calls, 16, &img);
    }
}

#[test]
fn aarch64_spectre_bulk_helpers_and_drop_scrub() {
    let wasm = crate::x64::tests_unit::spectre_bulk_and_scrub_wasm();
    let mut barrier = 0xd503_379fu32.to_le_bytes().to_vec();
    barrier.extend_from_slice(&0xd503_3fdfu32.to_le_bytes());
    let has_barrier = |bytes: &[u8]| bytes.windows(8).step_by(4).any(|w| w == barrier);

    let validated = wtime_validate::validate(
        &wasm,
        &crate::x64::module::x64_validate_features(),
        &crate::x64::module::x64_validate_limits(),
    )
    .unwrap();
    let module = crate::x64::module::admit_x64_module(validated.decoded()).unwrap();

    for spectre_mitigations in [false, true] {
        let layout = crate::x64::CtxLayout::compute(&module, Vec::new())
            .unwrap()
            .with_spectre_mitigations(spectre_mitigations);
        let tables = crate::x64::runtime::RuntimeTables::default();
        let helpers = super::runtime::emit_a64_helpers(&module, &layout, &tables).unwrap();
        let helper_map: std::collections::BTreeMap<u32, &[u8]> = helpers
            .iter()
            .map(|(id, asm)| (*id, asm.code.as_slice()))
            .collect();
        for id in [
            crate::x64::HELPER_MEM_COPY,
            crate::x64::HELPER_MEM_FILL,
            crate::x64::HELPER_EXTRA_MEM_COPY,
            crate::x64::HELPER_EXTRA_MEM_FILL,
            crate::x64::HELPER_MEM_INIT,
            crate::x64::HELPER_TABLE_INIT,
            crate::x64::HELPER_TABLE_COPY,
            crate::x64::HELPER_TABLE_GROW,
            crate::x64::HELPER_TABLE_FILL,
        ] {
            assert_eq!(
                has_barrier(helper_map[&id]),
                spectre_mitigations,
                "aarch64 helper {id} barrier mismatch for spectre={spectre_mitigations}"
            );
        }
        let exports = super::runtime::emit_a64_exports(&module, &layout, &tables).unwrap();
        let drop_asm = exports
            .iter()
            .find(|(name, _)| *name == "blot_aot_drop")
            .unwrap();
        assert_eq!(has_barrier(&drop_asm.1.code), spectre_mitigations);

        let img = compile_wasm_to_aarch64_for_test(
            &wasm,
            &A64CompileOptions {
                spectre_mitigations,
                ..Default::default()
            },
        )
        .unwrap();
        verify_disasm_aarch64(
            if spectre_mitigations {
                "spectre_bulk_on"
            } else {
                "spectre_bulk_off"
            },
            &img.elf,
        );
        let calls = [0, 1, 2, 3, 4, 5, 6].map(|mode| ("run", Value::I32(mode)));
        assert_aarch64_image_matches_oracle("spectre bulk", &wasm, &calls, 96, &img);

        // Directly verify that `blot_aot_drop` scrubs linear memory 0, extra memory 1,
        // active dynamic table entries, and `Ctx` iff `spectre_mitigations == true`.
        let mut vm = A64Vm::new(&img);
        let exp: std::collections::BTreeMap<String, u64> =
            img.export_vaddrs.iter().cloned().collect();
        let trap_slot = vm.alloc_seg(16);
        let res_slot = vm.alloc_seg(16);
        let name_slot = vm.alloc_seg(16);
        vm.write_bytes(name_slot, b"run").unwrap();

        vm.x[0] = 0;
        vm.x[1] = 0;
        vm.x[2] = 0;
        vm.x[3] = trap_slot;
        vm.run_until_ret(exp["blot_aot_new"], 200_000).unwrap();
        let ctx = vm.x[0];
        assert_ne!(ctx, 0);

        vm.x[0] = ctx;
        vm.x[1] = name_slot;
        vm.x[2] = 3;
        vm.x[3] = 0;
        vm.x[4] = res_slot;
        vm.x[5] = trap_slot;
        vm.run_until_ret(exp["blot_aot_call_export"], 500_000)
            .unwrap();
        assert_eq!(vm.x[0], 0);
        assert_eq!(vm.read_u64(res_slot).unwrap(), 337);

        let mem0_base = vm.read_u64(ctx + crate::x64::OFF_MEM_BASE as u64).unwrap();
        let mem0_len = vm.read_u64(ctx + crate::x64::OFF_MEM_LEN as u64).unwrap() as usize;
        let em_off = layout.extra_mem_offs[0] as u64;
        let mem1_base = vm.read_u64(ctx + em_off).unwrap();
        let mem1_len = vm.read_u64(ctx + em_off + 8).unwrap() as usize;
        let (tbl_off, _, _) = *layout.dyn_tables.values().next().unwrap();
        let tbl_base = vm.read_u64(ctx + tbl_off as u64).unwrap();
        let tbl_len = (vm.read_u64(ctx + tbl_off as u64 + 8).unwrap() as u32) as usize * 8;
        let ctx_len = vm
            .read_u64(ctx + crate::x64::OFF_HANDLE_ALLOC_BYTES as u64)
            .unwrap() as usize;

        // Every region contains non-zero data before drop.
        assert!(
            vm.read_bytes(mem0_base, mem0_len)
                .unwrap()
                .iter()
                .any(|&b| b != 0)
        );
        assert!(
            vm.read_bytes(mem1_base, mem1_len)
                .unwrap()
                .iter()
                .any(|&b| b != 0)
        );
        assert!(
            vm.read_bytes(tbl_base, tbl_len)
                .unwrap()
                .iter()
                .any(|&b| b != 0)
        );
        assert!(vm.read_bytes(ctx, ctx_len).unwrap().iter().any(|&b| b != 0));

        vm.x[0] = ctx;
        vm.run_until_ret(exp["blot_aot_drop"], 200_000).unwrap();

        let all_zero = |bytes: &[u8]| bytes.iter().all(|&b| b == 0);
        assert_eq!(
            all_zero(vm.read_bytes(mem0_base, mem0_len).unwrap()),
            spectre_mitigations
        );
        assert_eq!(
            all_zero(vm.read_bytes(mem1_base, mem1_len).unwrap()),
            spectre_mitigations
        );
        assert_eq!(
            all_zero(vm.read_bytes(tbl_base, tbl_len).unwrap()),
            spectre_mitigations
        );
        assert_eq!(
            all_zero(vm.read_bytes(ctx, ctx_len).unwrap()),
            spectre_mitigations
        );
    }
}

/// Runs `(name, arg)` through both `wtime-runtime` and the compiled AArch64 ELF64 binary
/// (via `blot_aot_new` + `blot_aot_call_export` inside `A64Vm`) and asserts bit-exact parity!
fn assert_aarch64_oracle(label: &str, wasm: &[u8], calls: &[(&str, Value)], mem_check_len: usize) {
    let img = compile_wasm_to_aarch64_for_test(
        wasm,
        &A64CompileOptions {
            target: X64Target::BlotCdylib,
            optimize: true,
            jobs: 0,
            deadline: None,
            ..Default::default()
        },
    )
    .unwrap_or_else(|e| panic!("aarch64 compile failed for {label}: {e:?}"));
    verify_disasm_aarch64(label, &img.elf);
    assert_aarch64_image_matches_oracle(label, wasm, calls, mem_check_len, &img);
}

fn assert_aarch64_image_matches_oracle(
    label: &str,
    wasm: &[u8],
    calls: &[(&str, Value)],
    mem_check_len: usize,
    img: &A64CompiledImage,
) {
    // 1. Reference `wtime-runtime` instance.
    let cfg = Config {
        features: x64_validate_features(),
        limits: x64_validate_limits(),
    };
    let engine = Engine::new(cfg).unwrap();
    let compiled = engine.compile(wasm).unwrap();
    let mut store = Store::new(&engine);
    let linker = Linker::new(&engine);
    let inst = linker.instantiate(&mut store, &compiled).unwrap();

    // 2. Emulated AArch64 instance calling real `blot_aot_new` & `blot_aot_call_export`!
    let mut vm = A64Vm::new(img);
    let exp_map: BTreeMap<String, u64> = img.export_vaddrs.iter().cloned().collect();
    let fn_new = exp_map["blot_aot_new"];
    let fn_call = exp_map["blot_aot_call_export"];
    let fn_ver = exp_map["blot_aot_abi_version"];

    vm.run_until_ret(fn_ver, 100).unwrap();
    assert_eq!(vm.x[0], 1, "{label}: blot_aot_abi_version must return 1");

    let scratch_page = vm.alloc_seg(4096);
    let trap_ptr = scratch_page;
    let res_ptr = scratch_page + 16;
    let name_buf = scratch_page + 64;

    vm.x[0] = 0;
    vm.x[1] = 0;
    vm.x[2] = 0;
    vm.x[3] = trap_ptr;
    vm.run_until_ret(fn_new, 10_000_000).unwrap();
    let ctx_ptr = vm.x[0];
    assert_ne!(ctx_ptr, 0, "{label}: blot_aot_new returned NULL");

    for &(fname, ref arg) in calls {
        let External::Func(fhandle) = inst.export(&store, fname).unwrap() else {
            panic!("export {fname} is not a func");
        };
        let ref_res = store.invoke(fhandle, std::slice::from_ref(arg));
        let arg_bits: u64 = match *arg {
            Value::I32(v) => u64::from(v as u32),
            Value::I64(v) => v as u64,
            Value::F32(b) => u64::from(b),
            Value::F64(b) => b,
            _ => panic!("unsupported oracle arg {arg:?}"),
        };
        vm.write_bytes(name_buf, fname.as_bytes()).unwrap();
        vm.write_bytes(trap_ptr, &[0u8]).unwrap();
        vm.write_bytes(res_ptr, &0u64.to_le_bytes()).unwrap();
        vm.x[0] = ctx_ptr;
        vm.x[1] = name_buf;
        vm.x[2] = fname.len() as u64;
        vm.x[3] = arg_bits;
        vm.x[4] = res_ptr;
        vm.x[5] = trap_ptr;
        vm.run_until_ret(fn_call, 50_000_000).unwrap();
        let rc = vm.x[0] as u32;
        let a64_trap = vm.read_bytes(trap_ptr, 1).unwrap()[0];
        let a64_res = vm.read_u64(res_ptr).unwrap();
        match ref_res {
            Ok(RunOutcome::Returned(vals)) => {
                assert_eq!(
                    rc, 0,
                    "{label}/{fname}({arg:?}): expected ok, got rc={rc} trap={a64_trap}"
                );
                let expected_bits: u64 = match vals.first() {
                    None => 0,
                    Some(Value::I32(v)) => u64::from(*v as u32),
                    Some(Value::I64(v)) => *v as u64,
                    Some(Value::F32(b)) => u64::from(*b),
                    Some(Value::F64(b)) => *b,
                    other => panic!("unexpected ret {other:?}"),
                };
                assert_eq!(
                    a64_res, expected_bits,
                    "{label}/{fname}({arg:?}): AArch64={a64_res:#x} != wtime-runtime={expected_bits:#x}"
                );
            }
            Ok(RunOutcome::Exception(_)) | Err(_) => {
                assert_eq!(
                    rc, 1,
                    "{label}/{fname}({arg:?}): expected guest trap rc=1, got rc={rc}"
                );
                assert_ne!(
                    a64_trap, 0,
                    "{label}/{fname}({arg:?}): trap code must be non-zero"
                );
            }
            other => panic!("unexpected outcome {other:?}"),
        }
    }

    if mem_check_len > 0 {
        let External::Memory(mhandle) = inst
            .export(&store, "blot:memory")
            .or_else(|_| inst.export(&store, "memory"))
            .unwrap()
        else {
            panic!("missing exported memory");
        };
        let ref_mem = store.read_memory(mhandle, 0, mem_check_len).unwrap();
        let a64_mem_base = vm.read_u64(ctx_ptr + OFF_MEM_BASE as u64).unwrap();
        let a64_slice = vm.read_bytes(a64_mem_base, mem_check_len).unwrap();
        assert_eq!(
            a64_slice,
            ref_mem.as_slice(),
            "{label}: memory content mismatch"
        );
    }
    let _ = (HELPER_INITIALIZE, OFF_MEM_MAX_PAGES, OFF_STACK_FLOOR);
}

#[test]
fn aarch64_oracle_real_kernels_and_autovec_parity() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures");
    // 1. graph_bfs.wasm
    let bfs = std::fs::read(root.join("graph_bfs.wasm")).unwrap();
    assert_aarch64_oracle(
        "graph_bfs",
        &bfs,
        &[("prepare", Value::I32(128)), ("run", Value::I32(128))],
        1024,
    );
    // 2. parser_hash.wasm
    let ph = std::fs::read(root.join("parser_hash.wasm")).unwrap();
    assert_aarch64_oracle(
        "parser_hash",
        &ph,
        &[("prepare", Value::I32(256)), ("run", Value::I32(256))],
        512,
    );
    // 3. image_filter.wasm (exercises boundary-clamp peeling + NEON uaddlp byte-sum vectorizer!)
    let im = std::fs::read(root.join("image_filter.wasm")).unwrap();
    assert_aarch64_oracle(
        "image_filter",
        &im,
        &[
            ("prepare", Value::I32(256)),
            ("run", Value::I32(256)),
            ("run", Value::I32(17)),
            ("run", Value::I32(3)),
            ("run", Value::I32(1)),
        ],
        4352,
    );
}

#[test]
fn aarch64_oracle_arith_fp_memory64_slp_traps_and_standalone_exec() {
    fn leb_u32(out: &mut Vec<u8>, mut v: u32) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }
    fn sec(id: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![id];
        leb_u32(&mut out, payload.len() as u32);
        out.extend_from_slice(payload);
        out
    }
    fn body(locals: &[(u32, u8)], code: &[u8]) -> Vec<u8> {
        let mut p = Vec::new();
        leb_u32(&mut p, locals.len() as u32);
        for &(c, t) in locals {
            leb_u32(&mut p, c);
            p.push(t);
        }
        p.extend_from_slice(code);
        p.push(0x0b);
        let mut out = Vec::new();
        leb_u32(&mut out, p.len() as u32);
        out.extend_from_slice(&p);
        out
    }
    fn wasm_mod(secs: &[Vec<u8>]) -> Vec<u8> {
        let mut out = b"\x00asm\x01\x00\x00\x00".to_vec();
        for s in secs {
            out.extend_from_slice(s);
        }
        out
    }

    // Module 1: Comprehensive scalar, FP, div/rem traps, br_table, memory.copy/fill/grow, & f64x2 SLP.
    let mut types = vec![2];
    types.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // (i32) -> i32
    types.extend_from_slice(&[0x60, 1, 0x7e, 1, 0x7e]); // (i64) -> i64
    let funcs = vec![5, 0, 0, 1, 0, 0];
    let mem = vec![1, 0x01, 1, 3]; // min=1 max=3 pages
    let mut exps = vec![6];
    for (name, kind, idx) in [
        ("blot:memory", 2u8, 0u32),
        ("bits", 0, 0),
        ("div_s", 0, 1),
        ("fp_slp", 0, 2),
        ("brtab", 0, 3),
        ("memops", 0, 4),
    ] {
        leb_u32(&mut exps, name.len() as u32);
        exps.extend_from_slice(name.as_bytes());
        exps.push(kind);
        leb_u32(&mut exps, idx);
    }

    // f0(x): clz(x) + ctz(x) + popcnt(x) + rotl(x, 7) ^ rotr(x, 11)
    let b0 = vec![
        0x20, 0, 0x67, // clz
        0x20, 0, 0x68, 0x6a, // + ctz
        0x20, 0, 0x69, 0x6a, // + popcnt
        0x20, 0, 0x41, 7, 0x77, 0x6a, // + rotl(x, 7)
        0x20, 0, 0x41, 11, 0x78, 0x73, // ^ rotr(x, 11)
    ];
    // f1(d): i32.div_s(-2147483648, d) -> traps on d=0 and d=-1!
    let b1 = vec![0x41, 0x80, 0x80, 0x80, 0x80, 0x78, 0x20, 0, 0x6d];
    // f2(n: i64) -> i64: writes 8 f64 pairs and runs a counted f64x2 SLP loop exercising
    // fadd, fsub, fmul, fmin, fmax, and accumulator lanes on NEON!
    let mut b2 = Vec::new();
    for k in 0..8u32 {
        let base = k * 32;
        for (slot, val) in [
            (0u32, (k as f64) * 1.5 - 4.0),
            (8, (k as f64) * -0.75 + 2.5),
            (16, 0.5 + (k as f64) * 0.25),
            (24, -1.25 + (k as f64) * 0.125),
        ] {
            b2.push(0x41);
            leb_u32(&mut b2, base + slot);
            b2.push(0x44);
            b2.extend_from_slice(&val.to_le_bytes());
            b2.extend_from_slice(&[0x39, 3, 0]);
        }
    }
    // locals: 1:i32(i), 2:f64(acc0), 3:f64(acc1)
    // loop i = 0..8:
    //   off = i << 5
    //   nx = f64.min(f64.max((x + vx * 0.5) - 0.25, -2.0), 3.0)
    //   ny = f64.min(f64.max((y + vy * 0.5) - 0.25, -2.0), 3.0)
    //   store nx -> off+0, ny -> off+8; acc0 += nx; acc1 += ny
    fn push_f64(out: &mut Vec<u8>, v: f64) {
        out.push(0x44);
        out.extend_from_slice(&v.to_le_bytes());
    }
    b2.extend_from_slice(&[0x03, 0x40]); // loop
    // store nx at off+0
    b2.extend_from_slice(&[0x20, 1, 0x41, 5, 0x74]); // off
    b2.extend_from_slice(&[0x20, 1, 0x41, 5, 0x74, 0x2b, 3, 0]); // x
    b2.extend_from_slice(&[0x20, 1, 0x41, 5, 0x74, 0x2b, 3, 16]); // vx
    push_f64(&mut b2, 0.5);
    b2.extend_from_slice(&[0xa2, 0xa0]); // x + vx*0.5
    push_f64(&mut b2, 0.25);
    b2.push(0xa1); // - 0.25
    push_f64(&mut b2, -2.0);
    b2.push(0xa5); // f64.max(..., -2.0)
    push_f64(&mut b2, 3.0);
    b2.push(0xa4); // f64.min(..., 3.0)
    b2.extend_from_slice(&[0x39, 3, 0]);
    // store ny at off+8
    b2.extend_from_slice(&[0x20, 1, 0x41, 5, 0x74]); // off
    b2.extend_from_slice(&[0x20, 1, 0x41, 5, 0x74, 0x2b, 3, 8]); // y
    b2.extend_from_slice(&[0x20, 1, 0x41, 5, 0x74, 0x2b, 3, 24]); // vy
    push_f64(&mut b2, 0.5);
    b2.extend_from_slice(&[0xa2, 0xa0]);
    push_f64(&mut b2, 0.25);
    b2.push(0xa1);
    push_f64(&mut b2, -2.0);
    b2.push(0xa5);
    push_f64(&mut b2, 3.0);
    b2.push(0xa4);
    b2.extend_from_slice(&[0x39, 3, 8]);
    // acc0 += mem[off+0]; acc1 += mem[off+8]
    b2.extend_from_slice(&[0x20, 2, 0x20, 1, 0x41, 5, 0x74, 0x2b, 3, 0, 0xa0, 0x21, 2]);
    b2.extend_from_slice(&[0x20, 3, 0x20, 1, 0x41, 5, 0x74, 0x2b, 3, 8, 0xa0, 0x21, 3]);
    // i += 1; br_if 0 (i < 8)
    b2.extend_from_slice(&[
        0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x41, 8, 0x49, 0x0d, 0, 0x0b,
    ]);
    // return reinterpret((acc0 + acc1 + f64(n)).nearest())
    b2.extend_from_slice(&[0x20, 2, 0x20, 3, 0xa0, 0x20, 0, 0xb9, 0xa0, 0x9c, 0xbd]);
    // f3(i): br_table over 4 arms
    let b3 = vec![
        0x02, 0x7f, 0x02, 0x40, 0x02, 0x40, 0x02, 0x40, 0x20, 0, 0x0e, 3, 0, 1, 2,
        2, // br_table [0,1,2] default=2
        0x0b, 0x41, 10, 0x0c, 2, 0x0b, 0x41, 20, 0x0c, 1, 0x0b, 0x41, 30, 0x0b,
    ];
    // f4(delta): memory.fill + memory.copy + memory.grow(delta) + load
    let b4 = vec![
        0x41, 64, 0x41, 0x3c, 0x41, 32, 0xfc, 11, 0, // memory.fill(64, 0x3c, 32)
        0x41, 80, 0x41, 64, 0x41, 32, 0xfc, 10, 0, 0, // memory.copy(80, 64, 32)
        0x20, 0, 0x40, 0, // memory.grow(delta)
        0x41, 96, 0x2d, 0, 0, 0x6a, // + load8_u(96)
    ];

    let mut code = vec![5];
    code.extend_from_slice(&body(&[], &b0));
    code.extend_from_slice(&body(&[], &b1));
    code.extend_from_slice(&body(&[(1, 0x7f), (2, 0x7c)], &b2));
    code.extend_from_slice(&body(&[], &b3));
    code.extend_from_slice(&body(&[], &b4));

    let wasm = wasm_mod(&[
        sec(1, &types),
        sec(3, &funcs),
        sec(5, &mem),
        sec(7, &exps),
        sec(10, &code),
    ]);
    assert_aarch64_oracle(
        "a64_core",
        &wasm,
        &[
            ("bits", Value::I32(0)),
            ("bits", Value::I32(0x1234_5678)),
            ("bits", Value::I32(-1)),
            ("div_s", Value::I32(2)),
            ("div_s", Value::I32(0)),  // TRAP_DIV_ZERO
            ("div_s", Value::I32(-1)), // TRAP_INT_OVERFLOW
            ("fp_slp", Value::I64(7)),
            ("fp_slp", Value::I64(-42)),
            ("brtab", Value::I32(0)),
            ("brtab", Value::I32(1)),
            ("brtab", Value::I32(2)),
            ("brtab", Value::I32(99)),
            ("memops", Value::I32(1)),
            ("memops", Value::I32(5)), // exceeds max -> grow returns -1
        ],
        128,
    );

    // Module 2: Standalone static Linux AArch64 `ET_EXEC` with `memory64` + `_start`!
    let t2 = vec![1, 0x60, 0, 0];
    let f2 = vec![1, 0];
    let m2 = vec![1, 0x05, 1, 2]; // memory64 min=1 max=2
    let mut e2 = vec![1];
    e2.push(6);
    e2.extend_from_slice(b"_start");
    e2.push(0);
    e2.push(0);
    let mut c2 = vec![1];
    // memory64 store + load in `_start`
    c2.extend_from_slice(&body(
        &[],
        &[0x42, 16, 0x42, 42, 0x37, 3, 0, 0x42, 16, 0x29, 3, 0, 0x1a],
    ));
    let wasm64 = wasm_mod(&[
        sec(1, &t2),
        sec(3, &f2),
        sec(5, &m2),
        sec(7, &e2),
        sec(10, &c2),
    ]);
    let exec_img = compile_wasm_to_aarch64_for_test(
        &wasm64,
        &A64CompileOptions {
            target: X64Target::StandaloneExec,
            optimize: true,
            jobs: 0,
            deadline: None,
            ..Default::default()
        },
    )
    .expect("aarch64 standalone ET_EXEC compile failed");
    // Verify ELF header (`ET_EXEC = 2`, `EM_AARCH64 = 183`) and valid disassembly via llvm-objdump!
    assert_eq!(
        u16::from_le_bytes(exec_img.elf[16..18].try_into().unwrap()),
        2
    );
    assert_eq!(
        u16::from_le_bytes(exec_img.elf[18..20].try_into().unwrap()),
        183
    );
    verify_disasm_aarch64("a64_standalone_mem64", &exec_img.elf);
    // Execute `_start` from ELF `e_entry` inside our pure-Rust AArch64 VM and assert clean exit(0)!
    let entry_va = u64::from_le_bytes(exec_img.elf[24..32].try_into().unwrap());
    let mut vm = A64Vm::new(&exec_img);
    vm.run_until_ret(entry_va, 1_000_000).unwrap();
    assert_eq!(
        vm.exited,
        Some(0),
        "standalone AArch64 ET_EXEC must exit(0)"
    );
}

#[test]
fn aarch64_oracle_all_236_simd_opcodes_madd_msub_and_parallel_determinism() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, leb_u32, section, type_sec, wasm_module,
    };

    fn push_simd_op(out: &mut Vec<u8>, op: u16) {
        assert_eq!(op >> 8, 0xfd);
        out.push(0xfd);
        leb_u32(out, u32::from(op & 0xff));
    }
    fn push_v128_const(out: &mut Vec<u8>, bytes: [u8; 16]) {
        out.push(0xfd);
        leb_u32(out, 12);
        out.extend_from_slice(&bytes);
    }

    let covered = std::cell::RefCell::new(std::collections::BTreeSet::<u16>::new());
    let emit_op = |out: &mut Vec<u8>, op: u16| {
        covered.borrow_mut().insert(op);
        push_simd_op(out, op);
    };

    // Rich edge-case seed identical to x64 `oracle_hill1_all_236_simd_opcodes`.
    let mut seed = [0u8; 256];
    seed[0..16].copy_from_slice(&[
        0x00, 0x01, 0x7f, 0x80, 0x81, 0xff, 0x10, 0x20, 0xfe, 0x02, 0x55, 0xaa, 0x0f, 0xf0, 0x33,
        0xcc,
    ]);
    seed[0..2].copy_from_slice(&(-32768i16).to_le_bytes());
    seed[16..32].copy_from_slice(&[
        0x00, 0x80, 0x7f, 0x80, 0xff, 0x01, 0x00, 0x7f, 0x03, 0x11, 0x10, 0x20, 0xff, 0x00, 0x07,
        0x08,
    ]);
    for (i, v) in [
        (-0.0f32).to_bits(),
        3.75f32.to_bits(),
        0x7fc0_1234u32,
        (-2147483904.0f32).to_bits(),
    ]
    .into_iter()
    .enumerate()
    {
        seed[32 + i * 4..36 + i * 4].copy_from_slice(&v.to_le_bytes());
    }
    for (i, v) in [
        0.0f32.to_bits(),
        (-3.75f32).to_bits(),
        2147483648.0f32.to_bits(),
        4294967296.0f32.to_bits(),
    ]
    .into_iter()
    .enumerate()
    {
        seed[48 + i * 4..52 + i * 4].copy_from_slice(&v.to_le_bytes());
    }
    for (i, v) in [
        f32::INFINITY.to_bits(),
        f32::NEG_INFINITY.to_bits(),
        3000000000.0f32.to_bits(),
        (-0.5f32).to_bits(),
    ]
    .into_iter()
    .enumerate()
    {
        seed[64 + i * 4..68 + i * 4].copy_from_slice(&v.to_le_bytes());
    }
    seed[80..88].copy_from_slice(&(-0.0f64).to_bits().to_le_bytes());
    seed[88..96].copy_from_slice(&3.75f64.to_bits().to_le_bytes());
    seed[96..104].copy_from_slice(&0.0f64.to_bits().to_le_bytes());
    seed[104..112].copy_from_slice(&0x7ff8_0000_0000_0042u64.to_le_bytes());
    seed[112..120].copy_from_slice(&(-3_000_000_000.0f64).to_bits().to_le_bytes());
    seed[120..128].copy_from_slice(&5_000_000_000.0f64.to_bits().to_le_bytes());
    seed[128..136].copy_from_slice(&f64::NEG_INFINITY.to_bits().to_le_bytes());
    seed[136..144].copy_from_slice(&3_000_000_000.5f64.to_bits().to_le_bytes());
    seed[144..152].copy_from_slice(&i64::MIN.to_le_bytes());
    seed[152..160].copy_from_slice(&i64::MAX.to_le_bytes());
    seed[160..168].copy_from_slice(&(-1i64).to_le_bytes());
    seed[168..176].copy_from_slice(&0x0123_4567_89ab_cdefi64.to_le_bytes());

    let mut out_off: i32 = 512;
    let store_v128 =
        |b: &mut Vec<u8>,
         cursor: &mut i32,
         cov: &std::cell::RefCell<std::collections::BTreeSet<u16>>| {
            b.extend_from_slice(&[0x21, 1]);
            b.push(0x41);
            leb_i32(b, *cursor);
            b.extend_from_slice(&[0x20, 1]);
            cov.borrow_mut().insert(0xfd0b);
            push_simd_op(b, 0xfd0b);
            b.extend_from_slice(&[0, 0]);
            *cursor += 16;
        };
    let load_at =
        |b: &mut Vec<u8>, off: i32, cov: &std::cell::RefCell<std::collections::BTreeSet<u16>>| {
            b.push(0x41);
            leb_i32(b, off);
            cov.borrow_mut().insert(0xfd00);
            push_simd_op(b, 0xfd00);
            b.extend_from_slice(&[0, 0]);
        };

    // f0: loads, lane loads/stores, shuffle, swizzle, splats, extract/replace, bitselect, to_i32
    let mut b0 = Vec::new();
    for op in [
        0xfd00, 0xfd01, 0xfd02, 0xfd03, 0xfd04, 0xfd05, 0xfd06, 0xfd07, 0xfd08, 0xfd09, 0xfd0a,
        0xfd5c, 0xfd5d,
    ] {
        b0.extend_from_slice(&[0x41, 0]);
        emit_op(&mut b0, op);
        b0.extend_from_slice(&[0, 0]);
        store_v128(&mut b0, &mut out_off, &covered);
    }
    covered.borrow_mut().insert(0xfd0c);
    push_v128_const(
        &mut b0,
        [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
    );
    store_v128(&mut b0, &mut out_off, &covered);
    for lanes in [
        [0, 16, 1, 17, 2, 18, 15, 31, 30, 14, 7, 23, 8, 24, 0, 31],
        [15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0],
        [
            16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31,
        ],
    ] {
        load_at(&mut b0, 0, &covered);
        load_at(&mut b0, 16, &covered);
        emit_op(&mut b0, 0xfd0d);
        b0.extend_from_slice(&lanes);
        store_v128(&mut b0, &mut out_off, &covered);
    }
    load_at(&mut b0, 0, &covered);
    load_at(&mut b0, 16, &covered);
    emit_op(&mut b0, 0xfd0e);
    store_v128(&mut b0, &mut out_off, &covered);
    for (op, push_arg) in [
        (0xfd0fu16, vec![0x20, 0]),
        (0xfd10, vec![0x20, 0]),
        (0xfd11, vec![0x20, 0]),
        (0xfd12, vec![0x20, 0, 0xac]),
        (0xfd13, vec![0x20, 0, 0xb2]),
        (0xfd14, vec![0x20, 0, 0xb7]),
    ] {
        b0.extend_from_slice(&push_arg);
        emit_op(&mut b0, op);
        store_v128(&mut b0, &mut out_off, &covered);
    }
    let mix_i32 = |b: &mut Vec<u8>| {
        b.extend_from_slice(&[0x20, 2, 0x41, 31, 0x6c, 0x73, 0x21, 2]);
    };
    for (op, lane, conv) in [
        (0xfd15u16, 3u8, vec![]),
        (0xfd16, 3, vec![]),
        (0xfd18, 1, vec![]),
        (0xfd19, 1, vec![]),
        (0xfd1b, 2, vec![]),
        (0xfd1d, 1, vec![0xa7]),
        (0xfd1f, 1, vec![0xbc]),
        (0xfd21, 1, vec![0xbd, 0xa7]),
    ] {
        load_at(&mut b0, if op >= 0xfd1f { 32 } else { 0 }, &covered);
        emit_op(&mut b0, op);
        b0.push(lane);
        b0.extend_from_slice(&conv);
        mix_i32(&mut b0);
    }
    for (op, lane, val_ops) in [
        (0xfd17u16, 5u8, vec![0x20, 0]),
        (0xfd1a, 3, vec![0x20, 0]),
        (0xfd1c, 2, vec![0x20, 0]),
        (0xfd1e, 1, vec![0x20, 0, 0xac]),
        (0xfd20, 2, vec![0x20, 0, 0xb2]),
        (0xfd22, 1, vec![0x20, 0, 0xb7]),
    ] {
        load_at(&mut b0, 0, &covered);
        b0.extend_from_slice(&val_ops);
        emit_op(&mut b0, op);
        b0.push(lane);
        store_v128(&mut b0, &mut out_off, &covered);
    }
    for (op, lane) in [(0xfd54u16, 7u8), (0xfd55, 5), (0xfd56, 3), (0xfd57, 1)] {
        b0.extend_from_slice(&[0x41, 4]);
        load_at(&mut b0, 0, &covered);
        emit_op(&mut b0, op);
        b0.extend_from_slice(&[0, 0, lane]);
        store_v128(&mut b0, &mut out_off, &covered);
    }
    for (op, lane) in [(0xfd58u16, 7u8), (0xfd59, 5), (0xfd5a, 3), (0xfd5b, 1)] {
        b0.push(0x41);
        leb_i32(&mut b0, out_off);
        load_at(&mut b0, 0, &covered);
        emit_op(&mut b0, op);
        b0.extend_from_slice(&[0, 0, lane]);
        out_off += 16;
    }
    for op in [
        0xfd53u16, 0xfd63, 0xfd83, 0xfda3, 0xfdc3, 0xfd64, 0xfd84, 0xfda4, 0xfdc4,
    ] {
        for off in [0, 16, 144] {
            load_at(&mut b0, off, &covered);
            emit_op(&mut b0, op);
            mix_i32(&mut b0);
        }
        push_v128_const(&mut b0, [0xff; 16]);
        emit_op(&mut b0, op);
        mix_i32(&mut b0);
    }
    load_at(&mut b0, 0, &covered);
    load_at(&mut b0, 16, &covered);
    load_at(&mut b0, 144, &covered);
    emit_op(&mut b0, 0xfd52);
    store_v128(&mut b0, &mut out_off, &covered);
    b0.extend_from_slice(&[0x20, 2]);

    // f1: ALL unary V128 ops + ALL 12 shifts
    let mut b1 = Vec::new();
    for &(op, offs) in &[
        (0xfd4du16, &[0i32][..]),
        (0xfd5e, &[80, 96, 112]),
        (0xfd5f, &[32, 48, 64]),
        (0xfd60, &[0, 16]),
        (0xfd61, &[0, 16]),
        (0xfd62, &[0, 16]),
        (0xfd67, &[32, 48, 64]),
        (0xfd68, &[32, 48, 64]),
        (0xfd69, &[32, 48, 64]),
        (0xfd6a, &[32, 48, 64]),
        (0xfd74, &[80, 96, 112, 128]),
        (0xfd75, &[80, 96, 112, 128]),
        (0xfd7a, &[80, 96, 112, 128]),
        (0xfd94, &[80, 96, 112, 128]),
        (0xfd7c, &[0, 16]),
        (0xfd7d, &[0, 16]),
        (0xfd7e, &[0, 16]),
        (0xfd7f, &[0, 16]),
        (0xfd80, &[0, 16]),
        (0xfd81, &[0, 16]),
        (0xfd87, &[0]),
        (0xfd88, &[0]),
        (0xfd89, &[0]),
        (0xfd8a, &[0]),
        (0xfda0, &[0, 144]),
        (0xfda1, &[0, 144]),
        (0xfda7, &[0]),
        (0xfda8, &[0]),
        (0xfda9, &[0]),
        (0xfdaa, &[0]),
        (0xfdc0, &[144, 160]),
        (0xfdc1, &[144, 160]),
        (0xfdc7, &[0, 144]),
        (0xfdc8, &[0, 144]),
        (0xfdc9, &[0, 144]),
        (0xfdca, &[0, 144]),
        (0xfde0, &[32, 48, 64]),
        (0xfde1, &[32, 48, 64]),
        (0xfde3, &[32, 48, 64]),
        (0xfdec, &[80, 96, 112]),
        (0xfded, &[80, 96, 112]),
        (0xfdef, &[80, 96, 112]),
        (0xfdf8, &[32, 48, 64]),
        (0xfdf9, &[32, 48, 64]),
        (0xfdfa, &[0, 144]),
        (0xfdfb, &[0, 144]),
        (0xfdfc, &[80, 96, 112, 128]),
        (0xfdfd, &[80, 96, 112, 128]),
        (0xfdfe, &[0, 144]),
        (0xfdff, &[0, 144]),
    ] {
        for &off in offs {
            load_at(&mut b1, off, &covered);
            emit_op(&mut b1, op);
            store_v128(&mut b1, &mut out_off, &covered);
        }
    }
    for op in [
        0xfd6bu16, 0xfd6c, 0xfd6d, 0xfd8b, 0xfd8c, 0xfd8d, 0xfdab, 0xfdac, 0xfdad, 0xfdcb, 0xfdcc,
        0xfdcd,
    ] {
        for off in [0, 144] {
            load_at(&mut b1, off, &covered);
            b1.extend_from_slice(&[0x20, 0]);
            emit_op(&mut b1, op);
            store_v128(&mut b1, &mut out_off, &covered);
        }
    }
    b1.push(0x41);
    leb_i32(&mut b1, out_off);

    // f2: ALL binary V128 ops
    let mut b2 = Vec::new();
    for &op in &[
        0xfd23u16, 0xfd24, 0xfd25, 0xfd26, 0xfd27, 0xfd28, 0xfd29, 0xfd2a, 0xfd2b, 0xfd2c, 0xfd2d,
        0xfd2e, 0xfd2f, 0xfd30, 0xfd31, 0xfd32, 0xfd33, 0xfd34, 0xfd35, 0xfd36, 0xfd37, 0xfd38,
        0xfd39, 0xfd3a, 0xfd3b, 0xfd3c, 0xfd3d, 0xfd3e, 0xfd3f, 0xfd40, 0xfd4e, 0xfd4f, 0xfd50,
        0xfd51, 0xfd65, 0xfd66, 0xfd85, 0xfd86, 0xfd6e, 0xfd6f, 0xfd70, 0xfd71, 0xfd72, 0xfd73,
        0xfd76, 0xfd77, 0xfd78, 0xfd79, 0xfd7b, 0xfd82, 0xfd8e, 0xfd8f, 0xfd90, 0xfd91, 0xfd92,
        0xfd93, 0xfd95, 0xfd96, 0xfd97, 0xfd98, 0xfd99, 0xfd9b, 0xfd9c, 0xfd9d, 0xfd9e, 0xfd9f,
        0xfdae, 0xfdb1, 0xfdb5, 0xfdb6, 0xfdb7, 0xfdb8, 0xfdb9, 0xfdba, 0xfdbc, 0xfdbd, 0xfdbe,
        0xfdbf, 0xfdce, 0xfdd1, 0xfdd5, 0xfdd6, 0xfdd7, 0xfdd8, 0xfdd9, 0xfdda, 0xfddb, 0xfddc,
        0xfddd, 0xfdde, 0xfddf,
    ] {
        let (a_off, b_off) = if op >= 0xfdce { (144, 160) } else { (0, 16) };
        load_at(&mut b2, a_off, &covered);
        load_at(&mut b2, b_off, &covered);
        emit_op(&mut b2, op);
        store_v128(&mut b2, &mut out_off, &covered);
    }
    for op in [
        0xfd41u16, 0xfd42, 0xfd43, 0xfd44, 0xfd45, 0xfd46, 0xfde4, 0xfde5, 0xfde6, 0xfde7, 0xfde8,
        0xfde9, 0xfdea, 0xfdeb,
    ] {
        for (a_off, b_off) in [(32, 48), (48, 32), (32, 64)] {
            load_at(&mut b2, a_off, &covered);
            load_at(&mut b2, b_off, &covered);
            emit_op(&mut b2, op);
            store_v128(&mut b2, &mut out_off, &covered);
        }
    }
    for op in [
        0xfd47u16, 0xfd48, 0xfd49, 0xfd4a, 0xfd4b, 0xfd4c, 0xfdf0, 0xfdf1, 0xfdf2, 0xfdf3, 0xfdf4,
        0xfdf5, 0xfdf6, 0xfdf7,
    ] {
        for (a_off, b_off) in [(80, 96), (96, 80), (112, 128)] {
            load_at(&mut b2, a_off, &covered);
            load_at(&mut b2, b_off, &covered);
            emit_op(&mut b2, op);
            store_v128(&mut b2, &mut out_off, &covered);
        }
    }
    b2.push(0x41);
    leb_i32(&mut b2, out_off);

    assert_eq!(covered.borrow().len(), 236);
    assert!(out_off < 65_536);

    // f3: exercises integer `madd`/`msub` fusion + wide overlapping `memory.copy` (1..=64 B) & `memory.fill`!
    // madd: (x * y) + z; msub: z - (x * y)
    let mut b3 = vec![
        // x = arg, y = arg + 7, z = arg ^ 0x55
        0x20, 0, 0x41, 7, 0x6a, 0x21, 1, // local 1 = y
        0x20, 0, 0x41, 0x55, 0x73, 0x21, 2, // local 2 = z
        // madd: (x * y) + z
        0x20, 0, 0x20, 1, 0x6c, 0x20, 2, 0x6a, // msub: z - (y * (x ^ 3))
        0x20, 2, 0x20, 1, 0x20, 0, 0x41, 3, 0x73, 0x6c, 0x6b, // combine
        0x73,
    ];
    // Wide overlapping memory.copy (sizes 17, 32, 49, 64, fwd & bwd) + memory.fill(64)
    for &(len, bwd_s, fwd_s) in &[(17i32, 5i32, 3i32), (32, 8, 7), (49, 13, 11), (64, 15, 19)] {
        b3.push(0x41);
        leb_i32(&mut b3, 256 + bwd_s);
        b3.push(0x41);
        leb_i32(&mut b3, 256);
        b3.push(0x41);
        leb_i32(&mut b3, len);
        b3.extend_from_slice(&[0xfc, 10, 0, 0]);
        b3.push(0x41);
        leb_i32(&mut b3, 256 - fwd_s);
        b3.push(0x41);
        leb_i32(&mut b3, 256);
        b3.push(0x41);
        leb_i32(&mut b3, len);
        b3.extend_from_slice(&[0xfc, 10, 0, 0]);
    }
    b3.push(0x41);
    leb_i32(&mut b3, 384);
    b3.extend_from_slice(&[0x20, 0, 0x41]);
    leb_i32(&mut b3, 64);
    b3.extend_from_slice(&[0xfc, 11, 0]);

    let mut data_sec = vec![1, 0x00, 0x41, 0, 0x0b];
    leb_u32(&mut data_sec, seed.len() as u32);
    data_sec.extend_from_slice(&seed);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 0]),
        section(5, &[1, 0x01, 1, 1]),
        export_sec(&[
            ("blot:memory", 2, 0),
            ("simd_misc", 0, 0),
            ("simd_un_shift", 0, 1),
            ("simd_bin", 0, 2),
            ("madd_copy", 0, 3),
        ]),
        code_sec(&[
            enc_body(&[(1, 0x7b), (1, 0x7f)], &b0),
            enc_body(&[(1, 0x7b)], &b1),
            enc_body(&[(1, 0x7b)], &b2),
            enc_body(&[(2, 0x7f)], &b3),
        ]),
        section(11, &data_sec),
    ]);

    assert_aarch64_oracle(
        "a64_simd_236",
        &wasm,
        &[
            ("simd_misc", Value::I32(-42)),
            ("simd_bin", Value::I32(0)),
            ("simd_un_shift", Value::I32(0)),
            ("simd_un_shift", Value::I32(1)),
            ("simd_un_shift", Value::I32(7)),
            ("simd_un_shift", Value::I32(15)),
            ("simd_un_shift", Value::I32(63)),
            ("simd_un_shift", Value::I32(-1)),
            ("madd_copy", Value::I32(12345)),
            ("madd_copy", Value::I32(-77)),
        ],
        out_off as usize,
    );

    // Parallel compilation determinism: `--jobs 1` vs `--jobs 8` MUST emit 100% byte-identical ELF!
    for (name, bytes) in [
        ("simd236", wasm.as_slice()),
        (
            "image_filter",
            &std::fs::read(
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/image_filter.wasm"),
            )
            .unwrap(),
        ),
        (
            "graph_bfs",
            &std::fs::read(
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/graph_bfs.wasm"),
            )
            .unwrap(),
        ),
    ] {
        let j1 = compile_wasm_to_aarch64_for_test(
            bytes,
            &A64CompileOptions {
                target: X64Target::BlotCdylib,
                optimize: true,
                jobs: 1,
                deadline: None,
                ..Default::default()
            },
        )
        .unwrap();
        let j8 = compile_wasm_to_aarch64_for_test(
            bytes,
            &A64CompileOptions {
                target: X64Target::BlotCdylib,
                optimize: true,
                jobs: 8,
                deadline: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            j1.elf, j8.elf,
            "aarch64 --jobs 1 vs --jobs 8 ELF must be byte-identical for {name}"
        );
    }
}

#[test]
fn aarch64_oracle_step3_blur3_magic_hoist_and_f64x4() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, leb_u32, section, type_sec, wasm_module,
    };
    // Seed 0..128 with [255, 255, 255, ...] and mixed bytes.
    let mut seed = vec![0u8; 128];
    for (i, b) in seed.iter_mut().enumerate() {
        *b = if i < 6 {
            255
        } else {
            ((i.wrapping_mul(37).wrapping_add(11)) & 0xff) as u8
        };
    }
    let mut f64_seg = Vec::new();
    for v in [1.5f64, -0.0, 7.25, -4.5, 2.25, 0.0, -3.5, 4.0] {
        f64_seg.extend_from_slice(&v.to_le_bytes());
    }
    let mut data_sec = vec![2, 0, 0x41, 0, 0x0b];
    leb_u32(&mut data_sec, seed.len() as u32);
    data_sec.extend_from_slice(&seed);
    data_sec.extend_from_slice(&[0, 0x41]);
    leb_i32(&mut data_sec, 1024);
    data_sec.push(0x0b);
    leb_u32(&mut data_sec, f64_seg.len() as u32);
    data_sec.extend_from_slice(&f64_seg);

    // f0(n): 3-tap blur / 3 -> dst 512 (triggers Op::MemByteBlur3Div on AArch64 lowering!).
    let mut b0 = vec![
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 1, 0x41,
        1, 0x6b, 0x41, 0, 0x20, 1, 0x1b, 0x21, 2, 0x20, 0, 0x41, 1, 0x6b, 0x20, 1, 0x41, 1, 0x6a,
        0x20, 1, 0x41, 1, 0x6a, 0x20, 0, 0x4f, 0x1b, 0x21, 3, 0x20, 1, 0x20, 2, 0x2d, 0, 0, 0x20,
        1, 0x2d, 0, 0, 0x6a, 0x20, 3, 0x2d, 0, 0, 0x6a, 0x41, 3, 0x6e, 0x3a, 0, 0x80, 0x04, 0x20,
        1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x41, 0, 0x21, 1, 0x41, 0, 0x21, 2, 0x02,
        0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 2, 0x41, 31, 0x6c, 0x20, 1, 0x2d,
        0, 0x80, 0x04, 0x6a, 0x21, 2, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x20,
        2,
    ];
    let _ = &mut b0;

    // f1(mode): F64x4BinMem (mem rhs + splat rhs) returning low 32 bits of XOR of stored f64 bits.
    let mut b1 = Vec::new();
    b1.push(0x41);
    leb_i32(&mut b1, 1088);
    b1.extend_from_slice(&[0x21, 1, 0x41]);
    leb_i32(&mut b1, 1024);
    b1.extend_from_slice(&[0x21, 11, 0x41]);
    leb_i32(&mut b1, 1056);
    b1.extend_from_slice(&[0x21, 12]);
    for k in 0..4usize {
        b1.extend_from_slice(&[0x20, 11, 0x2b, 3, (k * 8) as u8, 0x21, (2 + k) as u8]);
    }
    for k in 0..4usize {
        b1.extend_from_slice(&[0x20, 12, 0x2b, 3, (k * 8) as u8, 0x21, (6 + k) as u8]);
    }
    for k in 0..4usize {
        b1.extend_from_slice(&[
            0x20,
            1,
            0x20,
            (2 + k) as u8,
            0x20,
            (6 + k) as u8,
            0xa0,
            0x39,
            3,
            (k * 8) as u8,
        ]);
    }
    // Scale 4 lanes in-place by f64::from(mode + 2) (splat rhs!)
    b1.extend_from_slice(&[0x20, 0, 0x41, 2, 0x6a, 0xb7, 0x21, 10]); // local 10 = f64(mode + 2)
    for k in 0..4usize {
        b1.extend_from_slice(&[
            0x20,
            1,
            0x20,
            1,
            0x2b,
            3,
            (k * 8) as u8,
            0x20,
            10,
            0xa2,
            0x39,
            3,
            (k * 8) as u8,
        ]);
    }
    b1.extend_from_slice(&[0x20, 1, 0x28, 2, 0]);
    for k in 1..8usize {
        b1.extend_from_slice(&[0x20, 1, 0x28, 2, (k * 4) as u8, 0x73]);
    }

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        section(5, &[1, 0x01, 1, 1]),
        export_sec(&[("blot:memory", 2, 0), ("blur3", 0, 0), ("f64x4", 0, 1)]),
        code_sec(&[
            enc_body(&[(3, 0x7f)], &b0),
            enc_body(&[(1, 0x7f), (9, 0x7c), (2, 0x7f)], &b1),
        ]),
        section(11, &data_sec),
    ]);

    assert_aarch64_oracle(
        "a64_step3_blur3_f64x4",
        &wasm,
        &[
            ("blur3", Value::I32(0)),
            ("blur3", Value::I32(3)),
            ("blur3", Value::I32(18)),
            ("blur3", Value::I32(67)),
            ("f64x4", Value::I32(1)),
            ("f64x4", Value::I32(-5)),
        ],
        1120,
    );
}

#[test]
fn aarch64_incremental_cache_1fn_edit_byte_exact() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, section, type_sec, wasm_module,
    };

    // Build an 8-function module with a small inlinable helper, a br_table jump table,
    // a global effect, and independent sibling functions so a 1-function edit exercises
    // partial reuse, inliner dirty propagation, jump-table caching, and byte-exact linking!
    let make_mod = |edited_const: i32, helper_const: i32| -> Vec<u8> {
        let mut bodies: Vec<Vec<u8>> = Vec::new();
        // f0(x): small helper x + helper_const (inlined into f1)
        let mut b0 = vec![0x20, 0, 0x41];
        leb_i32(&mut b0, helper_const);
        b0.push(0x6a);
        bodies.push(enc_body(&[], &b0));
        // f1(x): calls f0(x) * 3
        bodies.push(enc_body(&[], &[0x20, 0, 0x10, 0, 0x41, 3, 0x6c]));
        // f2(x): br_table switch over 0..3 -> exercises cached jump tables!
        bodies.push(enc_body(
            &[],
            &[
                0x02, 0x7f, 0x02, 0x40, 0x02, 0x40, 0x02, 0x40, 0x20, 0, 0x0e, 3, 0, 1, 2, 2, 0x0b,
                0x41, 11, 0x0c, 2, 0x0b, 0x41, 22, 0x0c, 1, 0x0b, 0x41, 33, 0x0b,
            ],
        ));
        // f3..f6: untouched functions
        for k in 0..4i32 {
            let mut bk = vec![0x20, 0, 0x41];
            leb_i32(&mut bk, 100 + k * 7);
            bk.extend_from_slice(&[0x6a, 0x41, 5, 0x6c]);
            bodies.push(enc_body(&[], &bk));
        }
        // f7(x): edited target leaf function
        let mut b7 = vec![0x20, 0, 0x41];
        leb_i32(&mut b7, edited_const);
        b7.push(0x73); // xor
        bodies.push(enc_body(&[], &b7));

        wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f])]),
            func_sec(&[0; 8]),
            section(5, &[1, 0x01, 1, 2]),
            export_sec(&[
                ("blot:memory", 2, 0),
                ("f1", 0, 1),
                ("f2", 0, 2),
                ("f7", 0, 7),
            ]),
            code_sec(&bodies),
        ])
    };

    let root = crate::build::create_fresh_test_root("wtime-aot-a64-inc");
    let inc_dir = root.0.join("a64-inc");
    let gen_fp = [0x42u8; 32];

    let w1 = make_mod(17, 5);
    let w2 = make_mod(99, 5); // 1-fn leaf edit (f7)
    let w3 = make_mod(99, 13); // 1-fn inlined-callee edit (f0 -> must recompile f0 + caller f1!)

    // 1. Cold build populates `a64-inc` + `.vidx`.
    let cold_w1_nocache = compile_wasm_to_aarch64_for_test(
        &w1,
        &A64CompileOptions {
            target: X64Target::BlotCdylib,
            optimize: true,
            jobs: 4,
            ..Default::default()
        },
    )
    .unwrap();
    let cold_w1_cache = compile_wasm_to_aarch64_for_test(
        &w1,
        &A64CompileOptions {
            target: X64Target::BlotCdylib,
            optimize: true,
            jobs: 4,
            inc_cache_dir: Some(inc_dir.clone()),
            gen_fingerprint: gen_fp,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(cold_w1_nocache.elf, cold_w1_cache.elf);
    assert_eq!(cold_w1_cache.inc_reused_funcs, 0);

    // 2. Warm 1-fn leaf edit (f7): MUST reuse 7/8 functions AND be 100% byte-identical to cold w2!
    let cold_w2 = compile_wasm_to_aarch64_for_test(
        &w2,
        &A64CompileOptions {
            target: X64Target::BlotCdylib,
            optimize: true,
            jobs: 4,
            ..Default::default()
        },
    )
    .unwrap();
    let warm_w2 = compile_wasm_to_aarch64_for_test(
        &w2,
        &A64CompileOptions {
            target: X64Target::BlotCdylib,
            optimize: true,
            jobs: 4,
            inc_cache_dir: Some(inc_dir.clone()),
            gen_fingerprint: gen_fp,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        warm_w2.inc_reused_funcs, 7,
        "1-fn leaf edit must reuse 7/8 functions"
    );
    assert_eq!(
        warm_w2.elf, cold_w2.elf,
        "a64-inc 1-fn leaf edit must emit 100% byte-identical ELF to cold compile"
    );

    // 3. Warm 1-fn inlined-callee edit (f0 -> invalidates f0 & caller f1, reuses 6/8)!
    let cold_w3 = compile_wasm_to_aarch64_for_test(
        &w3,
        &A64CompileOptions {
            target: X64Target::BlotCdylib,
            optimize: true,
            jobs: 4,
            ..Default::default()
        },
    )
    .unwrap();
    let warm_w3 = compile_wasm_to_aarch64_for_test(
        &w3,
        &A64CompileOptions {
            target: X64Target::BlotCdylib,
            optimize: true,
            jobs: 4,
            inc_cache_dir: Some(inc_dir.clone()),
            gen_fingerprint: gen_fp,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        warm_w3.inc_reused_funcs, 6,
        "inlined helper edit must invalidate f0 + caller f1 and reuse 6/8"
    );
    assert_eq!(
        warm_w3.elf, cold_w3.elf,
        "a64-inc inlined-callee edit must emit 100% byte-identical ELF to cold compile"
    );

    // Each policy has its own function cache. A size-mode warm edit must
    // reproduce the cold compiler, including its stricter inlining limits.
    for store_context_restore in [
        crate::x64::StoreContextRestore::Inline,
        crate::x64::StoreContextRestore::Shared,
    ] {
        let options = A64CompileOptions {
            optimize_for_size: true,
            store_context_restore,
            gen_fingerprint: gen_fp,
            inc_cache_dir: Some(inc_dir.clone()),
            ..Default::default()
        };
        let first = compile_wasm_to_aarch64_for_test(&w1, &options).unwrap();
        assert_eq!(first.inc_reused_funcs, 0);
        let warm = compile_wasm_to_aarch64_for_test(&w2, &options).unwrap();
        assert!(warm.inc_reused_funcs > 0);
        let cold = compile_wasm_to_aarch64_for_test(
            &w2,
            &A64CompileOptions {
                inc_cache_dir: None,
                ..options
            },
        )
        .unwrap();
        assert_eq!(cold.elf, warm.elf);
    }

    // 4. Corruption fallback: flip a byte in `a64-inc/*.bin`, verify clean cold fallback & exact ELF!
    for entry in std::fs::read_dir(&inc_dir).unwrap().flatten() {
        if entry.path().extension().and_then(|e| e.to_str()) == Some("bin") {
            let mut bytes = std::fs::read(entry.path()).unwrap();
            bytes[20] ^= 0xff;
            std::fs::write(entry.path(), bytes).unwrap();
        }
    }
    let after_corrupt = compile_wasm_to_aarch64_for_test(
        &w3,
        &A64CompileOptions {
            target: X64Target::BlotCdylib,
            optimize: true,
            jobs: 2,
            inc_cache_dir: Some(inc_dir),
            gen_fingerprint: gen_fp,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(after_corrupt.inc_reused_funcs, 0);
    assert_eq!(after_corrupt.elf, cold_w3.elf);
    let _ = std::fs::remove_dir_all(&root.0);
}

#[test]
fn aarch64_standalone_guard_page_bce_and_goose_ryu_wasi_parity() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, leb_u32, section, type_sec, wasm_module,
    };

    fn enc_import(out: &mut Vec<u8>, m: &str, f: &str, type_idx: u32) {
        leb_u32(out, m.len() as u32);
        out.extend_from_slice(m.as_bytes());
        leb_u32(out, f.len() as u32);
        out.extend_from_slice(f.as_bytes());
        out.push(0x00); // func import
        leb_u32(out, type_idx);
    }

    // 1. Standalone Goose + WASI + env binary testing Ryū f64/f32 formatting, integers, bools,
    //    stdin `bench_input`/`bench_input_f64`, `format_f64`, and WASI `fd_write`!
    // Types:
    //  0: () -> ()
    //  1: (f64) -> ()
    //  2: (f32) -> ()
    //  3: (i32, f64) -> i32
    //  4: (i64) -> ()
    //  5: (i32) -> ()
    //  6: () -> i64
    //  7: () -> f64
    //  8: (i32, i32) -> ()
    //  9: (i32, i32, i32, i32) -> i32
    let types = type_sec(&[
        (&[], &[]),
        (&[0x7c], &[]),
        (&[0x7d], &[]),
        (&[0x7f, 0x7c], &[0x7f]),
        (&[0x7e], &[]),
        (&[0x7f], &[]),
        (&[], &[0x7e]),
        (&[], &[0x7c]),
        (&[0x7f, 0x7f], &[]),
        (&[0x7f, 0x7f, 0x7f, 0x7f], &[0x7f]),
    ]);
    let mut imp = Vec::new();
    leb_u32(&mut imp, 10);
    enc_import(&mut imp, "goose", "print_f64", 1); // 0
    enc_import(&mut imp, "goose", "print_f32", 2); // 1
    enc_import(&mut imp, "goose", "format_f64", 3); // 2
    enc_import(&mut imp, "goose", "print_i64", 4); // 3
    enc_import(&mut imp, "goose", "print_bool", 5); // 4
    enc_import(&mut imp, "goose", "newline", 0); // 5
    enc_import(&mut imp, "goose", "write", 8); // 6
    enc_import(&mut imp, "env", "bench_input", 6); // 7
    enc_import(&mut imp, "env", "bench_input_f64", 7); // 8
    enc_import(&mut imp, "wasi_snapshot_preview1", "fd_write", 9); // 9

    let mut body = Vec::new();
    let f64_cases: &[(f64, &str)] = &[
        (0.0, "0.0"),
        (-0.0, "-0.0"),
        (1.0, "1.0"),
        (-42.5, "-42.5"),
        (0.1, "0.1"),
        (1e-5, "1e-05"),
        (1e20, "1e+20"),
        (std::f64::consts::PI, "3.141592653589793"),
        (f64::NAN, "nan"),
        (f64::INFINITY, "inf"),
        (f64::NEG_INFINITY, "-inf"),
        (f64::MIN_POSITIVE, "2.2250738585072014e-308"),
        (f64::from_bits(1), "5e-324"),
    ];
    let mut expected_stdout = String::new();
    for &(v, exp) in f64_cases {
        body.push(0x44);
        body.extend_from_slice(&v.to_le_bytes());
        body.extend_from_slice(&[0x10, 0, 0x10, 5]); // print_f64; newline
        expected_stdout.push_str(exp);
        expected_stdout.push('\n');
    }
    for &(v, exp) in &[(0.1f32, "0.1"), (-0.0f32, "-0.0"), (f32::INFINITY, "inf")] {
        body.push(0x43);
        body.extend_from_slice(&v.to_le_bytes());
        body.extend_from_slice(&[0x10, 1, 0x10, 5]); // print_f32; newline
        expected_stdout.push_str(exp);
        expected_stdout.push('\n');
    }
    // format_f64(1024, 123.456) -> len; goose::write(1024, len); newline
    body.push(0x41);
    leb_i32(&mut body, 1024);
    body.push(0x44);
    body.extend_from_slice(&123.456f64.to_le_bytes());
    body.extend_from_slice(&[0x10, 2, 0x21, 0, 0x41]);
    leb_i32(&mut body, 1024);
    body.extend_from_slice(&[0x20, 0, 0x10, 6, 0x10, 5]);
    expected_stdout.push_str("123.456\n");

    // Read stdin "42 -3.125\n" via bench_input + bench_input_f64 and print them!
    body.extend_from_slice(&[0x10, 7, 0x10, 3, 0x10, 5]); // print_i64(bench_input()); newline
    body.extend_from_slice(&[0x10, 8, 0x10, 0, 0x10, 5]); // print_f64(bench_input_f64()); newline
    body.extend_from_slice(&[0x41, 1, 0x10, 4, 0x10, 5]); // print_bool(1); newline
    expected_stdout.push_str("42\n-3.125\ntrue\n");

    // WASI fd_write(1, iov@0 -> {ptr: 2048 ("WASI\n"), len: 5}, 1, nout@16)
    let mut data_sec = vec![1, 0, 0x41];
    leb_i32(&mut data_sec, 2048);
    data_sec.push(0x0b);
    leb_u32(&mut data_sec, 5);
    data_sec.extend_from_slice(b"WASI\n");
    body.extend_from_slice(&[0x41, 0, 0x41]);
    leb_i32(&mut body, 2048);
    body.extend_from_slice(&[
        0x36, 2, 0, // mem[0] = 2048
        0x41, 4, 0x41, 5, 0x36, 2, 0, // mem[4] = 5
        0x41, 1, 0x41, 0, 0x41, 1, 0x41, 16, 0x10, 9, 0x1a, // fd_write(1, 0, 1, 16); drop
    ]);
    expected_stdout.push_str("WASI\n");

    let wasm_goose = wasm_module(&[
        types,
        section(2, &imp),
        func_sec(&[0]),
        section(5, &[1, 0x01, 1, 1]),
        export_sec(&[("memory", 2, 0), ("_start", 0, 10)]),
        code_sec(&[enc_body(&[(1, 0x7f)], &body)]),
        section(11, &data_sec),
    ]);
    let img_goose = compile_wasm_to_aarch64_for_test(
        &wasm_goose,
        &A64CompileOptions {
            target: X64Target::StandaloneExec,
            optimize: true,
            jobs: 1,
            ..Default::default()
        },
    )
    .expect("aarch64 standalone Goose+WASI compile failed");
    verify_disasm_aarch64("a64_standalone_goose_ryu", &img_goose.elf);
    let mut vm = A64Vm::new(&img_goose);
    vm.stdin = b"42 -3.125\n".to_vec();
    vm.run_until_ret(img_goose.entry_vaddr.unwrap(), 2_000_000)
        .unwrap();
    assert_eq!(
        vm.exited,
        Some(0),
        "stderr={:?}",
        String::from_utf8_lossy(&vm.stderr)
    );
    assert_eq!(
        String::from_utf8(vm.stdout).unwrap(),
        expected_stdout,
        "AArch64 Ryū / Goose / WASI stdout mismatch"
    );

    // 2. Standalone memory32 guard-page BCE + hardware SIGSEGV OOB trap test!
    //    `load_at(idx)` executes an unchecked load (elided by guard-page BCE!) at `idx = 65536`,
    //    landing in the `PROT_NONE` guard region -> SIGSEGV handler writes canonical message and exits(1)!
    let wasm_oob = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        section(5, &[1, 0x01, 1, 1]),
        export_sec(&[("memory", 2, 0), ("_start", 0, 0)]),
        code_sec(&[enc_body(
            &[],
            &[
                0x41, 0x80, 0x80, 0x04, // i32.const 65536 (first byte of PROT_NONE guard!)
                0x28, 2,
                0,    // i32.load (software bounds check elided -> hardware guard fault!)
                0x1a, // drop
            ],
        )]),
    ]);
    let img_oob = compile_wasm_to_aarch64_for_test(
        &wasm_oob,
        &A64CompileOptions {
            target: X64Target::StandaloneExec,
            optimize: true,
            jobs: 1,
            ..Default::default()
        },
    )
    .expect("aarch64 standalone guard-page OOB compile failed");
    verify_disasm_aarch64("a64_standalone_guard_oob", &img_oob.elf);
    let mut vm_oob = A64Vm::new(&img_oob);
    vm_oob
        .run_until_ret(img_oob.entry_vaddr.unwrap(), 1_000_000)
        .unwrap();
    assert_eq!(vm_oob.exited, Some(1), "guard-page OOB must exit(1)");
    assert_eq!(
        String::from_utf8_lossy(&vm_oob.stderr),
        "out of bounds memory access\n"
    );
}

#[test]
fn aarch64_oracle_stage6_narrow_eq_loops() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, section, type_sec, wasm_module,
    };
    // f0(packed): 2-key filtered loop `for v in init..limit { if v == k1 || v == k2 { acc = acc*131 + v + 3; mem[320+cnt] = v; cnt += 1 } }`
    let mut b0 = vec![
        0x20, 0, 0x41, 15, 0x71, 0x22, 1, 0x21, 5, // init = v
        0x20, 0, 0x41, 4, 0x76, 0x41, 15, 0x71, 0x21, 2, // limit
        0x20, 0, 0x41, 8, 0x76, 0x41, 15, 0x71, 0x21, 3, // k1
        0x20, 0, 0x41, 12, 0x76, 0x41, 15, 0x71, 0x21, 4, // k2
        0x41, 5, 0x21, 6, // acc = 5
        0x41, 0, 0x21, 7, // cnt = 0
        0x02, 0x40, 0x03, 0x40, 0x20, 5, 0x20, 2, 0x4f, 0x0d, 1, // if v >=u limit break
        0x20, 5, 0x20, 3, 0x46, 0x20, 5, 0x20, 4, 0x46, 0x72, // v == k1 || v == k2
        0x04, 0x40, 0x20, 6, 0x41,
    ];
    leb_i32(&mut b0, 131);
    b0.extend_from_slice(&[0x6c, 0x20, 5, 0x6a, 0x41, 3, 0x6a, 0x21, 6]);
    b0.extend_from_slice(&[0x20, 7, 0x41]);
    leb_i32(&mut b0, 320);
    b0.extend_from_slice(&[0x6a, 0x20, 5, 0x3a, 0, 0]);
    b0.extend_from_slice(&[
        0x20, 7, 0x41, 1, 0x6a, 0x21, 7, 0x0b, 0x20, 5, 0x41, 1, 0x6a, 0x21, 5, 0x0c, 0, 0x0b,
        0x0b, 0x20, 6, 0x20, 7, 0x41, 24, 0x74, 0x73,
    ]);
    // f1(packed): unguarded do-while loop (must NOT be mis-narrowed when init >= limit)
    let b1 = vec![
        0x20, 0, 0x41, 15, 0x71, 0x21, 1, // v = init
        0x20, 0, 0x41, 4, 0x76, 0x41, 15, 0x71, 0x21, 2, // limit
        0x20, 0, 0x41, 8, 0x76, 0x41, 15, 0x71, 0x21, 3, // k1
        0x41, 0, 0x21, 4, // acc = 0
        0x03, 0x40, 0x20, 1, 0x20, 3, 0x46, 0x04, 0x40, 0x20, 4, 0x20, 1, 0x6a, 0x41, 0xe4, 0x00,
        0x6a, 0x21, 4, 0x0b, 0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x20, 2, 0x49, 0x0d, 0, 0x0b, 0x20,
        4,
    ];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        section(5, &[1, 0x01, 1, 1]),
        export_sec(&[
            ("blot:memory", 2, 0),
            ("narrow_2k", 0, 0),
            ("dowhile_1k", 0, 1),
        ]),
        code_sec(&[enc_body(&[(7, 0x7f)], &b0), enc_body(&[(4, 0x7f)], &b1)]),
    ]);

    let mut calls = Vec::new();
    for (init, limit, k1, k2) in [
        (0, 0, 0, 0),
        (0, 1, 0, 0),
        (0, 10, 2, 7),
        (0, 10, 7, 2),
        (0, 10, 5, 5),
        (3, 10, 1, 8),
        (3, 10, 8, 12),
        (3, 10, 1, 12),
        (8, 3, 8, 9),
    ] {
        calls.push((
            "narrow_2k",
            Value::I32(init | (limit << 4) | (k1 << 8) | (k2 << 12)),
        ));
    }
    for (init, limit, k1) in [(5, 0, 5), (5, 5, 5), (2, 7, 4)] {
        calls.push(("dowhile_1k", Value::I32(init | (limit << 4) | (k1 << 8))));
    }
    assert_aarch64_oracle("a64_stage6_narrow_eq_loops", &wasm, &calls, 384);

    // Verify `fixtures/graph_bfs.wasm` parity on AArch64 too!
    let bfs_wasm =
        std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/graph_bfs.wasm"))
            .expect("read fixtures/graph_bfs.wasm");
    assert_aarch64_oracle(
        "a64_stage6_graph_bfs",
        &bfs_wasm,
        &[
            ("run", Value::I32(0)),
            ("run", Value::I32(1)),
            ("run", Value::I32(16)),
            ("run", Value::I32(64)),
            ("run", Value::I32(1024)),
        ],
        4224,
    );
}

#[test]
fn aarch64_oracle_stage7_relaxed_simd_tail_call_axpy_mem64_and_mul_strength() {
    use crate::x64::tests_unit::{
        build_axpy_edge_test_wasm, build_mem64_1branch_test_wasm, build_relaxed_simd_test_wasm,
        build_tail_call_test_wasm, code_sec, enc_body, export_sec, func_sec, leb_i32, type_sec,
        wasm_module,
    };

    // 1. ALL 20 relaxed SIMD opcodes on AArch64 NEON.
    let relaxed_wasm = build_relaxed_simd_test_wasm();
    assert_aarch64_oracle(
        "a64_stage7_relaxed_simd_all20",
        &relaxed_wasm,
        &[
            ("test_relaxed", Value::I32(0)),
            ("test_relaxed", Value::I32(1)),
            ("test_relaxed", Value::I32(2)),
        ],
        384,
    );

    // 2. `tail_call` (`return_call` + `return_call_indirect`): deep O(1) mutual recursion
    //    (> 1024 default call depth!), high-arity stack args, overflow multi-value returns, traps.
    let tail_wasm = build_tail_call_test_wasm();
    assert_aarch64_oracle(
        "a64_stage7_tail_call",
        &tail_wasm,
        &[
            ("even", Value::I32(0)),
            ("even", Value::I32(1)),
            ("even", Value::I32(2_500)),
            ("even", Value::I32(2_501)),
            ("even_ind", Value::I32(1_500)),
            ("even_ind", Value::I32(1_501)),
            ("grow_arity", Value::I32(0)),
            ("grow_arity", Value::I32(5)),
            ("grow_arity", Value::I32(1_500)),
            ("check_multiret", Value::I64(100)),
            ("check_multiret", Value::I64(-42)),
            ("grow_multiret", Value::I32(0)),
            ("grow_multiret", Value::I32(500)),
            ("ind_trap", Value::I32(5)),
            ("ind_trap", Value::I32(4)),
            ("ind_trap", Value::I32(99)),
        ],
        0,
    );

    // 3. `Op::F64AxpyLoop` edge cases + `matmul_f64.wasm` + `heapsort_i32.wasm` on AArch64 NEON.
    let axpy_wasm = build_axpy_edge_test_wasm();
    let axpy_calls: Vec<(&str, Value)> = (0..=10)
        .chain([20, 21, 22, 23, 99])
        .map(|k| ("run_case", Value::I32(k)))
        .collect();
    assert_aarch64_oracle("a64_stage7_f64_axpy_edges", &axpy_wasm, &axpy_calls, 512);

    for (name, arg) in [("matmul_f64", 16), ("heapsort_i32", 128)] {
        let wasm = std::fs::read(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("fixtures/{name}.wasm")),
        )
        .unwrap();
        assert_aarch64_oracle(
            &format!("a64_stage7_{name}"),
            &wasm,
            &[
                ("run", Value::I32(0)),
                ("run", Value::I32(1)),
                ("run", Value::I32(arg)),
            ],
            256,
        );
    }

    // 4. Growable `memory64` 1-branch bounds check on AArch64.
    let mem64_wasm = build_mem64_1branch_test_wasm();
    assert_aarch64_oracle(
        "a64_stage7_mem64_1branch",
        &mem64_wasm,
        &[
            ("load_off0", Value::I64(0)),
            ("load_off0", Value::I64(65528)),
            ("load_off0", Value::I64(65529)),
            ("load_off0", Value::I64(-1)),
            ("store_load_off8", Value::I64(0)),
            ("store_load_off8", Value::I64(65520)),
            ("store_load_off8", Value::I64(65521)),
            ("load_off_big", Value::I64(0)),
            ("grow_store_load_off8", Value::I64(70000)),
            ("load_off_big", Value::I64(0)),
        ],
        64,
    );

    // 5. AArch64 small-const multiply strength reduction (shifted ADD/SUB) & `val_upper32_zero` elision.
    let consts = [
        0,
        1,
        -1,
        2,
        -2,
        3,
        -3,
        5,
        -5,
        6,
        7,
        -7,
        9,
        -9,
        10,
        12,
        15,
        -15,
        17,
        18,
        20,
        24,
        25,
        27,
        31,
        -31,
        33,
        36,
        40,
        45,
        48,
        63,
        -63,
        65,
        72,
        81,
        i32::MIN,
    ];
    let mut b32 = vec![0x41, 0, 0x21, 1]; // acc = 0
    for &k in &consts {
        b32.extend_from_slice(&[0x20, 1, 0x20, 0, 0x41]);
        leb_i32(&mut b32, k);
        b32.extend_from_slice(&[0x6c, 0x73, 0x21, 1]); // acc ^= x * k
    }
    b32.extend_from_slice(&[0x20, 1]);

    let mut b64 = vec![0x42, 0, 0x21, 1]; // acc = 0
    for &k in &consts {
        b64.extend_from_slice(&[0x20, 1, 0x20, 0, 0x42]);
        leb_i32(&mut b64, k);
        b64.extend_from_slice(&[0x7e, 0x85, 0x21, 1]);
    }
    // Exercise `val_upper32_zero`: (x as u32 -> i64.extend_i32_u -> i32.wrap_i64 -> i64.extend_i32_u) ^ (x >> 32)
    b64.extend_from_slice(&[
        0x20, 1, 0x20, 0, 0xa7, 0xad, 0xa7, 0xad, 0x85, 0x20, 0, 0x42, 33, 0x88, 0xa7, 0xad, 0x85,
    ]);
    let mul_wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7e], &[0x7e])]),
        func_sec(&[0, 1]),
        export_sec(&[("mul32", 0, 0), ("mul64_u32z", 0, 1)]),
        code_sec(&[enc_body(&[(1, 0x7f)], &b32), enc_body(&[(1, 0x7e)], &b64)]),
    ]);
    assert_aarch64_oracle(
        "a64_stage7_mul_strength_u32z",
        &mul_wasm,
        &[
            ("mul32", Value::I32(0)),
            ("mul32", Value::I32(1)),
            ("mul32", Value::I32(-1)),
            ("mul32", Value::I32(0x1234_5678)),
            ("mul32", Value::I32(i32::MIN)),
            ("mul64_u32z", Value::I64(0)),
            ("mul64_u32z", Value::I64(-1)),
            ("mul64_u32z", Value::I64(0x1234_5678_9abc_def0)),
            ("mul64_u32z", Value::I64(i64::MIN)),
        ],
        0,
    );
}

#[test]
fn aarch64_oracle_wasm3_wide_arith_multi_mem_and_exceptions() {
    use crate::x64::tests_oracle::{
        build_exception_handling_test_wasm, build_multi_memory_test_wasm,
        build_wide_arithmetic_test_wasm,
    };

    // 1. Wasm 3.0 `wide-arithmetic` (0xfc13..=0xfc16: add128, sub128, mul_wide_s/SMULH, mul_wide_u/UMULH)
    let wa_wasm = build_wide_arithmetic_test_wasm();
    let wa_inputs = [
        0i64,
        1,
        -1,
        7,
        -7,
        i64::MIN,
        i64::MAX,
        0x0123_4567_89ab_cdef,
    ];
    let mut wa_calls = Vec::new();
    for &x in &wa_inputs {
        for exp in ["add128", "sub128", "mul_wide_s", "mul_wide_u"] {
            wa_calls.push((exp, Value::I64(x)));
        }
    }
    assert_aarch64_oracle("a64_wasm3_wide_arithmetic", &wa_wasm, &wa_calls, 0);

    // 2. Wasm 3.0 `multi-memory` (mem32 + mem32 + mem64, active data, SIMD lanes, grow, copy, fill, traps)
    let mm_wasm = build_multi_memory_test_wasm();
    assert_aarch64_oracle(
        "a64_wasm3_multi_memory",
        &mm_wasm,
        &[
            ("check_init", Value::I32(12345)),
            ("rw_and_simd", Value::I32(0x1357_9bdf)),
            ("grow_and_bulk", Value::I32(0x42)),
            ("oob_mem1", Value::I32(131068)),
            ("oob_mem1", Value::I32(131072)),
            ("oob_copy12", Value::I32(4)),
            ("oob_copy12", Value::I32(200_000)),
        ],
        288,
    );

    // 3. Wasm 3.0 `exception_handling` (try_table, throw, throw_ref, exnref, tail-call + EH, trap non-catch)
    let eh_wasm = build_exception_handling_test_wasm();
    let eh_calls: Vec<(&str, Value)> = (0..=13).map(|k| ("dispatch", Value::I32(k))).collect();
    assert_aarch64_oracle("a64_wasm3_exception_handling", &eh_wasm, &eh_calls, 0);

    // 4. Stage 9 loop codegen optimizations (Euclidean pow2 rem, bool-mask elision, small-loop unrolling)
    let s9_wasm = crate::x64::tests_oracle::build_stage9_loop_opt_test_wasm();
    let mut s9_calls = Vec::new();
    for x in [0, 1, -1, 7, 63, 64, -64, -65, i32::MIN, i32::MAX] {
        s9_calls.push(("euclid32", Value::I32(x)));
    }
    for x in [0i64, 1, -1, 31, 32, -32, -64, i64::MIN, i64::MAX] {
        s9_calls.push(("euclid64", Value::I64(x)));
    }
    for seed in [0, 1, 31, 63, 12345] {
        s9_calls.push(("stencil3x3", Value::I32(seed)));
    }
    for x in [-1, 0, 1, 2, 3, 4, 99] {
        s9_calls.push(("unroll_edge", Value::I32(x)));
    }
    assert_aarch64_oracle("a64_stage9_loop_opt", &s9_wasm, &s9_calls, 0);

    // 5. Passive bulk memory (`memory.init`/`data.drop`) and bulk table ops (`table.init`/`elem.drop`/`table.copy`/`table.grow`/`table.size`/`table.fill`/dynamic `call_indirect`)
    let bulk_wasm = crate::x64::tests_oracle::build_bulk_memory_and_table_ops_test_wasm();
    let bulk_calls: Vec<(&str, Value)> = (0..=10).map(|k| ("dispatch", Value::I32(k))).collect();
    assert_aarch64_oracle("a64_bulk_mem_table_ops", &bulk_wasm, &bulk_calls, 32);

    // 6. Wasm 3.0 `table64` + `function-references` (explicit table init, typed refs, call_ref, return_call_ref, br_on_null, br_on_non_null, ref.as_non_null, 64-bit table OOB)
    let t64_wasm = crate::x64::tests_oracle::build_table64_and_funcref_test_wasm();
    let t64_calls: Vec<(&str, Value)> = (0..=16).map(|k| ("dispatch", Value::I32(k))).collect();
    assert_aarch64_oracle("a64_wasm3_table64_funcref", &t64_wasm, &t64_calls, 0);
}

#[test]
fn aarch64_blot_abi8_full_18_exports_callbacks_reentry_globals_and_mem_grow() {
    use super::asm::{A64Asm, Cond, Reg};
    use crate::x64::tests_unit::{
        code_sec, enc_body, enc_str, export_sec, func_sec, leb_i32, leb_u32, section, type_sec,
        wasm_module,
    };

    // Module with:
    // - import 0: env::cb(i32) -> i32
    // - memory 0: min=1, max=4
    // - global 0: mut i32 = 100 (exported "g_mut", pinned!)
    // - global 1: immut i32 = -5 (exported "g_neg", folded negative i32 -> 32-bit zero-ext!)
    // - global 2: mut i64 = 0x1122_3344_5566_7788 (exported "g_i64")
    // - f1 ("blot:allocate"): g0 += arg; return g0
    // - f2 ("blot:reset"): g0 = arg; return arg + 1
    // - f3 ("blot:finish_invocation"): return g0
    // - f4 ("call_cb"): g0 += 1; return env::cb(arg)
    // - f5 ("div_trap"): 100 / arg
    let mut imp = vec![1];
    enc_str(&mut imp, "env");
    enc_str(&mut imp, "cb");
    imp.push(0x00);
    leb_u32(&mut imp, 0);

    let mut globs = vec![3];
    globs.extend_from_slice(&[0x7f, 1, 0x41]);
    leb_i32(&mut globs, 100);
    globs.push(0x0b);
    globs.extend_from_slice(&[0x7f, 0, 0x41]);
    leb_i32(&mut globs, -5);
    globs.push(0x0b);
    globs.extend_from_slice(&[0x7e, 1, 0x42]);
    crate::x64::tests_unit::leb_i64(&mut globs, 0x1122_3344_5566_7788);
    globs.push(0x0b);

    let b1 = vec![0x23, 0, 0x20, 0, 0x6a, 0x24, 0, 0x23, 0];
    let b2 = vec![0x20, 0, 0x24, 0, 0x20, 0, 0x41, 1, 0x6a];
    let b3 = vec![0x23, 0];
    let b4 = vec![0x23, 0, 0x41, 1, 0x6a, 0x24, 0, 0x20, 0, 0x10, 0];
    let b5 = vec![0x41, 0xe4, 0x00, 0x20, 0, 0x6d];

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[], &[0x7f])]),
        section(2, &imp),
        func_sec(&[0, 0, 1, 0, 0]),
        section(5, &[1, 0x01, 1, 4]),
        section(6, &globs),
        export_sec(&[
            ("blot:memory", 2, 0),
            ("blot:allocate", 0, 1),
            ("blot:reset", 0, 2),
            ("blot:finish_invocation", 0, 3),
            ("call_cb", 0, 4),
            ("div_trap", 0, 5),
            ("g_mut", 3, 0),
            ("g_neg", 3, 1),
            ("g_i64", 3, 2),
        ]),
        code_sec(&[
            enc_body(&[], &b1),
            enc_body(&[], &b2),
            enc_body(&[], &b3),
            enc_body(&[], &b4),
            enc_body(&[], &b5),
        ]),
    ]);

    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            target: X64Target::BlotCdylib,
            optimize: true,
            jobs: 2,
            deadline: None,
            ..Default::default()
        },
    )
    .expect("aarch64 blot cdylib compile with host imports");
    verify_disasm_aarch64("a64_blot_abi8_full", &img.elf);

    let exp: BTreeMap<String, u64> = img.export_vaddrs.iter().cloned().collect();
    assert_eq!(
        exp.len(),
        crate::x64::runtime::EXPORT_NAMES.len(),
        "all Blot ABI 8 exports must be present"
    );

    let mut vm = A64Vm::new(&img);
    let page = vm.alloc_seg(4096);
    let p0 = page;
    let p1 = page + 16;
    let p2 = page + 32;
    let p3 = page + 48;
    let sbuf = page + 128;

    // 1. abi_version == 1, import_count == 1, import_name(0) == ("env", "cb"), import_name(1) == 1
    vm.run_until_ret(exp["blot_aot_abi_version"], 100).unwrap();
    assert_eq!(vm.x[0], 1);
    vm.run_until_ret(exp["blot_aot_import_count"], 100).unwrap();
    assert_eq!(vm.x[0], 1);

    vm.x[0] = 0;
    vm.x[1] = p0;
    vm.x[2] = p1;
    vm.x[3] = p2;
    vm.x[4] = p3;
    vm.run_until_ret(exp["blot_aot_import_name"], 1000).unwrap();
    assert_eq!(vm.x[0], 0);
    let mod_ptr = vm.read_u64(p0).unwrap();
    let mod_len = vm.read_u64(p1).unwrap() as usize;
    let name_ptr = vm.read_u64(p2).unwrap();
    let name_len = vm.read_u64(p3).unwrap() as usize;
    assert_eq!(vm.read_bytes(mod_ptr, mod_len).unwrap(), b"env");
    assert_eq!(vm.read_bytes(name_ptr, name_len).unwrap(), b"cb");
    vm.x[0] = 1;
    vm.run_until_ret(exp["blot_aot_import_name"], 1000).unwrap();
    assert_eq!(vm.x[0], 1);

    // 2. Build an executable AArch64 host callback in A64Vm that verifies `ActiveCall*` via
    //    `blot_aot_active_mem_data`, `blot_aot_active_get_global`, and reentrant `blot_aot_active_allocate`!
    let cb_page = vm.alloc_seg(4096);
    let cb_scratch = page + 512;
    let gmut_name = page + 640;
    vm.write_bytes(gmut_name, b"g_mut").unwrap();
    let mut cb = A64Asm::new();
    let cb_fail = cb.new_label();
    let cb_ep = cb.new_label();
    // AAPCS64 args: X0=user, X1=ac, W2=imp_idx, X3=tok, X4=arg, X5=res_out
    cb.stp_x_pre(Reg::FP, Reg::LR, Reg::SP, -64);
    cb.stp_x(Reg::X19, Reg::X20, Reg::SP, 16);
    cb.stp_x(Reg::X21, Reg::X22, Reg::SP, 32);
    cb.mov_r(true, Reg::X19, Reg::X1); // ac
    cb.mov_r(true, Reg::X20, Reg::X4); // arg
    cb.mov_r(true, Reg::X21, Reg::X5); // res_out
    // (a) active_mem_data(ac, &mp, &ml) -> verify ml == 131072 (after mem_grow(1))
    cb.mov_r(true, Reg::X0, Reg::X19);
    cb.mov_imm64(Reg::X1, cb_scratch);
    cb.mov_imm64(Reg::X2, cb_scratch + 8);
    cb.mov_imm64(Reg::X9, exp["blot_aot_active_mem_data"]);
    cb.blr(Reg::X9);
    cb.mov_imm64(Reg::X9, cb_scratch + 8);
    cb.ldr_uimm(true, Reg::X10, Reg::X9, 0);
    cb.mov_imm64(Reg::X11, 131072);
    cb.cmp_r(true, Reg::X10, Reg::X11);
    cb.b_cond(Cond::Ne, cb_fail);
    // (b) active_get_global(ac, "g_mut", 5, &gv, &gk) -> X22 = gv (must see 101 after call_cb's g0+=1!)
    cb.mov_r(true, Reg::X0, Reg::X19);
    cb.mov_imm64(Reg::X1, gmut_name);
    cb.mov_imm64(Reg::X2, 5);
    cb.mov_imm64(Reg::X3, cb_scratch + 16);
    cb.mov_imm64(Reg::X4, cb_scratch + 24);
    cb.mov_imm64(Reg::X9, exp["blot_aot_active_get_global"]);
    cb.blr(Reg::X9);
    cb.cbnz(false, Reg::X0, cb_fail);
    cb.mov_imm64(Reg::X9, cb_scratch + 16);
    cb.ldr_uimm(true, Reg::X22, Reg::X9, 0);
    // (c) active_allocate(ac, 10, &ares, &atr) -> g0 becomes 111, ares == 111!
    cb.mov_r(true, Reg::X0, Reg::X19);
    cb.mov_imm32(Reg::X1, 10);
    cb.mov_imm64(Reg::X2, cb_scratch + 32);
    cb.mov_imm64(Reg::X3, cb_scratch + 40);
    cb.mov_imm64(Reg::X9, exp["blot_aot_active_allocate"]);
    cb.blr(Reg::X9);
    cb.cbnz(false, Reg::X0, cb_fail);
    cb.mov_imm64(Reg::X9, cb_scratch + 32);
    cb.ldr_uimm(false, Reg::X10, Reg::X9, 0); // ares (111)
    // *res_out = arg * 2 + gv + ares
    cb.lsl_imm(true, Reg::X11, Reg::X20, 1);
    cb.add_r(true, Reg::X11, Reg::X11, Reg::X22);
    cb.add_r(true, Reg::X11, Reg::X11, Reg::X10);
    cb.str_uimm(true, Reg::X11, Reg::X21, 0);
    cb.movz(false, Reg::X0, 0, 0);
    cb.b(cb_ep);
    cb.bind(cb_fail);
    cb.mov_imm32(Reg::X0, 1);
    cb.bind(cb_ep);
    cb.ldp_x(Reg::X21, Reg::X22, Reg::SP, 32);
    cb.ldp_x(Reg::X19, Reg::X20, Reg::SP, 16);
    cb.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 64);
    cb.ret();
    cb.finish().unwrap();
    vm.write_bytes(cb_page, &cb.code).unwrap();

    // 3. blot_aot_new with mem_limit_pages = 2 (PAGES, not bytes!)
    vm.x[0] = 0;
    vm.x[1] = cb_page;
    vm.x[2] = 2; // mem_limit_pages = 2
    vm.x[3] = p0;
    vm.run_until_ret(exp["blot_aot_new"], 10_000_000).unwrap();
    let ctx = vm.x[0];
    assert_ne!(ctx, 0, "blot_aot_new(limit=2 pages) failed");

    // 4. blot_aot_mem_data & blot_aot_mem_grow (respects mem_limit_pages=2!)
    vm.x[0] = ctx;
    vm.x[1] = p0;
    vm.x[2] = p1;
    vm.run_until_ret(exp["blot_aot_mem_data"], 1000).unwrap();
    assert_ne!(vm.read_u64(p0).unwrap(), 0);
    assert_eq!(vm.read_u64(p1).unwrap(), 65536);

    vm.x[0] = ctx;
    vm.x[1] = 1;
    vm.run_until_ret(exp["blot_aot_mem_grow"], 10_000).unwrap();
    assert_eq!(vm.x[0], 1);
    vm.x[0] = ctx;
    vm.x[1] = 1;
    vm.run_until_ret(exp["blot_aot_mem_grow"], 10_000).unwrap();
    assert_eq!(
        vm.x[0],
        u64::MAX,
        "grow past mem_limit_pages=2 must return -1"
    );

    // 5. blot_aot_get_global (folded negative i32 zero-ext, mutable i64) & blot_aot_set_global
    vm.write_bytes(sbuf, b"g_neg").unwrap();
    vm.x[0] = ctx;
    vm.x[1] = sbuf;
    vm.x[2] = 5;
    vm.x[3] = p0;
    vm.x[4] = p1;
    vm.run_until_ret(exp["blot_aot_get_global"], 10_000)
        .unwrap();
    assert_eq!(vm.x[0], 0);
    assert_eq!(vm.read_u64(p0).unwrap(), 0x0000_0000_ffff_fffb);
    assert_eq!(vm.read_bytes(p1, 1).unwrap()[0], 0);

    vm.write_bytes(sbuf, b"g_i64").unwrap();
    vm.x[0] = ctx;
    vm.x[1] = sbuf;
    vm.x[2] = 5;
    vm.x[3] = 0xfeed_face_cafe_babe;
    vm.run_until_ret(exp["blot_aot_set_global"], 10_000)
        .unwrap();
    assert_eq!(vm.x[0], 0);
    vm.x[0] = ctx;
    vm.x[1] = sbuf;
    vm.x[2] = 5;
    vm.x[3] = p0;
    vm.x[4] = p1;
    vm.run_until_ret(exp["blot_aot_get_global"], 10_000)
        .unwrap();
    assert_eq!(vm.x[0], 0);
    assert_eq!(vm.read_u64(p0).unwrap(), 0xfeed_face_cafe_babe);
    assert_eq!(vm.read_bytes(p1, 1).unwrap()[0], 1);

    // 6. blot_aot_call_export("call_cb", 5) -> host cb sees g_mut=101, calls active_allocate(10)->111, returns 5*2+101+111=222!
    vm.write_bytes(sbuf, b"call_cb").unwrap();
    vm.x[0] = ctx;
    vm.x[1] = sbuf;
    vm.x[2] = 7;
    vm.x[3] = 5;
    vm.x[4] = p0;
    vm.x[5] = p1;
    vm.run_until_ret(exp["blot_aot_call_export"], 10_000_000)
        .unwrap();
    assert_eq!(vm.x[0], 0, "call_cb failed");
    assert_eq!(vm.read_u64(p0).unwrap(), 222);

    // 7. blot_aot_call_allocate(9) -> 111+9 = 120; blot_aot_call_reset(50) -> 51; blot_aot_call_finish_invocation() -> 50
    vm.x[0] = ctx;
    vm.x[1] = 9;
    vm.x[2] = p0;
    vm.x[3] = p1;
    vm.run_until_ret(exp["blot_aot_call_allocate"], 10_000_000)
        .unwrap();
    assert_eq!(vm.x[0], 0);
    assert_eq!(
        u32::from_le_bytes(vm.read_bytes(p0, 4).unwrap().try_into().unwrap()),
        120
    );

    vm.x[0] = ctx;
    vm.x[1] = 50;
    vm.x[2] = p0;
    vm.x[3] = p1;
    vm.run_until_ret(exp["blot_aot_call_reset"], 10_000_000)
        .unwrap();
    assert_eq!(vm.x[0], 0);
    assert_eq!(
        u32::from_le_bytes(vm.read_bytes(p0, 4).unwrap().try_into().unwrap()),
        51
    );

    vm.x[0] = ctx;
    vm.x[1] = p0;
    vm.x[2] = p1;
    vm.run_until_ret(exp["blot_aot_call_finish_invocation"], 10_000_000)
        .unwrap();
    assert_eq!(vm.x[0], 0);
    assert_eq!(
        u32::from_le_bytes(vm.read_bytes(p0, 4).unwrap().try_into().unwrap()),
        50
    );

    // 8. Guest trap rc == 1, missing export rc == 3, blot_aot_drop succeeds cleanly.
    vm.write_bytes(sbuf, b"div_trap").unwrap();
    vm.x[0] = ctx;
    vm.x[1] = sbuf;
    vm.x[2] = 8;
    vm.x[3] = 0;
    vm.x[4] = p0;
    vm.x[5] = p1;
    vm.run_until_ret(exp["blot_aot_call_export"], 10_000_000)
        .unwrap();
    assert_eq!(vm.x[0], 1, "div_trap(0) must return rc=1");
    assert_ne!(vm.read_bytes(p1, 1).unwrap()[0], 0);

    vm.write_bytes(sbuf, b"nope").unwrap();
    vm.x[0] = ctx;
    vm.x[1] = sbuf;
    vm.x[2] = 4;
    vm.x[3] = 0;
    vm.x[4] = p0;
    vm.x[5] = p1;
    vm.run_until_ret(exp["blot_aot_call_export"], 10_000)
        .unwrap();
    assert_eq!(vm.x[0], 3, "missing export must return rc=3");

    vm.x[0] = ctx;
    vm.run_until_ret(exp["blot_aot_drop"], 10_000).unwrap();
}

#[test]
fn a64_hardening_large_spill_store_tableset_addscaled_and_simd_spills() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, leb_u32, section, type_sec, wasm_module,
    };

    // 1. Large spill frame (>4200 live i64 values => spill offsets > 32760 B, triggering the
    //    `emit_load_off` large-offset path that clobbers `SGP3`):
    //    - `Op::Store` with non-zero offset storing a deeply spilled i64 value to linear memory
    //    - `Op::TableSet` storing a deeply spilled funcref to a dynamic table
    //    - `Op::AddScaled` with `|disp| >= 4096` targeting a spilled destination
    let n_spill: u32 = 4300;
    let mut f0_body = Vec::new();
    // Compute v_0..v_{n_spill-1} as `param0 + k` and keep them live across the store!
    // Use an opaque helper call `f_id` so optimizer cannot fold/rematerialize them.
    for k in 0..n_spill {
        f0_body.push(0x20);
        leb_u32(&mut f0_body, 0);
        f0_body.push(0x42);
        leb_i32(&mut f0_body, (k + 1) as i32);
        f0_body.push(0x7c); // i64.add
        f0_body.push(0x10);
        leb_u32(&mut f0_body, 0); // call f_id(i64) -> i64
        f0_body.push(0x21);
        leb_u32(&mut f0_body, k + 1);
    }
    // Store deeply spilled local 1 and local n_spill at offset=16 and offset=24 (non-zero offsets!).
    f0_body.extend_from_slice(&[0x41, 0]);
    f0_body.push(0x20);
    leb_u32(&mut f0_body, 1);
    f0_body.extend_from_slice(&[0x37, 3, 16]); // i64.store offset=16
    f0_body.extend_from_slice(&[0x41, 0]);
    f0_body.push(0x20);
    leb_u32(&mut f0_body, n_spill);
    f0_body.extend_from_slice(&[0x37, 3, 24]); // i64.store offset=24
    // Also exercise dynamic `table.set` with deeply spilled funcref (stored in last local)
    f0_body.push(0xd2);
    leb_u32(&mut f0_body, 0); // ref.func 0
    f0_body.push(0x21);
    leb_u32(&mut f0_body, n_spill + 1);
    // Keep all locals live by summing local 1 + local n_spill + reloaded mem[16] + mem[24]
    // plus `AddScaled` with disp=5000 (`(local_1 + (local_2 << 2)) + 5000`).
    f0_body.push(0x20);
    leb_u32(&mut f0_body, 1);
    f0_body.push(0x20);
    leb_u32(&mut f0_body, 2);
    f0_body.extend_from_slice(&[0x42, 2, 0x86, 0x7c]); // local_1 + (local_2 << 2)
    f0_body.push(0x42);
    leb_i32(&mut f0_body, 5000);
    f0_body.push(0x7c); // + 5000 (disp >= 4096)
    f0_body.push(0x21);
    leb_u32(&mut f0_body, n_spill + 2);
    // Dynamic table.set 0[0] = spilled funcref
    f0_body.extend_from_slice(&[0x41, 0]);
    f0_body.push(0x20);
    leb_u32(&mut f0_body, n_spill + 1);
    f0_body.extend_from_slice(&[0x26, 0]); // table.set 0
    // Final sum touching every spilled local so none are DCE'd and stack frame stays > 34 KiB!
    f0_body.extend_from_slice(&[0x41, 0, 0x29, 3, 16]); // mem[16]
    f0_body.extend_from_slice(&[0x41, 0, 0x29, 3, 24, 0x7c]); // + mem[24]
    f0_body.push(0x20);
    leb_u32(&mut f0_body, n_spill + 2);
    f0_body.push(0x7c);
    for k in 1..=n_spill {
        f0_body.push(0x20);
        leb_u32(&mut f0_body, k);
        f0_body.push(0x7c);
    }

    // 2. SIMD spill-aliasing stress test (>36 live v128 locals so `a`, `b`, `c`, `r` spill to SFP1/SFP2):
    //    exercises `v128.bitselect`, `f32x4.pmin`, `f32x4.pmax`, `f64x2.pmin`, `f64x2.pmax`,
    //    and `i8x16.shuffle` (lanes 16..31 only, so `!uses_a` and `b == SFP2`).
    let n_vec: u32 = 40;
    let mut f1_body = Vec::new();
    // Create 40 distinct live v128 values via an opaque helper `v_id` (func 1).
    for k in 0..n_vec {
        f1_body.push(0x20);
        leb_u32(&mut f1_body, 0);
        f1_body.push(0x41);
        leb_i32(&mut f1_body, (k as i32) - 20);
        f1_body.push(0x6a); // x + k - 20
        f1_body.push(0xb2); // f32.convert_i32_s
        f1_body.extend_from_slice(&[0xfd, 0x13]); // f32x4.splat
        f1_body.push(0x10);
        leb_u32(&mut f1_body, 1); // call v_id(v128) -> v128
        f1_body.push(0x21);
        leb_u32(&mut f1_body, k + 1);
    }
    // Now perform `bitselect`, `f32x4.pmin`, `f32x4.pmax`, `f64x2.pmin`, `f64x2.pmax`,
    // and `i8x16.shuffle` (lanes 16..31 only) across the spilled locals, storing results into more locals.
    // local 41 = v128.bitselect(local 1, local 2, local 3)
    for l in [1u32, 2, 3] {
        f1_body.push(0x20);
        leb_u32(&mut f1_body, l);
    }
    f1_body.extend_from_slice(&[0xfd, 0x52]); // v128.bitselect
    f1_body.push(0x21);
    leb_u32(&mut f1_body, n_vec + 1);
    // local 42 = f32x4.pmin(local 4, local 5)
    f1_body.push(0x20);
    leb_u32(&mut f1_body, 4);
    f1_body.push(0x20);
    leb_u32(&mut f1_body, 5);
    f1_body.extend_from_slice(&[0xfd, 0xea, 0x01]); // f32x4.pmin
    f1_body.push(0x21);
    leb_u32(&mut f1_body, n_vec + 2);
    // local 43 = f32x4.pmax(local 5, local 4)
    f1_body.push(0x20);
    leb_u32(&mut f1_body, 5);
    f1_body.push(0x20);
    leb_u32(&mut f1_body, 4);
    f1_body.extend_from_slice(&[0xfd, 0xeb, 0x01]); // f32x4.pmax
    f1_body.push(0x21);
    leb_u32(&mut f1_body, n_vec + 3);
    // local 44 = f64x2.pmin(local 6, local 7)
    f1_body.push(0x20);
    leb_u32(&mut f1_body, 6);
    f1_body.push(0x20);
    leb_u32(&mut f1_body, 7);
    f1_body.extend_from_slice(&[0xfd, 0xf6, 0x01]); // f64x2.pmin
    f1_body.push(0x21);
    leb_u32(&mut f1_body, n_vec + 4);
    // local 45 = i8x16.shuffle(local 8, local 9, [31,30,...,16])  (!uses_a, b spilled!)
    f1_body.push(0x20);
    leb_u32(&mut f1_body, 8);
    f1_body.push(0x20);
    leb_u32(&mut f1_body, 9);
    f1_body.extend_from_slice(&[0xfd, 0x0d]);
    for lane in (16u8..32).rev() {
        f1_body.push(lane);
    }
    f1_body.push(0x21);
    leb_u32(&mut f1_body, n_vec + 5);
    // XOR-fold ALL 45 vector locals so every one stays live simultaneously across the SIMD ops!
    f1_body.push(0x20);
    leb_u32(&mut f1_body, 1);
    for k in 2..=(n_vec + 5) {
        f1_body.push(0x20);
        leb_u32(&mut f1_body, k);
        f1_body.extend_from_slice(&[0xfd, 0x51]); // v128.xor
    }
    // Extract both i64 lanes and XOR to return an i64 checksum.
    f1_body.push(0x21);
    leb_u32(&mut f1_body, n_vec + 6);
    f1_body.push(0x20);
    leb_u32(&mut f1_body, n_vec + 6);
    f1_body.extend_from_slice(&[0xfd, 0x1d, 0]); // i64x2.extract_lane 0
    f1_body.push(0x20);
    leb_u32(&mut f1_body, n_vec + 6);
    f1_body.extend_from_slice(&[0xfd, 0x1d, 1]); // i64x2.extract_lane 1
    f1_body.push(0x85); // i64.xor

    // Helper func 0: f_id(i64) -> i64 (non-inlinable dummy branch)
    let fid_body = enc_body(
        &[],
        &[
            0x20, 0, 0x41, 0, 0x29, 3, 0,
            0x85, // x ^ mem[0] (mem[0]==0, prevents constant folding)
        ],
    );
    // Helper func 1: v_id(v128) -> v128 (XOR with mem[0..16]==0 so it stays opaque)
    let vid_body = enc_body(&[], &[0x20, 0, 0x41, 0, 0xfd, 0x00, 0, 0, 0xfd, 0x51]);
    // Build length-prefixed code bodies with local declarations.
    let mut f0_raw = Vec::new();
    leb_u32(&mut f0_raw, 3);
    leb_u32(&mut f0_raw, n_spill);
    f0_raw.push(0x7e); // i64
    leb_u32(&mut f0_raw, 1);
    f0_raw.push(0x70); // funcref
    leb_u32(&mut f0_raw, 1);
    f0_raw.push(0x7e); // i64
    f0_raw.extend_from_slice(&f0_body);
    f0_raw.push(0x0b);
    let mut f0_full = Vec::new();
    leb_u32(&mut f0_full, f0_raw.len() as u32);
    f0_full.extend_from_slice(&f0_raw);

    let mut f1_raw = Vec::new();
    leb_u32(&mut f1_raw, 1);
    leb_u32(&mut f1_raw, n_vec + 6);
    f1_raw.push(0x7b); // v128
    f1_raw.extend_from_slice(&f1_body);
    f1_raw.push(0x0b);
    let mut f1_full = Vec::new();
    leb_u32(&mut f1_full, f1_raw.len() as u32);
    f1_full.extend_from_slice(&f1_raw);

    let mut tbl = vec![1, 0x70, 0x00];
    leb_u32(&mut tbl, 4);
    let elem = section(9, &[1, 0x03, 0x00, 1, 0]); // declarative ref.func 0
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7e], &[0x7e]), (&[0x7b], &[0x7b]), (&[0x7f], &[0x7e])]),
        func_sec(&[0, 1, 0, 2]),
        section(4, &tbl),
        section(5, &[1, 0x00, 1]),
        export_sec(&[("large_spill", 0, 2), ("simd_spills", 0, 3)]),
        elem,
        code_sec(&[fid_body, vid_body, f0_full, f1_full]),
    ]);

    // Compute oracle expectations with wtime-runtime.
    let eng = wtime_runtime::Engine::new(wtime_runtime::Config::default()).unwrap();
    let compiled = eng.compile(&wasm).unwrap();
    let mut store = wtime_runtime::Store::new(&eng);
    let inst = wtime_runtime::Linker::new(&eng)
        .instantiate(&mut store, &compiled)
        .unwrap();
    let run_ref =
        |store: &mut wtime_runtime::Store, name: &str, arg: wtime_runtime::Value| -> u64 {
            let wtime_runtime::External::Func(f) = inst.export(store, name).unwrap() else {
                panic!()
            };
            let wtime_runtime::RunOutcome::Returned(vals) = store.invoke(f, &[arg]).unwrap() else {
                panic!()
            };
            match vals[0] {
                wtime_runtime::Value::I64(v) => v as u64,
                other => panic!("unexpected {other:?}"),
            }
        };
    let exp_large = run_ref(&mut store, "large_spill", wtime_runtime::Value::I64(17));
    let exp_simd = run_ref(&mut store, "simd_spills", wtime_runtime::Value::I32(13));

    // Compile to AArch64 and execute on A64Vm.
    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            target: X64Target::BlotCdylib,
            optimize: true,
            ..Default::default()
        },
    )
    .expect("compile aarch64 large_spill + simd_spills");
    let exp: std::collections::HashMap<&str, u64> = img
        .export_vaddrs
        .iter()
        .map(|(k, v)| (k.as_str(), *v))
        .collect();
    let mut vm = A64Vm::new(&img);
    let p0 = vm.alloc_seg(64);
    let p1 = vm.alloc_seg(64);
    let sbuf = vm.alloc_seg(64);

    vm.x[0] = 0;
    vm.x[1] = 0;
    vm.x[2] = 0;
    vm.x[3] = p0;
    vm.run_until_ret(exp["blot_aot_new"], 10_000_000).unwrap();
    let ctx = vm.x[0];
    assert_ne!(ctx, 0);

    vm.write_bytes(sbuf, b"large_spill").unwrap();
    vm.x[0] = ctx;
    vm.x[1] = sbuf;
    vm.x[2] = 11;
    vm.x[3] = 17;
    vm.x[4] = p0;
    vm.x[5] = p1;
    vm.run_until_ret(exp["blot_aot_call_export"], 50_000_000)
        .unwrap();
    assert_eq!(vm.x[0], 0, "large_spill trapped");
    assert_eq!(
        vm.read_u64(p0).unwrap(),
        exp_large,
        "large_spill result mismatch"
    );

    vm.write_bytes(sbuf, b"simd_spills").unwrap();
    vm.x[0] = ctx;
    vm.x[1] = sbuf;
    vm.x[2] = 11;
    vm.x[3] = 13;
    vm.x[4] = p0;
    vm.x[5] = p1;
    vm.run_until_ret(exp["blot_aot_call_export"], 50_000_000)
        .unwrap();
    assert_eq!(vm.x[0], 0, "simd_spills trapped");
    assert_eq!(
        vm.read_u64(p0).unwrap(),
        exp_simd,
        "simd_spills result mismatch"
    );

    vm.x[0] = ctx;
    vm.run_until_ret(exp["blot_aot_drop"], 10_000).unwrap();
}

#[test]
fn a64_hardening_long_export_name_and_blot_new_cleanup_and_inc_cache_symlink() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_u32, section, type_sec, wasm_module,
    };

    // 1. Export name >= 4096 bytes (5000 bytes) must compile without `ldrb_uimm` panic AND run!
    let long_name = "e".repeat(5000);
    let wasm_long = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        export_sec(&[(long_name.as_str(), 0, 0)]),
        code_sec(&[enc_body(&[], &[0x20, 0, 0x41, 7, 0x6a])]),
    ]);
    let img_long = compile_wasm_to_aarch64_for_test(
        &wasm_long,
        &A64CompileOptions {
            target: X64Target::BlotCdylib,
            ..Default::default()
        },
    )
    .expect("5000-byte export name must compile on aarch64");
    let exp_l: std::collections::HashMap<&str, u64> = img_long
        .export_vaddrs
        .iter()
        .map(|(k, v)| (k.as_str(), *v))
        .collect();
    let mut vm = A64Vm::new(&img_long);
    let p0 = vm.alloc_seg(64);
    let p1 = vm.alloc_seg(64);
    let nbuf = vm.alloc_seg(5120);
    vm.write_bytes(nbuf, long_name.as_bytes()).unwrap();
    vm.x[0] = 0;
    vm.x[1] = 0;
    vm.x[2] = 0;
    vm.x[3] = p0;
    vm.run_until_ret(exp_l["blot_aot_new"], 10_000_000).unwrap();
    let ctx = vm.x[0];
    assert_ne!(ctx, 0);
    vm.x[0] = ctx;
    vm.x[1] = nbuf;
    vm.x[2] = long_name.len() as u64;
    vm.x[3] = 35;
    vm.x[4] = p0;
    vm.x[5] = p1;
    vm.run_until_ret(exp_l["blot_aot_call_export"], 10_000_000)
        .unwrap();
    assert_eq!(vm.x[0], 0);
    assert_eq!(vm.read_u64(p0).unwrap(), 42);
    vm.x[0] = ctx;
    vm.run_until_ret(exp_l["blot_aot_drop"], 10_000).unwrap();

    // 2. `blot_aot_new` trapping start fn + extra memory + dyn table must unmap EVERY mmap!
    let mut tbl = vec![1, 0x70, 0x00];
    leb_u32(&mut tbl, 2);
    let wasm_trap_start = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        section(4, &tbl),
        section(5, &[2, 0x00, 1, 0x00, 1]), // mem0 + extra mem1
        section(8, &[0]),                   // start = func 0
        code_sec(&[enc_body(&[], &[0x41, 0, 0xd0, 0x70, 0x26, 0, 0x00])]), // table.set 0; unreachable
    ]);
    let img_tr = compile_wasm_to_aarch64_for_test(
        &wasm_trap_start,
        &A64CompileOptions {
            target: X64Target::BlotCdylib,
            ..Default::default()
        },
    )
    .unwrap();
    let exp_tr: std::collections::HashMap<&str, u64> = img_tr
        .export_vaddrs
        .iter()
        .map(|(k, v)| (k.as_str(), *v))
        .collect();
    let mut vm_tr = A64Vm::new(&img_tr);
    let trap_out = vm_tr.alloc_seg(16);
    vm_tr.x[0] = 0;
    vm_tr.x[1] = 0;
    vm_tr.x[2] = 0;
    vm_tr.x[3] = trap_out;
    vm_tr
        .run_until_ret(exp_tr["blot_aot_new"], 10_000_000)
        .unwrap();
    assert_eq!(vm_tr.x[0], 0, "trapping start must return NULL");
    assert_eq!(
        vm_tr.read_bytes(trap_out, 1).unwrap()[0],
        crate::x64::TRAP_UNREACHABLE
    );
    let mut mapped = vm_tr.mmap_log.clone();
    let mut unmapped = vm_tr.munmap_log.clone();
    mapped.sort_unstable();
    unmapped.sort_unstable();
    assert!(!mapped.is_empty());
    assert_eq!(
        mapped, unmapped,
        "every mmap during failing blot_aot_new must be munmap'd"
    );

    // 3. `blot_aot_new` must check `SYS_MPROTECT` failure (guest stack = 1, mem0 = 2) and clean up!
    let wasm_ok = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        section(5, &[1, 0x00, 1]),
        export_sec(&[("noop", 0, 0)]),
        code_sec(&[enc_body(&[], &[])]),
    ]);
    let img_ok = compile_wasm_to_aarch64_for_test(
        &wasm_ok,
        &A64CompileOptions {
            target: X64Target::BlotCdylib,
            ..Default::default()
        },
    )
    .unwrap();
    let exp_ok: std::collections::HashMap<&str, u64> = img_ok
        .export_vaddrs
        .iter()
        .map(|(k, v)| (k.as_str(), *v))
        .collect();
    for fail_at in [1usize, 2usize] {
        let mut vm_mp = A64Vm::new(&img_ok);
        vm_mp.fail_mprotect_at = Some(fail_at);
        let tr = vm_mp.alloc_seg(16);
        vm_mp.x[0] = 0;
        vm_mp.x[1] = 0;
        vm_mp.x[2] = 0;
        vm_mp.x[3] = tr;
        vm_mp
            .run_until_ret(exp_ok["blot_aot_new"], 10_000_000)
            .unwrap();
        assert_eq!(
            vm_mp.x[0], 0,
            "mprotect failure #{fail_at} must return NULL"
        );
        assert_eq!(
            vm_mp.read_bytes(tr, 1).unwrap()[0],
            crate::x64::TRAP_ALLOC_FAILED
        );
        let mut m = vm_mp.mmap_log.clone();
        let mut u = vm_mp.munmap_log.clone();
        m.sort_unstable();
        u.sort_unstable();
        assert_eq!(
            m, u,
            "mprotect failure #{fail_at} must unmap all prior mappings"
        );
    }

    // 4. `load_a64_inc_cache` rejects symlinks fail-closed.
    #[cfg(unix)]
    {
        let dir =
            std::env::temp_dir().join(format!("wtime-a64-inc-symlink-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("real.bin");
        std::fs::write(&target, vec![0u8; 128]).unwrap();
        let abi = [0x42u8; 32];
        let link = dir.join(format!("{}.bin", crate::sha256::to_hex(&abi)));
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(
            super::inc_cache::load_a64_inc_cache(&dir, &abi, 1, 1, 0).is_none(),
            "load_a64_inc_cache must reject symlink cache files"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn aarch64_regalloc_enforces_liveness_memory_cap_and_filters_cross_block() {
    use crate::x64::ir::{Block, BlockId, Inst, IntBinOp, IrFunc, Op, Term, Ty, Val, ValRange};
    use crate::x64::module::CompileBudget;

    // Build an IrFunc with 1,025 reachable blocks and 32,768 cross-block SSA values:
    // 1025 * (32768 / 64) * 32 B = 16,793,600 B > MAX_LIVENESS_BYTES (16 MiB).
    // `aarch64::regalloc::allocate` must reject this up front before allocating the bitsets.
    const N_VALS: u32 = 32_768;
    const N_BLOCKS: u32 = 1_025;
    let mut val_tys = Vec::with_capacity(N_VALS as usize * 2);
    let mut blocks = Vec::with_capacity(N_BLOCKS as usize);

    // Block 0 defines N_VALS constants and jumps to block 1.
    let mut b0_insts = Vec::with_capacity(N_VALS as usize);
    for i in 0..N_VALS {
        val_tys.push(Ty::I32);
        b0_insts.push(Inst {
            res: Some(Val(i)),
            op: Op::ConstI32(i as i32),
        });
    }
    blocks.push(Block {
        params: Vec::new(),
        insts: b0_insts,
        term: Term::Jump {
            target: BlockId(1),
            args: ValRange::EMPTY,
        },
        is_loop_header: false,
        preds: 0,
    });

    // Empty forwarding chain 1 -> 2 -> ... -> N_BLOCKS - 1.
    for b in 1..(N_BLOCKS - 1) {
        blocks.push(Block {
            params: Vec::new(),
            insts: Vec::new(),
            term: Term::Jump {
                target: BlockId(b + 1),
                args: ValRange::EMPTY,
            },
            is_loop_header: false,
            preds: 1,
        });
    }

    // Final block folds all N_VALS values so every value is cross-block live.
    let mut last_insts = Vec::with_capacity(N_VALS as usize);
    let mut acc = Val(0);
    for i in 1..N_VALS {
        let next = Val(val_tys.len() as u32);
        val_tys.push(Ty::I32);
        last_insts.push(Inst {
            res: Some(next),
            op: Op::I32Bin(IntBinOp::Add, acc, Val(i)),
        });
        acc = next;
    }
    let val_pool = vec![acc];
    blocks.push(Block {
        params: Vec::new(),
        insts: last_insts,
        term: Term::Return {
            vals: ValRange { start: 0, len: 1 },
        },
        is_loop_header: false,
        preds: 1,
    });

    let ir = IrFunc {
        func_index: 0,
        memory64: false,
        context_switching_funcs: None,
        uses_gc: false,
        val_ref_kinds: Vec::new(),
        params: Vec::new(),
        result_tys: vec![Ty::I32],
        val_tys,
        blocks,
        val_pool,
        v128_consts: Vec::new(),
        br_tables: Vec::new(),
        wide_chains: Vec::new(),
        outer_simd_loops: Vec::new(),
        needs_stack_check: false,
        elided_callee_stack_bytes: 0,
        early_pruned: 0,
    };
    let budget = CompileBudget::new(None);
    let err = match super::regalloc::allocate(&ir, Some(&budget)) {
        Ok(_) => panic!("oversized liveness matrix must be rejected"),
        Err(e) => e,
    };
    assert!(
        err.contains("liveness matrix") && err.contains("exceeds cap"),
        "unexpected error: {err}"
    );
}

#[test]
fn aarch64_spectre_branchless_csel_csdb_clamping_and_disasm() {
    let wasm = crate::x64::tests_unit::wasm_module(&[
        crate::x64::tests_unit::type_sec(&[(&[0x7f], &[0x7f])]),
        crate::x64::tests_unit::func_sec(&[0]),
        crate::x64::tests_unit::section(5, &[1, 1, 1, 1]),
        crate::x64::tests_unit::export_sec(&[("run", 0, 0), ("memory", 2, 0)]),
        crate::x64::tests_unit::code_sec(&[crate::x64::tests_unit::enc_body(
            &[],
            &[
                0x20, 0, 0x41, 77, 0x36, 2, 0, // mem[arg] = 77
                0x20, 0, 0x28, 2, 0, // return mem[arg]
            ],
        )]),
    ]);
    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            spectre_mitigations: true,
            ..Default::default()
        },
    )
    .unwrap();
    let csdb_bytes = 0xd503_229fu32.to_le_bytes();
    assert!(
        img.text.windows(4).step_by(4).any(|w| w == csdb_bytes),
        "AArch64 Spectre SLH must emit csdb for linear-memory clamping"
    );
    verify_disasm_aarch64("spectre_slh_csdb", &img.elf);
    let calls = [0, 65532, 65533, 65536].map(|a| ("run", Value::I32(a)));
    assert_aarch64_image_matches_oracle("aarch64 spectre slh", &wasm, &calls, 16, &img);
}

#[test]
fn aarch64_general_counted_loop_autovec_neon_parity_and_overlap_fallback() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, section, type_sec, wasm_module,
    };

    // Exercises VecElemLoop (i32 add, i32 xor scalar, f32 mul, f64 add, i64 sub, AND partial-overlap
    // loop-carried dependency c[i+1] = c[i] + 3 which MUST fall back to scalar!) + VecReduceLoop
    // (i32 dot, i32 sum, i64 sum, i64 xor) on AArch64 NEON + A64Vm vs wtime-runtime oracle.
    let mut b = Vec::new();
    // Init i32 a[0..n]@0, b[0..n]@4096, and i64 x[0..n]@16384, y[0..n]@24576
    b.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1,
        // a[i] = i*3 + 1 at 0 + (i<<2)
        0x20, 1, 0x41, 2, 0x74, 0x20, 1, 0x41, 3, 0x6c, 0x41, 1, 0x6a, 0x36, 2, 0,
        // b[i] = i*5 + 2 at 4096 (0x80 0x20) + (i<<2)
        0x20, 1, 0x41, 2, 0x74, 0x20, 1, 0x41, 5, 0x6c, 0x41, 2, 0x6a, 0x36, 2, 0x80, 0x20,
        // x[i] (i64) at 16384 (0x80 0x80 0x01) + (i<<3)
        0x20, 1, 0x41, 3, 0x74, 0x20, 1, 0xad, 0x42, 7, 0x7e, 0x42, 11, 0x7c, 0x37, 3, 0x80, 0x80,
        0x01, // y[i] (i64) at 24576 (0x80 0xc0 0x01) + (i<<3)
        0x20, 1, 0x41, 3, 0x74, 0x20, 1, 0xad, 0x42, 13, 0x7e, 0x42, 17, 0x7c, 0x37, 3, 0x80, 0xc0,
        0x01, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // 1. c[i]@8192 = a[i]@0 + b[i]@4096 (VecElemLoop I32Add)
    b.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 1, 0x41,
        2, 0x74, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x20,
        0x6a, 0x36, 2, 0x80, 0x40, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // 2. Partial overlap (MUST fall back to scalar!): c[i+1] = c[i] + 3 (dst_off=8196, src_off=8192)
    b.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 1, 0x41,
        2, 0x74, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x40, 0x41, 3, 0x6a, 0x36, 2, 0x84, 0x40,
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // 3. z[i]@32768 (0x80 0x80 0x02) = x[i]@16384 - y[i]@24576 (VecElemLoop I64Sub)
    b.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 1, 0x41,
        3, 0x74, 0x20, 1, 0x41, 3, 0x74, 0x29, 3, 0x80, 0x80, 0x01, 0x20, 1, 0x41, 3, 0x74, 0x29,
        3, 0x80, 0xc0, 0x01, 0x7d, 0x37, 3, 0x80, 0x80, 0x02, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1,
        0x0c, 0, 0x0b, 0x0b,
    ]);
    // 4. dot32 = sum(c[i] * b[i]) (VecReduceLoop I32Dot)
    b.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x41, 0, 0x21, 2, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 2, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x40, 0x20, 1, 0x41, 2, 0x74, 0x28, 2,
        0x80, 0x20, 0x6c, 0x6a, 0x21, 2, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // 5. sum64 = sum(z[i]) (VecReduceLoop I64Sum, local 3 is i64)
    b.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x42, 0, 0x21, 3, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 3, 0x20, 1, 0x41, 3, 0x74, 0x29, 3, 0x80, 0x80, 0x02, 0x7c, 0x21, 3, 0x20, 1,
        0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // return dot32 ^ i32.wrap_i64(sum64)
    b.extend_from_slice(&[0x20, 2, 0x20, 3, 0xa7, 0x73]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[("run", 0, 0), ("memory", 2, 0)]),
        code_sec(&[enc_body(&[(2, 0x7f), (1, 0x7e)], &b)]),
    ]);

    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            optimize: true,
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("aarch64_vec_autovec", &img.elf);
    let calls = [0, 1, 3, 4, 7, 17, 35].map(|n| ("run", Value::I32(n)));
    assert_aarch64_image_matches_oracle("aarch64 autovec", &wasm, &calls, 16, &img);
}

#[test]
fn aarch64_pgo_gen_and_use_speculative_devirt_parity() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, section, type_sec, wasm_module,
    };

    let f0 = vec![0x20, 0, 0x41, 13, 0x6c, 0x41, 7, 0x6a];
    let f1 = vec![0x20, 0, 0x41, 3, 0x6c, 0x41, 5, 0x6a];
    let mut f2 = vec![
        0x41, 1, 0x21, 1, 0x41, 0, 0x21, 2, 0x02, 0x40, 0x03, 0x40, 0x20, 2, 0x41,
    ];
    leb_i32(&mut f2, 100);
    f2.extend_from_slice(&[
        0x4f, 0x0d, 1, 0x20, 1, 0x20, 0, 0x11, 0, 0, 0x21, 1, 0x20, 2, 0x41, 1, 0x6a, 0x21, 2,
        0x0c, 0, 0x0b, 0x0b, 0x20, 1,
    ]);
    let tbl = vec![1, 0x70, 0x00, 3];
    let elem = vec![1, 0x00, 0x41, 0, 0x0b, 2, 0, 1];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0]),
        section(4, &tbl),
        export_sec(&[("run", 0, 2)]),
        section(9, &elem),
        code_sec(&[
            enc_body(&[], &f0),
            enc_body(&[], &f1),
            enc_body(&[(2, 0x7f)], &f2),
        ]),
    ]);

    // 1. `--pgo-gen` compiles cleanly & disassembles cleanly on AArch64.
    let gen_img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            pgo_gen_path: Some(std::path::PathBuf::from("/tmp/a64-test.wtpgo1")),
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("aarch64_pgo_gen", &gen_img.elf);

    // 2. `--pgo-use` devirtualizes slot 1 (`f1`), reorders `.text`, disassembles cleanly,
    //    and matches the `wtime-runtime` oracle across hot slot 1, cold slot 0, null slot 2, and OOB slot 7!
    let raw_prof = crate::pgo::PgoProfile {
        n_defs: 3,
        n_ci_sites: 1,
        module_hash_lo: crate::pgo::module_hash_lo(&wasm),
        func_counts: vec![0, 500, 5],
        ci_sites: vec![crate::pgo::CiSiteProfile {
            total_hits: 500,
            top_hits: 500,
            top_target: 1,
        }],
        total_func_calls: 0,
        hot_threshold: 0,
        digest: [0; 32],
    }
    .to_bytes();
    let prof = crate::pgo::PgoProfile::parse(&raw_prof).unwrap();
    let use_img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            pgo_use: Some(prof),
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("aarch64_pgo_use", &use_img.elf);
    let calls = [1, 0, 2, 7].map(|s| ("run", Value::I32(s)));
    assert_aarch64_image_matches_oracle("aarch64 pgo_use", &wasm, &calls, 0, &use_img);
}

#[test]
fn aarch64_audit_spectre_dropped_load_preserves_oob_trap() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_u32, section, type_sec, wasm_module,
    };
    // Regression: Pass 2 coalesces `(i32.load offset=0 p); drop(i32.load offset=100000 p)` into
    // `Op::BoundsCheck { for_bulk: false, end_off: 100004 }` and Pass 3 DCE deletes the dead load.
    // Under `--spectre-mitigations`, AArch64 MUST still emit the OOB trap check (without barriers)!
    let mut f_oob = vec![0x20, 0, 0x28, 0x02, 0x00, 0x20, 0, 0x28, 0x02];
    leb_u32(&mut f_oob, 100_000);
    f_oob.push(0x1a); // drop

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &[1, 0x00, 1]), // 1 page (65,536 B)
        export_sec(&[("oob", 0, 0)]),
        code_sec(&[enc_body(&[], &f_oob)]),
    ]);

    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            spectre_mitigations: true,
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("aarch64_spectre_dropped_load_oob", &img.elf);
    assert_aarch64_image_matches_oracle(
        "aarch64 spectre dropped load oob",
        &wasm,
        &[("oob", Value::I32(0))],
        0,
        &img,
    );
}

#[test]
fn aarch64_cdylib_guard_pages_oob_grow_zero_mem_dead_load_and_chaining() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, leb_u32, section, type_sec, wasm_module,
    };

    // 1. Module with 1..3 pages, pinned mut global g0 = 10, SIMD D8..D15 clobber before OOB,
    //    dead coalesced OOB load, `memory.grow`, and `load_max_off`.
    let f_load32 = vec![0x20, 0, 0x28, 0x02, 0x00];
    let mut f_load_max = vec![0x20, 0, 0x28, 0x02];
    leb_u32(&mut f_load_max, u32::MAX);
    let mut f_store32 = vec![0x20, 0, 0x41];
    leb_i32(&mut f_store32, 0x1234_5678);
    f_store32.extend_from_slice(&[0x36, 0x02, 0x00, 0x41, 1]);
    let mut f_dead_oob = vec![0x20, 0, 0x28, 0x02, 0x00, 0x20, 0, 0x28, 0x02];
    leb_u32(&mut f_dead_oob, 100_000);
    f_dead_oob.push(0x1a);
    let f_grow = vec![0x20, 0, 0x40, 0x00];
    // Mutate pinned global g0 = 999 and saturate 10 live f64 locals (forcing V8..V15 use) before OOB!
    let mut f_simd_oob = vec![0x41];
    leb_i32(&mut f_simd_oob, 999);
    f_simd_oob.extend_from_slice(&[0x24, 0]);
    for k in 0u8..10 {
        f_simd_oob.push(0x44);
        f_simd_oob.extend_from_slice(&((k as f64) + 1.5).to_bits().to_le_bytes());
        f_simd_oob.extend_from_slice(&[0x21, k + 1]);
    }
    f_simd_oob.extend_from_slice(&[0x20, 0, 0x28, 0x02, 0x00]); // OOB load!
    // Use the f64 locals after the load so they stay live across the faulting load (allocated to V8..V15)!
    f_simd_oob.extend_from_slice(&[0x20, 1]);
    for k in 1u8..10 {
        f_simd_oob.extend_from_slice(&[0x20, k + 1, 0xa0]); // f64.add
    }
    f_simd_oob.extend_from_slice(&[0xaa, 0x6a]); // i32.trunc_f64_s + load result

    let glob_sec = vec![1, 0x7f, 1, 0x41, 10, 0x0b];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 0, 0, 0]),
        section(5, &[1, 0x01, 1, 3]), // min 1, max 3
        section(6, &glob_sec),
        export_sec(&[
            ("load32", 0, 0),
            ("load_max_off", 0, 1),
            ("store32", 0, 2),
            ("dead_oob", 0, 3),
            ("grow", 0, 4),
            ("simd_oob", 0, 5),
            ("g0", 3, 0),
        ]),
        code_sec(&[
            enc_body(&[], &f_load32),
            enc_body(&[], &f_load_max),
            enc_body(&[], &f_store32),
            enc_body(&[], &f_dead_oob),
            enc_body(&[], &f_grow),
            enc_body(&[(10, 0x7c)], &f_simd_oob),
        ]),
    ]);

    let img_def = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            guard_pages: false,
            ..Default::default()
        },
    )
    .unwrap();
    let img_gp = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            guard_pages: true,
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("aarch64_cdylib_guard_pages", &img_gp.elf);

    // Check DT_FLAGS_1 = DF_1_NODELETE presence only when `--guard-pages` is enabled.
    let has_nodelete = |elf: &[u8]| -> bool {
        let e_phoff = u64::from_le_bytes(elf[32..40].try_into().unwrap()) as usize;
        let e_phentsize = u16::from_le_bytes(elf[54..56].try_into().unwrap()) as usize;
        let e_phnum = u16::from_le_bytes(elf[56..58].try_into().unwrap()) as usize;
        for i in 0..e_phnum {
            let off = e_phoff + i * e_phentsize;
            let p_type = u32::from_le_bytes(elf[off..off + 4].try_into().unwrap());
            if p_type == 2 {
                let d_off = u64::from_le_bytes(elf[off + 8..off + 16].try_into().unwrap()) as usize;
                let d_sz = u64::from_le_bytes(elf[off + 32..off + 40].try_into().unwrap()) as usize;
                let mut cur = d_off;
                while cur + 16 <= d_off + d_sz {
                    let tag = u64::from_le_bytes(elf[cur..cur + 8].try_into().unwrap());
                    let val = u64::from_le_bytes(elf[cur + 8..cur + 16].try_into().unwrap());
                    if tag == 0 {
                        break;
                    }
                    if tag == 0x6fff_fffb && (val & 0x8) != 0 {
                        return true;
                    }
                    cur += 16;
                }
            }
        }
        false
    };
    assert!(!has_nodelete(&img_def.elf));
    assert!(has_nodelete(&img_gp.elf));

    // Execute in A64Vm with a pre-installed host handler sentinel to verify oldact capture & recovery!
    let mut vm = A64Vm::new(&img_gp);
    let mock_host_handler: u64 = 0x7777_8888_1234_5678;
    vm.sigsegv_action[0..8].copy_from_slice(&mock_host_handler.to_le_bytes());
    vm.sigsegv_handler = Some(mock_host_handler);
    let exp: std::collections::HashMap<&str, u64> = img_gp
        .export_vaddrs
        .iter()
        .map(|(n, a)| (n.as_str(), *a))
        .collect();
    let scratch = vm.alloc_seg(4096);
    let trap_ptr = scratch;
    let res_ptr = scratch + 16;
    let name_buf = scratch + 64;

    // blot_aot_new(0, 0, 0, trap_ptr)
    vm.x[0] = 0;
    vm.x[1] = 0;
    vm.x[2] = 0;
    vm.x[3] = trap_ptr;
    vm.run_until_ret(exp["blot_aot_new"], 200_000).unwrap();
    let ctx = vm.x[0];
    assert_ne!(ctx, 0, "aarch64 guard-pages blot_aot_new must succeed");
    assert_ne!(
        vm.sigsegv_handler,
        Some(mock_host_handler),
        "blot_aot_new must install its SIGSEGV handler"
    );
    // Verify GuardState saved `mock_host_handler` at `guard_state_vaddr + 8` and state == 2!
    let gs_seg = vm
        .segs
        .iter()
        .find(|(va, len, _)| *va > img_gp.text_vaddr && *len >= 176)
        .expect("RW PT_LOAD 2 GuardState segment mapped");
    let gs_state = u64::from_le_bytes(gs_seg.2[112..120].try_into().unwrap());
    let gs_prev = u64::from_le_bytes(gs_seg.2[120..128].try_into().unwrap());
    assert_eq!(gs_state, 2, "GuardState.install_state must be 2");
    assert_eq!(
        gs_prev, mock_host_handler,
        "GuardState.prev_sa.sa_handler must capture prior host handler"
    );

    let call = |vm: &mut A64Vm, name: &str, arg: u64| -> (u32, u64, u8) {
        vm.write_bytes(name_buf, name.as_bytes()).unwrap();
        vm.write_bytes(res_ptr, &0xdead_beef_cafe_babeu64.to_le_bytes())
            .unwrap();
        vm.write_bytes(trap_ptr, &[0u8]).unwrap();
        vm.x[0] = ctx;
        vm.x[1] = name_buf;
        vm.x[2] = name.len() as u64;
        vm.x[3] = arg;
        vm.x[4] = res_ptr;
        vm.x[5] = trap_ptr;
        vm.run_until_ret(exp["blot_aot_call_export"], 500_000)
            .unwrap();
        let rc = vm.x[0] as u32;
        let res = vm.read_u64(res_ptr).unwrap();
        let tr = vm.read_bytes(trap_ptr, 1).unwrap()[0];
        (rc, res, tr)
    };

    // In-bounds store & load
    assert_eq!(call(&mut vm, "store32", 0), (0, 1, 0));
    assert_eq!(call(&mut vm, "load32", 0), (0, 0x1234_5678, 0));

    // Guard-page OOB at 65536, u32::MAX, load_max_off(u32::MAX), dead_oob(0) -> TRAP_OOB (2)!
    assert_eq!(call(&mut vm, "load32", 65536).2, 2);
    assert_eq!(call(&mut vm, "load32", u64::from(u32::MAX)).2, 2);
    assert_eq!(call(&mut vm, "load_max_off", u64::from(u32::MAX)).2, 2);
    assert_eq!(call(&mut vm, "dead_oob", 0).2, 2);

    // Seed AAPCS64 callee-saved D8..D15 sentinels and verify guard-page OOB preserves EVERY bit + syncs pinned global!
    let mut d_sentinels = [[0u8; 16]; 8];
    for (i, slot) in d_sentinels.iter_mut().enumerate() {
        let pat = 0x1122_3344_5566_7700u64 + (i as u64);
        slot[0..8].copy_from_slice(&pat.to_le_bytes());
        vm.v[8 + i] = *slot;
    }
    let (rc, _, tr) = call(&mut vm, "simd_oob", 65536);
    assert_eq!((rc, tr), (1, 2), "simd_oob(65536) must trap TRAP_OOB");
    for (i, sentinel) in d_sentinels.iter().enumerate() {
        assert_eq!(
            vm.v[8 + i][0..8],
            sentinel[0..8],
            "AAPCS64 callee-saved D{} clobbered across guard-page OOB unwind!",
            8 + i
        );
    }
    // Check pinned global g0 synced to 999!
    vm.write_bytes(name_buf, b"g0").unwrap();
    vm.x[0] = ctx;
    vm.x[1] = name_buf;
    vm.x[2] = 2;
    vm.x[3] = res_ptr;
    vm.x[4] = trap_ptr;
    vm.run_until_ret(exp["blot_aot_get_global"], 100_000)
        .unwrap();
    assert_eq!(vm.x[0] as u32, 0);
    assert_eq!(vm.read_u64(res_ptr).unwrap(), 999);

    // memory.grow(1) -> 65536 succeeds, 131072 traps!
    assert_eq!(call(&mut vm, "grow", 1), (0, 1, 0));
    assert_eq!(call(&mut vm, "store32", 65536), (0, 1, 0));
    assert_eq!(call(&mut vm, "load32", 65536), (0, 0x1234_5678, 0));
    assert_eq!(call(&mut vm, "load32", 131072).2, 2);

    // blot_aot_drop
    vm.x[0] = ctx;
    vm.run_until_ret(exp["blot_aot_drop"], 200_000).unwrap();

    // 2. `(memory 0 0)` with `--guard-pages` on AArch64!
    let wasm_zero = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &[1, 0x01, 0, 0]),
        export_sec(&[("z_load", 0, 0)]),
        code_sec(&[enc_body(&[], &[0x20, 0, 0x28, 0x02, 0x00])]),
    ]);
    let img_z = compile_wasm_to_aarch64_for_test(
        &wasm_zero,
        &A64CompileOptions {
            guard_pages: true,
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("aarch64_cdylib_guard_pages_zero_mem", &img_z.elf);
    let mut vmz = A64Vm::new(&img_z);
    let expz: std::collections::HashMap<&str, u64> = img_z
        .export_vaddrs
        .iter()
        .map(|(n, a)| (n.as_str(), *a))
        .collect();
    let sz = vmz.alloc_seg(4096);
    vmz.x[0] = 0;
    vmz.x[1] = 0;
    vmz.x[2] = 0;
    vmz.x[3] = sz;
    vmz.run_until_ret(expz["blot_aot_new"], 200_000).unwrap();
    let ctxz = vmz.x[0];
    assert_ne!(ctxz, 0);
    vmz.write_bytes(sz + 64, b"z_load").unwrap();
    vmz.x[0] = ctxz;
    vmz.x[1] = sz + 64;
    vmz.x[2] = 6;
    vmz.x[3] = 0;
    vmz.x[4] = sz + 16;
    vmz.x[5] = sz;
    vmz.run_until_ret(expz["blot_aot_call_export"], 200_000)
        .unwrap();
    assert_eq!(vmz.x[0] as u32, 1);
    assert_eq!(vmz.read_bytes(sz, 1).unwrap()[0], 2);
}

#[test]
fn aarch64_final_stretch_outer_simd_pmovzxbd_and_sift_down_parity() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_u32, section, type_sec, wasm_module,
    };

    let enc_f32 = |buf: &mut Vec<u8>, v: f32| {
        buf.push(0x43);
        buf.extend_from_slice(&v.to_bits().to_le_bytes());
    };
    let enc_simd_op = |buf: &mut Vec<u8>, op: u32| {
        buf.push(0xfd);
        leb_u32(buf, op);
    };

    // f0(mode: i32) -> i32: Op::SimdOuterLoop with NaN / +Inf / -0.0 and trip counts 0, 1, 3, 4, 5, 17!
    let mut b0 = Vec::new();
    b0.extend_from_slice(&[0x20, 0, 0x41, 0x7f, 0x46, 0x04, 0x40]); // arg == -1 -> NaN, end=9
    enc_f32(&mut b0, f32::NAN);
    b0.extend_from_slice(&[0x21, 5, 0x41, 9, 0x21, 1, 0x05]);
    b0.extend_from_slice(&[0x20, 0, 0x41, 0x7e, 0x46, 0x04, 0x40]); // arg == -2 -> +Inf, end=9
    enc_f32(&mut b0, f32::INFINITY);
    b0.extend_from_slice(&[0x21, 5, 0x41, 9, 0x21, 1, 0x05]);
    enc_f32(&mut b0, 0.05f32);
    b0.extend_from_slice(&[0x21, 5, 0x20, 0, 0x21, 1, 0x0b, 0x0b]);
    b0.extend_from_slice(&[
        0x41, 0, 0x21, 3, 0x20, 1, 0x45, 0x04, 0x40, 0x41, 0, 0x0f, 0x0b,
    ]);
    b0.extend_from_slice(&[0x41, 0, 0x21, 2, 0x03, 0x40]); // outer loop
    b0.extend_from_slice(&[0x20, 2, 0xb3]);
    enc_f32(&mut b0, 0.1f32);
    b0.push(0x94);
    enc_f32(&mut b0, -1.5f32);
    b0.extend_from_slice(&[0x92, 0x20, 5, 0x92, 0x21, 6]); // x0
    b0.extend_from_slice(&[0x41, 0, 0x21, 4, 0x20, 6, 0x21, 7]);
    b0.extend_from_slice(&[0x02, 0x7f, 0x03, 0x40, 0x20, 7]);
    enc_f32(&mut b0, 4.0);
    b0.extend_from_slice(&[0x5e, 0x04, 0x40, 0x20, 4, 0x0c, 2, 0x0b]); // if x > 4.0 break(it)
    b0.extend_from_slice(&[
        0x20, 7, 0x20, 7, 0x94, 0x20, 6, 0x92, 0x21, 7, 0x20, 4, 0x41, 1, 0x6a, 0x22, 4, 0x41, 16,
        0x47, 0x0d, 0, 0x0b, 0x41, 16, 0x0b, 0x20, 3, 0x6a, 0x21, 3, 0x20, 2, 0x41, 1, 0x6a, 0x22,
        2, 0x20, 1, 0x47, 0x0d, 0, 0x0b, 0x20, 3,
    ]);

    // f1(x: i32) -> i32: exercises `V128_UN_I32X4_EXTEND_LOW_I8X16_U` on AArch64 NEON (`2× uxtl`).
    let mut b1 = Vec::new();
    b1.extend_from_slice(&[0x41, 0, 0x20, 0, 0x36, 2, 0, 0x41, 0]);
    enc_simd_op(&mut b1, 0);
    b1.extend_from_slice(&[2, 0]);
    enc_simd_op(&mut b1, 137);
    enc_simd_op(&mut b1, 169);
    b1.extend_from_slice(&[0x21, 1, 0x20, 1]);
    enc_simd_op(&mut b1, 27);
    b1.push(0);
    for lane in 1u8..4 {
        b1.extend_from_slice(&[0x20, 1]);
        enc_simd_op(&mut b1, 27);
        b1.push(lane);
        b1.push(0x6a);
    }

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[("outer_simd", 0, 0), ("zxbd", 0, 1), ("memory", 2, 0)]),
        code_sec(&[
            enc_body(&[(4, 0x7f), (3, 0x7d)], &b0),
            enc_body(&[(1, 0x7b)], &b1),
        ]),
    ]);
    // Verify Stage 2 IR actually emits `Op::SimdOuterLoop` on f0 and `V128_UN_I32X4_EXTEND_LOW_I8X16_U` on f1.
    let val = wtime_validate::validate(
        &wasm,
        &crate::x64::module::x64_validate_features(),
        &crate::x64::module::x64_validate_limits(),
    )
    .unwrap();
    let module = crate::x64::module::admit_x64_module(val.decoded()).unwrap();
    let mut irs: Vec<_> = (0..2)
        .map(|bi| crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    let eff = crate::x64::opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        crate::x64::opt::optimize_func_stage2(ir, &module, &eff, None).unwrap();
        crate::x64::verify::verify_ir(ir, &module).unwrap();
    }
    assert!(
        irs[0]
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(i.op, crate::x64::ir::Op::SimdOuterLoop { .. })),
        "AArch64 f0 must emit Op::SimdOuterLoop"
    );
    assert!(
        irs[1]
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(
                i.op,
                crate::x64::ir::Op::V128Un {
                    op: crate::x64::ir::V128_UN_I32X4_EXTEND_LOW_I8X16_U,
                    ..
                }
            )),
        "AArch64 f1 must emit V128_UN_I32X4_EXTEND_LOW_I8X16_U"
    );
    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            optimize: true,
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("aarch64_final_stretch", &img.elf);
    let calls = [
        ("outer_simd", Value::I32(0)),
        ("outer_simd", Value::I32(1)),
        ("outer_simd", Value::I32(3)),
        ("outer_simd", Value::I32(4)),
        ("outer_simd", Value::I32(5)),
        ("outer_simd", Value::I32(17)),
        ("outer_simd", Value::I32(-1)),
        ("outer_simd", Value::I32(-2)),
        ("zxbd", Value::I32(0x80ff_017fu32 as i32)),
        ("zxbd", Value::I32(0x1234_5678)),
    ];
    assert_aarch64_image_matches_oracle("aarch64 final stretch", &wasm, &calls, 16, &img);
}

fn verify_store_elf_and_desc(
    label: &str,
    img: &A64CompiledImage,
) -> (
    crate::x64::store_rt::StoreModuleMeta,
    u32,
    u64,
    u64,
    u64,
    u64,
) {
    // 1. Validate ELF64 EM_AARCH64 (183) ET_DYN (3) header.
    assert!(img.elf.len() >= 64, "{label}: ELF truncated");
    assert_eq!(&img.elf[0..4], b"\x7fELF", "{label}: bad ELF magic");
    assert_eq!(img.elf[4], 2, "{label}: expected ELFCLASS64");
    assert_eq!(img.elf[5], 1, "{label}: expected little-endian ELF");
    let e_type = u16::from_le_bytes(img.elf[16..18].try_into().unwrap());
    let e_machine = u16::from_le_bytes(img.elf[18..20].try_into().unwrap());
    assert_eq!(e_type, 3, "{label}: expected ET_DYN");
    assert_eq!(e_machine, 183, "{label}: expected EM_AARCH64");

    // 2. Verify every instruction disassembles cleanly with llvm-objdump.
    verify_disasm_aarch64(label, &img.elf);

    // 3. Execute `wt_store_get_desc` inside A64Vm and validate all 13 StoreModuleDesc fields!
    assert_eq!(img.export_vaddrs.len(), 1);
    assert_eq!(img.export_vaddrs[0].0, "wt_store_get_desc");
    let get_desc_va = img.export_vaddrs[0].1;

    let mut vm = A64Vm::new(img);
    let desc_ptr = vm.alloc_seg(96);
    vm.x[0] = desc_ptr;
    vm.run_until_ret(get_desc_va, 10_000)
        .unwrap_or_else(|e| panic!("{label}: wt_store_get_desc failed in A64Vm: {e}"));

    let abi_version = vm.read_u32(desc_ptr).unwrap();
    let flags = vm.read_u32(desc_ptr + 4).unwrap();
    let ctx_total_bytes = vm.read_u64(desc_ptr + 8).unwrap();
    let code_start = vm.read_u64(desc_ptr + 16).unwrap();
    let code_end = vm.read_u64(desc_ptr + 24).unwrap();
    let safepoint_hdr = vm.read_u64(desc_ptr + 32).unwrap();
    let rodata_base = vm.read_u64(desc_ptr + 40).unwrap();
    let meta_ptr = vm.read_u64(desc_ptr + 48).unwrap();
    let meta_len = vm.read_u64(desc_ptr + 56).unwrap();
    let init_fn = vm.read_u64(desc_ptr + 64).unwrap();
    let def_fn_tbl = vm.read_u64(desc_ptr + 72).unwrap();
    let host_tramp_tbl = vm.read_u64(desc_ptr + 80).unwrap();
    let export_tramp_tbl = vm.read_u64(desc_ptr + 88).unwrap();

    let expected_abi = if (flags & 1) != 0 {
        crate::x64::store_rt::STORE_ABI_VERSION
            | crate::x64::store_rt::STORE_HEADER_TABLE_BIT
            | crate::x64::store_rt::STORE_CALLEE_SAFEPOINT_BIT
    } else {
        crate::x64::store_rt::STORE_ABI_VERSION
    };
    assert_eq!(abi_version, expected_abi);
    assert_eq!(rodata_base, img.rodata_vaddr);
    assert!(code_start >= img.text_vaddr && code_start <= code_end);
    assert_eq!(code_end, img.text_vaddr + img.text.len() as u64);
    assert!(init_fn >= img.text_vaddr && init_fn < code_end);
    assert_eq!(init_fn & 15, 0, "{label}: init_instance_fn 16B aligned");

    let meta_bytes = vm.read_bytes(meta_ptr, meta_len as usize).unwrap();
    let meta = crate::x64::store_rt::decode_store_metadata(meta_bytes)
        .unwrap_or_else(|e| panic!("{label}: decode_store_metadata failed: {e}"));
    assert_eq!(meta.abi_version, crate::x64::store_rt::STORE_ABI_VERSION);
    assert_eq!(meta.ctx_total_bytes, ctx_total_bytes);

    // Verify all rel32 table entries resolve inside `.text` on 16-byte boundaries.
    for i in 0..meta.n_defs as u64 {
        let rel = vm.read_u32(def_fn_tbl + i * 4).unwrap() as i32;
        let target = (def_fn_tbl as i64 + i64::from(rel)) as u64;
        assert!(
            target >= code_start && target < code_end && (target & 15) == 0,
            "{label}: bad def_fn[{i}] target 0x{target:x}"
        );
    }
    for i in 0..meta.host_tramp_sigs.len() as u64 {
        let rel = vm.read_u32(host_tramp_tbl + i * 4).unwrap() as i32;
        let target = (host_tramp_tbl as i64 + i64::from(rel)) as u64;
        assert!(
            target >= img.text_vaddr && target < code_start && (target & 15) == 0,
            "{label}: bad host_tramp[{i}] target 0x{target:x}"
        );
    }
    for i in 0..meta.export_tramp_sigs.len() as u64 {
        let rel = vm.read_u32(export_tramp_tbl + i * 4).unwrap() as i32;
        let target = (export_tramp_tbl as i64 + i64::from(rel)) as u64;
        assert!(
            target >= img.text_vaddr && target < code_start && (target & 15) == 0,
            "{label}: bad export_tramp[{i}] target 0x{target:x}"
        );
    }

    (meta, flags, code_start, code_end, safepoint_hdr, init_fn)
}

#[test]
fn aarch64_trap_blocks_share_direct_branch_targets() {
    use crate::x64::ir::{
        Block, BlockId, BrTableData, CmpBranchKind, CmpOp, Inst, Op, Term, Val, ValRange,
        lower_wasm_to_ir_unopt,
    };
    use crate::x64::tests_unit::{code_sec, enc_body, func_sec, type_sec, wasm_module};
    use crate::x64::{
        CtxLayout, TRAP_DIV_ZERO, TRAP_INDIRECT_CALL, TRAP_OOB, TRAP_UNSUPPORTED_ISA,
    };

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f, 0x7f], &[])]),
        func_sec(&[0]),
        code_sec(&[enc_body(&[], &[])]),
    ]);
    let validated =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = crate::x64::module::admit_x64_module(validated.decoded()).unwrap();
    let layout = CtxLayout::compute(&module, Vec::new()).unwrap();
    let mut ir = lower_wasm_to_ir_unopt(validated.decoded(), &module, 0).unwrap();
    let empty = ValRange::EMPTY;
    let edge = |target| (BlockId(target), empty);
    let block = |insts, term, preds| Block {
        params: Vec::new(),
        insts,
        term,
        is_loop_header: false,
        preds,
    };
    let traps = [
        TRAP_INDIRECT_CALL,
        TRAP_DIV_ZERO,
        TRAP_OOB,
        TRAP_INDIRECT_CALL,
        TRAP_DIV_ZERO,
        TRAP_OOB,
        TRAP_UNSUPPORTED_ISA,
    ];
    ir.blocks = vec![
        block(
            vec![],
            Term::CmpBranch {
                kind: CmpBranchKind::I32Imm(CmpOp::Eq, 7),
                a: Val(0),
                b: Val(0),
                then_bb: BlockId(4),
                then_args: empty,
                else_bb: BlockId(1),
                else_args: empty,
            },
            0,
        ),
        block(
            vec![],
            Term::BranchIf {
                cond: Val(1),
                then_bb: BlockId(3),
                then_args: empty,
                else_bb: BlockId(2),
                else_args: empty,
            },
            1,
        ),
        block(
            vec![],
            Term::Jump {
                target: BlockId(5),
                args: empty,
            },
            1,
        ),
        block(
            vec![],
            Term::BrTable {
                idx: Val(0),
                table_idx: 0,
            },
            1,
        ),
    ];
    ir.blocks[0].params.clone_from(&ir.params);
    ir.blocks.extend(traps.iter().enumerate().map(|(i, &code)| {
        block(
            vec![Inst {
                res: None,
                op: Op::Trap(code),
            }],
            Term::Unreachable,
            if i < 2 { 2 } else { 1 },
        )
    }));
    ir.br_tables = vec![BrTableData {
        targets: (4..10).map(edge).collect(),
        default: edge(10),
        unique_edges: (4..=10).map(edge).collect(),
    }];
    crate::x64::verify::verify_ir(&ir, &module).unwrap();
    let alloc = super::regalloc::allocate(&ir, None).unwrap();
    let mut asm = super::lower::lower_ir_to_aarch64(&ir, &alloc, &layout, &module).unwrap();

    let mov_trap = |code| 0x5280_0010 | (u32::from(code) << 5); // mov w16, #code
    eprintln!("trap fixture function .text: {} bytes", asm.code.len());
    for code in [
        TRAP_INDIRECT_CALL,
        TRAP_DIV_ZERO,
        TRAP_OOB,
        TRAP_UNSUPPORTED_ISA,
    ] {
        assert_eq!(
            asm.code
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|&&w| u32::from_le_bytes(w) == mov_trap(code))
                .count(),
            1,
            "expected one stub for trap {code}",
        );
    }

    assert!(asm.code.len() <= 84, "trap dispatch grew beyond 84 bytes");

    let text_vaddr = 0x10000;
    let rodata_vaddr = 0x20000;
    asm.patch_jump_tables(text_vaddr, rodata_vaddr).unwrap();
    let jt_off = asm.jump_tables[0].rodata_off;
    let jt_vaddr = rodata_vaddr + u64::from(jt_off);
    for (i, &code) in traps[..6].iter().enumerate() {
        let off = jt_off as usize + i * 4;
        let rel = i32::from_le_bytes(asm.local_rodata[off..off + 4].try_into().unwrap());
        let target = (jt_vaddr.wrapping_add_signed(i64::from(rel)) - text_vaddr) as usize;
        assert_eq!(
            u32::from_le_bytes(asm.code[target..target + 4].try_into().unwrap()),
            mov_trap(code)
        );
    }
    super::asm::patch_a64_relocs(
        &mut asm.code,
        text_vaddr,
        0,
        &asm.relocs,
        |target| match target {
            super::asm::A64RelocTarget::LocalRodata(off) => Ok(rodata_vaddr + u64::from(off)),
            _ => panic!("unexpected relocation {target:?}"),
        },
    )
    .unwrap();
    let mut vm = A64Vm::new(&A64CompiledImage {
        elf: Vec::new(),
        text_vaddr,
        text: asm.code,
        rodata_vaddr,
        rodata: asm.local_rodata,
        export_vaddrs: Vec::new(),
        entry_vaddr: None,
        inc_reused_funcs: 0,
    });
    let cases = traps
        .iter()
        .enumerate()
        .map(|(i, &code)| (i as u64, 1, code));
    for (index, use_table, code) in cases.chain([(7, 1, TRAP_INDIRECT_CALL), (0, 0, TRAP_DIV_ZERO)])
    {
        vm.x[0] = index;
        vm.x[1] = use_table;
        vm.run_until_ret(text_vaddr, 100).unwrap();
        assert_eq!(vm.x[16], u64::from(code), "inputs ({index}, {use_table})");
    }

    // A pure trap at entry still needs executable code at the function start.
    ir.blocks.truncate(1);
    ir.blocks[0].insts = vec![Inst {
        res: None,
        op: Op::Trap(TRAP_DIV_ZERO),
    }];
    ir.blocks[0].term = Term::Unreachable;
    ir.br_tables.clear();
    let alloc = super::regalloc::allocate(&ir, None).unwrap();
    let entry = super::lower::lower_ir_to_aarch64(&ir, &alloc, &layout, &module).unwrap();
    vm.write_bytes(text_vaddr, &entry.code).unwrap();
    vm.run_until_ret(text_vaddr, 100).unwrap();
    assert_eq!(vm.x[16], u64::from(TRAP_DIV_ZERO));
}

/// Counts 64-bit CBZs that branch to the shared null-reference trap in guest code.
fn a64_null_trap_checks(code: &[u8]) -> usize {
    let words = code.as_chunks::<4>().0;
    words
        .iter()
        .enumerate()
        .filter(|&(i, &w)| {
            let w = u32::from_le_bytes(w);
            if w & 0xff00_0000 != 0xb400_0000 {
                // cbz xN, target
                return false;
            }
            let delta = ((w << 8) as i32) >> 13; // sign-extend imm19 in instruction units
            let target = i.wrapping_add_signed(delta as isize);
            let mov_trap = 0x5280_0010 | (u32::from(crate::x64::TRAP_INDIRECT_CALL) << 5);
            words
                .get(target)
                .is_some_and(|&w| u32::from_le_bytes(w) == mov_trap)
        })
        .count()
}

#[test]
fn aarch64_gc_nonnull_allocations_across_blocks() {
    use crate::x64::tests_unit::{code_sec, enc_body, func_sec, section, wasm_module};

    let wasm = wasm_module(&[
        section(
            1,
            &[
                3, 0x5e, 0x7f, 0, // type 0: array i32
                0x5f, 1, 0x7f, 0, // type 1: struct with one i32 field
                0x60, 3, 0x7f, 0x63, 0, 0x63, 1, 1,
                0x7f, // (i32, (ref null 0), (ref null 1)) -> i32
            ],
        ),
        func_sec(&[2]),
        code_sec(&[enc_body(
            &[],
            &[
                0x41, 5, 0x41, 2, 0xfb, 6, 0, // array.new 0 (5, 2)
                0x41, 7, 0xfb, 0, 1, // struct.new 1 (7)
                0x20, 0, 0x04, 0x40, // if the input is nonzero
                0x20, 1, 0xfb, 0x0f, // array.len of nullable param 1
                0x20, 2, 0xfb, 2, 1, 0, // struct.get 1 0 of nullable param 2
                0x6a, 0x0f, // add and return
                0x0b, // end if
                0xfb, 2, 1, 0,    // struct.get 1 0 of freshly allocated struct
                0x1a, // drop
                0xfb, 0x0f, // array.len of freshly allocated array
            ],
        )]),
    ]);
    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            optimize: false,
            ..Default::default()
        },
    )
    .unwrap();
    let (_, _, start, end, _, _) = verify_store_elf_and_desc("a64_gc_nonnull", &img);
    let code = &img.text[(start - img.text_vaddr) as usize..(end - img.text_vaddr) as usize];
    let checks = a64_null_trap_checks(code);
    eprintln!(
        "GC fixture function .text: {} bytes, {checks} null trap CBZs",
        code.len()
    );
    assert_eq!(checks, 2, "only the two nullable parameters need CBZs");
}

#[test]
fn aarch64_gc_nonnull_facts_respect_cfg_paths() {
    use crate::x64::tests_unit::{code_sec, enc_body, func_sec, section, wasm_module};

    let wasm = wasm_module(&[
        section(
            1,
            &[
                2, 0x5e, 0x7f, 0, // array i32
                0x60, 4, 0x7f, 0x63, 0, 0x63, 0, 0x6f, 1, 0x7f,
            ],
        ),
        func_sec(&[1]),
        code_sec(&[enc_body(
            &[],
            &[
                0x20, 0, 0x04, 0x40, // if the input is nonzero
                0x20, 1, 0xfb, 0x0f, 0x1a, // checked array.len, then drop
                0x20, 2, 0xd4, 0xfb, 0x0f, 0x1a, // array.len after ref.as_non_null, then drop
                0x0b, // end if
                0x20, 1, 0xfb, 0x0f, // array.len still needs a check after the merge
                0x20, 3, 0xfb, 0x1a, // any.convert_extern, which preserves null
                0xfb, 0x17, 0, 0xfb,
                0x0f, // nullable ref.cast to array, then checked array.len
                0x6a,
            ],
        )]),
    ]);
    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            optimize: false,
            ..Default::default()
        },
    )
    .unwrap();
    let (_, _, start, end, _, _) = verify_store_elf_and_desc("a64_gc_nonnull_paths", &img);
    let code = &img.text[(start - img.text_vaddr) as usize..(end - img.text_vaddr) as usize];
    assert_eq!(a64_null_trap_checks(code), 3);
}

fn elf_section_range(elf: &[u8], name: &[u8]) -> std::ops::Range<usize> {
    let u16_at = |at| u16::from_le_bytes(elf[at..at + 2].try_into().unwrap()) as usize;
    let u32_at = |at| u32::from_le_bytes(elf[at..at + 4].try_into().unwrap()) as usize;
    let u64_at = |at| u64::from_le_bytes(elf[at..at + 8].try_into().unwrap()) as usize;
    let header = |i| u64_at(40) + i * u16_at(58);
    let strings = u64_at(header(u16_at(62)) + 24);
    let section = (0..u16_at(60))
        .map(header)
        .find(|&at| {
            elf[strings + u32_at(at)..]
                .strip_prefix(name)
                .is_some_and(|s| s.first() == Some(&0))
        })
        .unwrap();
    let start = u64_at(section + 24);
    start..start + u64_at(section + 32)
}

#[test]
fn aarch64_store_cdylib_defined_order_places_code_data_and_safepoints() {
    use crate::x64::gc_rt::{GC_OFF_ALLOC_LIMIT, GC_OFF_ALLOC_PTR};
    use crate::x64::tests_unit::{
        code_sec, enc_body, enc_str, export_sec, func_sec, section, wasm_module,
    };
    use crate::x64::{OFF_STORE_CANON_MAP, OFF_STORE_PTR};

    let bodies: Vec<_> = (10..13)
        .map(|result| {
            enc_body(
                &[],
                &[
                    0x02, 0x40, 0x02, 0x40, 0x20, 0, 0x0e, 1, 0,
                    1, // br_table: idx 0 falls through to the return
                    0x0b, 0x41, result, 0x0f, // distinct return value for each definition
                    0x0b, 0x41, 5, 0xfb, 0, 0, 0xfb, 2, 0,
                    0, // struct.get 0 0 after struct.new 0, with a safepoint
                ],
            )
        })
        .collect();
    let mut cold = Vec::new();
    enc_str(&mut cold, "squid:cold");
    cold.extend_from_slice(&[1, 1, 0]); // v1, one cold function (definition 0)
    let wasm = wasm_module(&[
        section(1, &[2, 0x5f, 1, 0x7f, 0, 0x60, 1, 0x7f, 1, 0x7f]),
        func_sec(&[1, 1, 1]),
        export_sec(&[("f0", 0, 0), ("f1", 0, 1), ("f2", 0, 2)]),
        code_sec(&bodies),
        section(0, &cold),
    ]);
    let opts = A64CompileOptions {
        target: X64Target::StoreCdylib,
        optimize: false,
        ..Default::default()
    };

    let compile = |order| super::compile_wasm_to_aarch64_so_with_layout(&wasm, &opts, order);
    assert!(
        compile(&[0, 0])
            .unwrap_err()
            .to_string()
            .contains("duplicate layout ordinal 0")
    );
    assert!(
        compile(&[3])
            .unwrap_err()
            .to_string()
            .contains("layout ordinal 3 exceeds")
    );

    let engine = Engine::new(Config {
        features: x64_validate_features(),
        limits: x64_validate_limits(),
    })
    .unwrap();
    let mut store = Store::new(&engine);
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &engine.compile(&wasm).unwrap())
        .unwrap();
    let exports = ["f0", "f1", "f2"].map(|name| {
        let External::Func(func) = inst.export(&store, name).unwrap() else {
            panic!("expected a function export");
        };
        func
    });

    for (order, expected_text_order) in [(&[][..], [1, 2, 0]), (&[0, 2][..], [0, 2, 1])] {
        let img: A64CompiledImage =
            super::compile_wasm_to_aarch64_detailed(&wasm, &opts, order, &Default::default(), None)
                .unwrap()
                .into();
        let (elf, map) =
            super::compile_wasm_to_aarch64_so_with_startup_layout(&wasm, &opts, order, None)
                .unwrap();
        assert_eq!(compile(order).unwrap(), elf);
        assert_eq!(img.elf, elf);
        verify_disasm_aarch64("aarch64_store_defined_order_receipt", &elf);
        let text = elf_section_range(&elf, b".text");
        let rodata = elf_section_range(&elf, b".rodata");
        assert_eq!(&elf[text.clone()], img.text);
        assert_eq!(&elf[rodata.clone()], img.rodata);

        let mut vm = A64Vm::new(&img);
        let desc = vm.alloc_seg(96);
        vm.x[0] = desc;
        vm.run_until_ret(img.export_vaddrs[0].1, 100).unwrap();
        let code_start = vm.read_u64(desc + 16).unwrap();
        let code_end = vm.read_u64(desc + 24).unwrap();
        let sp_header = vm.read_u64(desc + 32).unwrap();
        let meta = vm.read_u64(desc + 48).unwrap() as usize;
        let meta_len = vm.read_u64(desc + 56).unwrap() as usize;
        assert_eq!(map.store_metadata, meta..meta + meta_len);
        assert!(rodata.start <= meta && meta + meta_len <= rodata.end);
        let def_table = vm.read_u64(desc + 72).unwrap();
        let defs: [u64; 3] = std::array::from_fn(|i| {
            let rel = vm.read_u32(def_table + (i as u64) * 4).unwrap() as i32;
            def_table.wrapping_add_signed(i64::from(rel))
        });
        let ordered_defs = expected_text_order.map(|i| defs[i]);
        assert_eq!(map.functions.len(), defs.len());
        for (di, function) in map.functions.iter().enumerate() {
            assert_eq!(function.defined_ordinal as usize, di);
            assert_eq!(function.entry.start, defs[di] as usize);
            assert!(text.start <= function.entry.start && function.entry.end <= text.end);
            assert!(function.cold.is_none());
            assert!(function.blocks.len() >= 3);
            assert!(
                function
                    .blocks
                    .windows(2)
                    .all(|pair| pair[0].end <= pair[1].start)
            );
            for block in &function.blocks {
                assert!(function.entry.start <= block.start && block.end <= function.entry.end);
            }
        }
        assert_eq!(ordered_defs[0], code_start);
        assert!(ordered_defs.is_sorted());
        assert_eq!(vm.read_u32(sp_header).unwrap(), 3);
        let entries = sp_header + u64::from(vm.read_u32(sp_header + 8).unwrap());
        for (i, (&start, end)) in ordered_defs
            .iter()
            .zip(ordered_defs[1..].iter().copied().chain([code_end]))
            .enumerate()
        {
            let pc = code_start + u64::from(vm.read_u32(entries + (i as u64) * 16).unwrap());
            assert!(
                (start..end).contains(&pc),
                "safepoint must follow physical function order"
            );
            let call = vm.read_u32(pc - 4).unwrap();
            assert_eq!(call & 0xfc00_0000, 0x9400_0000);
            let function = &map.functions[expected_text_order[i]];
            let padding = &elf[function.entry.end..end as usize];
            let (words, tail) = padding.as_chunks::<4>();
            assert!(words.len() < 4 && tail.is_empty());
            assert!(
                words
                    .iter()
                    .all(|word| *word == 0xd503_201fu32.to_le_bytes())
            );
            assert!(
                function.blocks.iter().any(|block| {
                    block.contains(&(pc as usize - 4)) && pc as usize <= block.end
                })
            );
        }

        // Execute the local jump table in each function and record its address
        // just before the table lookup loads the displacement.
        let ctx = vm.alloc_seg(4096);
        let store_state = vm.alloc_seg(4096);
        let heap = vm.alloc_seg(4096);
        let canon_map = vm.alloc_seg(16);
        for (addr, value) in [
            (ctx + OFF_STORE_CANON_MAP as u64, canon_map),
            (ctx + OFF_STORE_PTR as u64, store_state),
            (store_state + GC_OFF_ALLOC_PTR as u64, heap),
            (store_state + GC_OFF_ALLOC_LIMIT as u64, heap + 4096),
        ] {
            vm.write_bytes(addr, &value.to_le_bytes()).unwrap();
        }
        vm.x[28] = ctx;
        let mut tables = [0; 3];
        for (i, &entry) in defs.iter().enumerate() {
            vm.x[0] = 0;
            vm.x[30] = RET_SENTINEL;
            vm.pc = entry;
            for _ in 0..100 {
                if vm.pc == RET_SENTINEL {
                    break;
                }
                if vm.read_u32(vm.pc).unwrap() & 0xffe0_ffff == 0xb8a0_5a38 {
                    // ldrsw x24, [x17, wN, uxtw #2]
                    tables[i] = vm.x[17];
                }
                vm.step().unwrap();
            }
            assert_eq!(vm.pc, RET_SENTINEL);
            assert_eq!(vm.x[16], 0);
            let table = map.functions[i].local_rodata.clone().unwrap();
            assert!(rodata.start <= table.start && table.end <= rodata.end);
            assert_eq!(table, tables[i] as usize..tables[i] as usize + 4);
            for key in [0, 1, -1] {
                let RunOutcome::Returned(values) =
                    store.invoke(exports[i], &[Value::I32(key)]).unwrap()
                else {
                    panic!("expected the interpreter call to return");
                };
                vm.x[0] = key as u32 as u64;
                vm.run_until_ret(entry, 500).unwrap();
                assert_eq!(vm.x[16], 0);
                assert_eq!(values, [Value::I32(vm.x[0] as i32)]);
            }
        }
        let data_order = if order.is_empty() {
            [0, 1, 2]
        } else {
            expected_text_order
        };
        let [first, second, third] = data_order.map(|i| tables[i]);
        assert!(first < second && second < third);
    }
}

#[test]
fn aarch64_store_startup_split_relocates_jump_tables_and_gc_return_pcs() {
    use crate::x64::gc_rt::{GC_OFF_ALLOC_LIMIT, GC_OFF_ALLOC_PTR};
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_u32, section, wasm_module,
    };
    use crate::x64::{
        NativeStartupFunction, NativeStartupPlan, OFF_STORE_CANON_MAP, OFF_STORE_PTR,
        STORE_OFF_GC_COLLECT_FN,
    };

    let mut body = vec![
        1, 1, 0x63, 0, // a local of type (ref null 0)
        0x20, 0, 0xfb, 0, 0, 0x21, 1, // save struct.new 0 of the key
        0x20, 0, 0x41, 63, 0x46, 0x04, 0x40, 0x00, 0x0b, // trap for key == 63
        0x02, 0x40, 0x02, 0x40, 0x02, 0x40, 0x20, 0, 0x0e, 2, 0, 1,
        2, // br_table [0, 1] default=2
    ];
    for marker in [10, 20, 30] {
        body.extend_from_slice(&[
            0x0b, 0x41, marker, 0xfb, 0, 0, 0xfb, 2, 0,
            0, // struct.get 0 0 from a fresh struct.new 0
            0x20, 1, 0xfb, 2, 0, 0, // read the original struct across the allocation
            0x6a, 0x0f, // return their sum
        ]);
    }
    body.push(0x0b);
    let mut switch = Vec::new();
    leb_u32(&mut switch, body.len() as u32);
    switch.extend_from_slice(&body);
    let wasm = wasm_module(&[
        section(1, &[2, 0x5f, 1, 0x7f, 0, 0x60, 1, 0x7f, 1, 0x7f]),
        func_sec(&[1, 1, 1]),
        export_sec(&[("run", 0, 0), ("other", 0, 1), ("again", 0, 2)]),
        code_sec(&[switch.clone(), enc_body(&[], &[0x20, 0]), switch]),
    ]);
    let opts = A64CompileOptions {
        target: X64Target::StoreCdylib,
        optimize: false,
        jobs: 2,
        ..Default::default()
    };
    let order = [1, 2, 0];
    let compile = |startup| {
        super::compile_wasm_to_aarch64_so_with_startup_layout(&wasm, &opts, &order, startup)
    };
    let (base_elf, base) = compile(None).unwrap();
    let target_at = |elf: &[u8], table: usize, index: usize| {
        let at = table + 4 * index;
        let delta = i32::from_le_bytes(elf[at..at + 4].try_into().unwrap());
        table.wrapping_add_signed(delta as isize)
    };
    let dispatch_block = |elf: &[u8], blocks: &[std::ops::Range<usize>]| {
        blocks
            .iter()
            .position(|range| {
                elf[range.clone()].as_chunks::<4>().0.iter().any(|word| {
                    // ldrsw x24, [x17, wN, uxtw #2]
                    u32::from_le_bytes(*word) & 0xffe0_ffff == 0xb8a0_5a38
                })
            })
            .unwrap()
    };
    let selections: Vec<_> = [0, 2]
        .into_iter()
        .map(|di| {
            let function = &base.functions[di];
            let table = function.local_rodata.as_ref().unwrap();
            assert_eq!(table.len(), 8);
            let first_arm = target_at(&base_elf, table.start, 0);
            let hot_arm = function
                .blocks
                .iter()
                .position(|block| block.contains(&first_arm))
                .unwrap();
            let switch = dispatch_block(&base_elf, &function.blocks);
            assert!(switch != 0 && switch != hot_arm && hot_arm != 0);
            let mut hot_blocks = vec![0, hot_arm as u32];
            if di == 0 {
                hot_blocks.push(switch as u32);
            }
            hot_blocks.sort_unstable();
            NativeStartupFunction {
                defined_ordinal: di as u32,
                block_count: function.blocks.len() as u32,
                hot_blocks,
            }
        })
        .collect();
    let sha = crate::sha256::digest(&wasm);
    let wrong_wasm = NativeStartupPlan::new([0; 32], selections.clone(), false).unwrap();
    assert!(
        compile(Some(&wrong_wasm))
            .unwrap_err()
            .to_string()
            .contains("different Wasm")
    );
    let wrong_definition = NativeStartupPlan::new(
        sha,
        vec![NativeStartupFunction {
            defined_ordinal: 3,
            ..selections[0].clone()
        }],
        false,
    )
    .unwrap();
    assert!(
        compile(Some(&wrong_definition))
            .unwrap_err()
            .to_string()
            .contains("missing definition")
    );
    let wrong_count = NativeStartupPlan::new(
        sha,
        vec![NativeStartupFunction {
            block_count: selections[0].block_count + 1,
            ..selections[0].clone()
        }],
        false,
    )
    .unwrap();
    assert!(
        compile(Some(&wrong_count))
            .unwrap_err()
            .to_string()
            .contains("block count mismatch")
    );

    let plan = NativeStartupPlan::new(sha, selections.clone(), true).unwrap();
    let (elf, map) = compile(Some(&plan)).unwrap();
    let text = elf_section_range(&elf, b".text");
    let rodata = elf_section_range(&elf, b".rodata");
    let dynsym = elf_section_range(&elf, b".dynsym");
    let symbol_value = dynsym.start + 24 + 8;
    let descriptor = u64::from_le_bytes(elf[symbol_value..symbol_value + 8].try_into().unwrap());
    assert_eq!(
        &elf[map.store_metadata.clone()],
        &base_elf[base.store_metadata]
    );
    assert_eq!(map.store_metadata.end, rodata.end);
    let img = A64CompiledImage {
        text_vaddr: text.start as u64,
        rodata_vaddr: rodata.start as u64,
        text: elf[text.clone()].to_vec(),
        rodata: elf[rodata.clone()].to_vec(),
        elf,
        export_vaddrs: vec![("wt_store_get_desc".into(), descriptor)],
        entry_vaddr: None,
        inc_reused_funcs: 0,
    };
    let (_, _, code_start, code_end, sp_header, _) =
        verify_store_elf_and_desc("aarch64_store_startup_split", &img);

    let mut vm = A64Vm::new(&img);
    let desc = vm.alloc_seg(96);
    vm.x[0] = desc;
    vm.run_until_ret(descriptor, 100).unwrap();
    assert_eq!(
        vm.read_u64(desc + 48).unwrap() as usize,
        map.store_metadata.start
    );
    assert_eq!(
        vm.read_u64(desc + 56).unwrap() as usize,
        map.store_metadata.len()
    );
    let defs = vm.read_u64(desc + 72).unwrap();
    let entries: [usize; 3] = std::array::from_fn(|di| {
        let rel = vm.read_u32(defs + (di * 4) as u64).unwrap() as i32;
        defs.wrapping_add_signed(i64::from(rel)) as usize
    });
    let count = vm.read_u32(sp_header).unwrap() as usize;
    let sp_entries = sp_header + u64::from(vm.read_u32(sp_header + 8).unwrap());
    let safepoints: Vec<_> = (0..count)
        .map(|i| {
            let at = sp_entries + (i * 16) as u64;
            let pc = code_start + u64::from(vm.read_u32(at).unwrap());
            let slots = vm.read_u32(at + 12).unwrap() & ((1 << 27) - 1);
            assert_eq!(vm.read_u32(pc - 4).unwrap() & 0xfc00_0000, 0x9400_0000);
            (pc as usize, slots)
        })
        .collect();
    assert_eq!(safepoints.len(), 8);
    assert!(safepoints.windows(2).all(|pair| pair[0].0 < pair[1].0));
    let fragments = [
        &map.functions[2].entry,
        &map.functions[0].entry,
        &map.functions[1].entry,
        map.functions[2].cold.as_ref().unwrap(),
        map.functions[0].cold.as_ref().unwrap(),
    ];
    assert!(map.functions[1].cold.is_none());
    assert_eq!(fragments[0].start, code_start as usize);
    assert_eq!(fragments[4].end, code_end as usize);
    assert_eq!(fragments[4].end, text.end);
    for pair in fragments.windows(2) {
        let padding = &img.elf[pair[0].end..pair[1].start];
        let (words, tail) = padding.as_chunks::<4>();
        assert!(words.len() < 4 && tail.is_empty());
        assert!(
            words
                .iter()
                .all(|word| *word == 0xd503_201fu32.to_le_bytes())
        );
    }
    for (di, function) in map.functions.iter().enumerate() {
        assert_eq!(function.defined_ordinal as usize, di);
        assert_eq!(function.entry.start, entries[di]);
    }
    for selection in &selections {
        let function = &map.functions[selection.defined_ordinal as usize];
        let cold = function.cold.as_ref().unwrap();
        assert_eq!(function.blocks.len(), selection.block_count as usize);
        let mut last_end = [function.entry.start, cold.start];
        for (i, range) in function.blocks.iter().enumerate() {
            let hot = selection.hot_blocks.contains(&(i as u32));
            let fragment = if hot { &function.entry } else { cold };
            assert!(fragment.start <= range.start && range.end <= fragment.end);
            assert!(last_end[usize::from(!hot)] <= range.start);
            last_end[usize::from(!hot)] = range.end;
        }
        let table = function.local_rodata.as_ref().unwrap();
        assert!(rodata.start <= table.start && table.end <= map.store_metadata.start);
        assert_eq!(table.len(), 8);
        let switch = function.blocks[dispatch_block(&img.elf, &function.blocks)].start;
        if selection.defined_ordinal == 0 {
            assert!(function.entry.contains(&switch));
        } else {
            assert!(cold.contains(&switch));
        }
        let hot_target = target_at(&img.elf, table.start, 0);
        assert!(function.entry.contains(&hot_target));
        assert!(
            function
                .blocks
                .iter()
                .any(|block| block.start == hot_target && !block.is_empty())
        );
        assert!(cold.contains(&target_at(&img.elf, table.start, 1)));
        for fragment in [&function.entry, cold] {
            let points: Vec<_> = safepoints
                .iter()
                .filter(|(pc, _)| fragment.contains(&(pc - 4)))
                .collect();
            assert_eq!(points.len(), 2);
            assert!(points.iter().any(|&&(_, slots)| slots > 0));
        }
    }

    let engine = Engine::new(Config {
        features: x64_validate_features(),
        limits: x64_validate_limits(),
    })
    .unwrap();
    let mut store = Store::new(&engine);
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &engine.compile(&wasm).unwrap())
        .unwrap();
    let ctx = vm.alloc_seg(4096);
    let store_state = vm.alloc_seg(4096);
    let heap = vm.alloc_seg(4096);
    let canon_map = vm.alloc_seg(16);
    let collect = vm.alloc_seg(4);
    let limit = store_state + GC_OFF_ALLOC_LIMIT as u64;
    let alloc = store_state + GC_OFF_ALLOC_PTR as u64;
    for (addr, value) in [
        (ctx + OFF_STORE_CANON_MAP as u64, canon_map),
        (ctx + OFF_STORE_PTR as u64, store_state),
        (alloc, heap),
        (limit, heap),
        (store_state + STORE_OFF_GC_COLLECT_FN as u64, collect),
    ] {
        vm.write_bytes(addr, &value.to_le_bytes()).unwrap();
    }
    vm.x[28] = ctx;
    let mut observed = std::collections::BTreeSet::new();
    for (di, name) in [(0, "run"), (2, "again")] {
        let External::Func(func) = inst.export(&store, name).unwrap() else {
            panic!("expected function")
        };
        for key in [0, 1, 2, -1, 63] {
            let outcome = store.invoke(func, &[Value::I32(key)]);
            vm.x[0] = key as u32 as u64;
            vm.x[30] = RET_SENTINEL;
            vm.pc = entries[di] as u64;
            let mut collects = 0;
            for _ in 0..2000 {
                if vm.pc == RET_SENTINEL {
                    break;
                }
                if vm.pc == collect {
                    // The native helper passes the actual guest return PC in
                    // the stack slot at X2. Force the slow path on every allocation.
                    let guest_pc = vm.read_u64(vm.x[2]).unwrap() as usize;
                    assert!(
                        safepoints
                            .binary_search_by_key(&guest_pc, |&(pc, _)| pc)
                            .is_ok()
                    );
                    observed.insert(guest_pc);
                    let next_limit = vm.read_u64(alloc).unwrap() + vm.x[1];
                    vm.write_bytes(limit, &next_limit.to_le_bytes()).unwrap();
                    vm.x[0] = 0;
                    vm.pc = vm.x[30];
                    collects += 1;
                } else {
                    vm.step().unwrap();
                }
            }
            assert_eq!(vm.pc, RET_SENTINEL);
            if key == 63 {
                assert!(outcome.is_err());
                assert_eq!(collects, 1);
                assert_eq!(vm.x[16], u64::from(crate::x64::TRAP_UNREACHABLE));
            } else {
                let RunOutcome::Returned(values) = outcome.unwrap() else {
                    panic!("expected interpreter return");
                };
                assert_eq!(collects, 2);
                assert_eq!(vm.x[16], 0);
                assert_eq!(values, [Value::I32(vm.x[0] as i32)]);
            }
        }
    }
    assert_eq!(observed.len(), safepoints.len());
}

#[test]
fn aarch64_startup_fragment_transfer_reaches_beyond_direct_branch_range() {
    use super::asm::A64Asm;
    use super::lower::SGP3;

    let near = 0x0200_4124;
    let far = 0x1c00_ff28;
    for (pc, target) in [(near, far), (far, near)] {
        let mut asm = A64Asm::new();
        asm.nop();
        asm.nop();
        asm.br(SGP3);
        super::patch_fragment_branch(&mut asm.code, pc, target);
        let img = A64CompiledImage {
            elf: Vec::new(),
            rodata_vaddr: 0,
            text_vaddr: pc,
            rodata: Vec::new(),
            text: asm.code,
            export_vaddrs: Vec::new(),
            entry_vaddr: None,
            inc_reused_funcs: 0,
        };
        let mut vm = A64Vm::new(&img);
        vm.segs
            .push((target, 4, 0xd65f_03c0u32.to_le_bytes().to_vec())); // ret
        assert_eq!(vm.run_until_ret(pc, 8).unwrap(), 4);
    }
}

#[test]
fn aarch64_store_cdylib_gc_structs_arrays_casts_safepoints() {
    use crate::x64::tests_unit::{export_sec, func_sec, leb_u32, section, wasm_module};

    // Types:
    //   0: (sub (struct (field (mut i32))))
    //   1: (sub final 0 (struct (field (mut i32)) (field (mut anyref))))
    //   2: (array (mut i8))
    //   3: (array (mut anyref))
    //   4: (func (param i32 externref) (result i32))
    let mut ty_body = Vec::new();
    leb_u32(&mut ty_body, 5);
    // type 0: non-final struct { mut i32 }
    ty_body.extend_from_slice(&[0x50, 0x00, 0x5f, 0x01, 0x7f, 0x01]);
    // type 1: final subtype of 0: struct { mut i32, mut anyref (0x6e) }
    ty_body.extend_from_slice(&[0x4f, 0x01, 0x00, 0x5f, 0x02, 0x7f, 0x01, 0x6e, 0x01]);
    // type 2: array (mut i8)
    ty_body.extend_from_slice(&[0x5e, 0x78, 0x01]);
    // type 3: array (mut anyref)
    ty_body.extend_from_slice(&[0x5e, 0x6e, 0x01]);
    // type 4: func (i32, externref) -> (i32)
    ty_body.extend_from_slice(&[0x60, 0x02, 0x7f, 0x6f, 0x01, 0x7f]);

    // Global 0: (global (mut (ref null 0)) (struct.new 0 (i32.const 7)))
    let mut glob_body = Vec::new();
    glob_body.extend_from_slice(&[
        0x01, // 1 global
        0x63, 0x00, 0x01, // (ref null 0), mut
        0x41, 0x07, // i32.const 7
        0xfb, 0x00, 0x00, // struct.new 0
        0x0b,
    ]);

    // Passive element segment 0: (elem anyref (ref.i31 (i32.const 11)) (ref.i31 (i32.const 22)))
    let mut elem_body = Vec::new();
    elem_body.extend_from_slice(&[
        0x01, // 1 elem seg
        0x05, // flags=5 (passive + reftype + exprs)
        0x6e, // anyref
        0x02, // 2 exprs
        0x41, 0x0b, 0xfb, 0x1c, 0x0b, // ref.i31(11)
        0x41, 0x16, 0xfb, 0x1c, 0x0b, // ref.i31(22)
    ]);

    // DataCount section (section 12) = 1
    let datacount = section(12, &[0x01]);
    // Passive data segment 0: "hello_gc"
    let mut data_body = Vec::new();
    data_body.push(0x01); // 1 seg
    data_body.push(0x01); // passive
    leb_u32(&mut data_body, 8);
    data_body.extend_from_slice(b"hello_gc");

    // Function 0 body: exercises structs, arrays, bulk array ops, i31, extern/any conversions,
    // ref.test/ref.cast, ref.eq, and keeps a live GC struct across a second allocation (safepoint!).
    // Params: 0: i32, 1: externref
    // Locals: 2: (ref null 1), 3: (ref null 2), 4: (ref null 3), 5: anyref
    let mut f0 = Vec::new();
    // local.set 5 = any.convert_extern(local.get 1)
    f0.extend_from_slice(&[0x20, 1, 0xfb, 0x1a, 0x21, 5]);
    // local.set 2 = struct.new 1 (local.get 0, local.get 5)
    f0.extend_from_slice(&[0x20, 0, 0x20, 5, 0xfb, 0x00, 0x01, 0x21, 2]);
    // struct.set 1 0 (local.get 2, i32.const 99)
    f0.extend_from_slice(&[0x20, 2, 0x41, 99, 0xfb, 0x05, 0x01, 0x00]);
    // Allocate a second object (`array.new_data 2 0 (0, 8)`) while local 2 is LIVE -> forces GC safepoint slot!
    f0.extend_from_slice(&[0x41, 0, 0x41, 8, 0xfb, 0x09, 0x02, 0x00, 0x21, 3]);
    // array.fill 2 (local 3, 1, 42, 2)
    f0.extend_from_slice(&[0x20, 3, 0x41, 1, 0x41, 42, 0x41, 2, 0xfb, 0x10, 0x02]);
    // array.copy 2 2 (local 3, 4, local 3, 0, 4)
    f0.extend_from_slice(&[
        0x20, 3, 0x41, 4, 0x20, 3, 0x41, 0, 0x41, 4, 0xfb, 0x11, 0x02, 0x02,
    ]);
    // array.init_data 2 0 (local 3, 0, 0, 4)
    f0.extend_from_slice(&[0x20, 3, 0x41, 0, 0x41, 0, 0x41, 4, 0xfb, 0x12, 0x02, 0x00]);
    // local.set 4 = array.new_elem 3 0 (0, 2)
    f0.extend_from_slice(&[0x41, 0, 0x41, 2, 0xfb, 0x0a, 0x03, 0x00, 0x21, 4]);
    // array.init_elem 3 0 (local 4, 0, 0, 2)
    f0.extend_from_slice(&[0x20, 4, 0x41, 0, 0x41, 0, 0x41, 2, 0xfb, 0x13, 0x03, 0x00]);
    // array.new_fixed 2 2 (1, 2) -> drop
    f0.extend_from_slice(&[0x41, 1, 0x41, 2, 0xfb, 0x08, 0x02, 0x02, 0x1a]);
    // array.new_default 2 (4) -> array.len -> drop
    f0.extend_from_slice(&[0x41, 4, 0xfb, 0x07, 0x02, 0xfb, 0x0f, 0x1a]);
    // struct.new_default 0 -> ref.test (ref 0) -> drop
    f0.extend_from_slice(&[0xfb, 0x01, 0x00, 0xfb, 0x14, 0x00, 0x1a]);
    // extern.convert_any(ref.i31(5)) -> drop
    f0.extend_from_slice(&[0x41, 5, 0xfb, 0x1c, 0xfb, 0x1b, 0x1a]);
    // Compute result using live local 2 (struct.get 1 0 after ref.cast 0), local 3 (array.get_u 2),
    // local 4 (array.get 3 -> ref.cast i31 -> i31.get_s + i31.get_u), and ref.eq:
    f0.extend_from_slice(&[
        0x20, 2, 0xfb, 0x16, 0x00, // ref.cast (ref 0)
        0xfb, 0x02, 0x00, 0x00, // struct.get 0 0
        0x20, 3, 0x41, 0, 0xfb, 0x0d, 0x02, // array.get_u 2 (local 3, 0)
        0x6a, // i32.add
        0x20, 4, 0x41, 0, 0xfb, 0x0b, 0x03, // array.get 3 (local 4, 0)
        0xfb, 0x16, 0x6c, // ref.cast (ref i31)
        0xfb, 0x1d, // i31.get_s
        0x6a, // i32.add
        0x20, 2, 0x20, 2, 0xd3, // ref.eq
        0x6a, // i32.add
        0x23, 0, 0xfb, 0x02, 0x00, 0x00, // global.get 0 -> struct.get 0 0
        0x6a, // i32.add
    ]);

    let mut body_bytes = Vec::new();
    leb_u32(&mut body_bytes, 4); // 4 local decl groups
    body_bytes.extend_from_slice(&[1, 0x63, 0x01]); // (ref null 1)
    body_bytes.extend_from_slice(&[1, 0x63, 0x02]); // (ref null 2)
    body_bytes.extend_from_slice(&[1, 0x63, 0x03]); // (ref null 3)
    body_bytes.extend_from_slice(&[1, 0x6e]); // anyref
    body_bytes.extend_from_slice(&f0);
    body_bytes.push(0x0b);
    let mut code_payload = Vec::new();
    leb_u32(&mut code_payload, 1);
    leb_u32(&mut code_payload, body_bytes.len() as u32);
    code_payload.extend_from_slice(&body_bytes);

    let wasm_gc = wasm_module(&[
        section(1, &ty_body),
        func_sec(&[4]),
        section(6, &glob_body),
        export_sec(&[("gc_ops", 0, 0)]),
        section(9, &elem_body),
        datacount,
        section(10, &code_payload),
        section(11, &data_body),
    ]);

    for opt in [false, true] {
        let img = compile_wasm_to_aarch64_for_test(
            &wasm_gc,
            &A64CompileOptions {
                target: X64Target::StoreCdylib,
                optimize: opt,
                ..Default::default()
            },
        )
        .expect("aarch64 StoreCdylib GC compilation must succeed");

        let label = if opt {
            "a64_store_gc_opt"
        } else {
            "a64_store_gc_noopt"
        };
        let (meta, flags, code_start, code_end, sp_hdr, _init_fn) =
            verify_store_elf_and_desc(label, &img);

        assert_ne!(flags & 1, 0, "{label}: flags bit0 (uses_gc) must be set");
        assert!(meta.uses_gc);
        assert_eq!(meta.n_defs, 1);
        assert_eq!(meta.exported_funcs.len(), 1);
        assert_eq!(meta.exported_funcs[0].0, "gc_ops");
        assert_eq!(meta.passive_gc_elem_ranges.len(), 1);
        assert_ne!(sp_hdr, 0, "{label}: GC module must emit safepoint_header");

        // Inspect SafepointHeader + sorted SafepointEntry table directly from `.rodata`!
        let ro_off = (sp_hdr - img.rodata_vaddr) as usize;
        let num_entries = u32::from_le_bytes(img.rodata[ro_off..ro_off + 4].try_into().unwrap());
        let entries_rel =
            i32::from_le_bytes(img.rodata[ro_off + 8..ro_off + 12].try_into().unwrap());
        let slots_rel =
            i32::from_le_bytes(img.rodata[ro_off + 12..ro_off + 16].try_into().unwrap());
        assert!(
            num_entries >= 4,
            "{label}: expected multiple GC allocation safepoints, got {num_entries}"
        );
        assert_eq!(entries_rel, 16);
        assert_eq!(slots_rel, 16 + (num_entries as i32) * 16);

        let code_len = (code_end - code_start) as u32;
        let mut prev_pc: Option<u32> = None;
        let mut saw_live_root_slot = false;
        for i in 0..num_entries as usize {
            let eoff = ro_off + (entries_rel as usize) + i * 16;
            let pc_rel = u32::from_le_bytes(img.rodata[eoff..eoff + 4].try_into().unwrap());
            let frame_ret_off =
                u32::from_le_bytes(img.rodata[eoff + 4..eoff + 8].try_into().unwrap());
            let num_slots =
                u32::from_le_bytes(img.rodata[eoff + 12..eoff + 16].try_into().unwrap());
            assert!(pc_rel < code_len && (pc_rel & 3) == 0);
            assert_eq!(
                frame_ret_off & 15,
                8,
                "{label}: AArch64 frame_caller_ret_off must be frame_size - 8 (== 8 mod 16)"
            );
            if let Some(p) = prev_pc {
                assert!(
                    pc_rel > p,
                    "{label}: safepoint table must be strictly sorted"
                );
            }
            prev_pc = Some(pc_rel);
            if num_slots & ((1 << 27) - 1) != 0 {
                saw_live_root_slot = true;
            }
        }
        assert!(
            saw_live_root_slot,
            "{label}: expected live GC reference slot across allocation safepoint"
        );
    }
}

#[test]
fn aarch64_store_cdylib_threads_atomics_and_disasm() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, section, type_sec, wasm_module,
    };

    // Shared memory: flags = 0x03 (has_max | shared), min = 1, max = 4
    let mem_sec = section(5, &[0x01, 0x03, 0x01, 0x04]);

    // f0(addr: i32, val: i32) -> i32: exercises atomic.fence, load/store (8/16/32/64),
    // RMW add/sub/and/or/xor/xchg, cmpxchg (32 & 64), atomic.wait32/wait64, atomic.notify!
    let mut f0 = Vec::new();
    // atomic.fence (0xfe 0x03 0x00)
    f0.extend_from_slice(&[0xfe, 0x03, 0x00]);
    // i32.atomic.store (align=2, off=0)
    f0.extend_from_slice(&[0x20, 0, 0x20, 1, 0xfe, 0x17, 0x02, 0x00]);
    // i32.atomic.store8 (align=0, off=4)
    f0.extend_from_slice(&[0x20, 0, 0x20, 1, 0xfe, 0x19, 0x00, 0x04]);
    // i32.atomic.store16 (align=1, off=8)
    f0.extend_from_slice(&[0x20, 0, 0x20, 1, 0xfe, 0x1a, 0x01, 0x08]);
    // i64.atomic.store (align=3, off=16)
    f0.extend_from_slice(&[0x20, 0, 0x42, 42, 0xfe, 0x18, 0x03, 0x10]);
    // i32.atomic.rmw.add / sub / and / or / xor / xchg
    for subop in [0x1eu8, 0x25, 0x2c, 0x33, 0x3a, 0x41] {
        f0.extend_from_slice(&[0x20, 0, 0x20, 1, 0xfe, subop, 0x02, 0x00, 0x1a]);
    }
    // i32.atomic.rmw8.add_u & rmw16.add_u
    f0.extend_from_slice(&[0x20, 0, 0x20, 1, 0xfe, 0x20, 0x00, 0x04, 0x1a]);
    f0.extend_from_slice(&[0x20, 0, 0x20, 1, 0xfe, 0x21, 0x01, 0x08, 0x1a]);
    // i64.atomic.rmw.add
    f0.extend_from_slice(&[0x20, 0, 0x42, 1, 0xfe, 0x1f, 0x03, 0x10, 0x1a]);
    // i32.atomic.rmw.cmpxchg & i64.atomic.rmw.cmpxchg
    f0.extend_from_slice(&[0x20, 0, 0x20, 1, 0x41, 7, 0xfe, 0x48, 0x02, 0x00, 0x1a]);
    f0.extend_from_slice(&[0x20, 0, 0x42, 42, 0x42, 43, 0xfe, 0x49, 0x03, 0x10, 0x1a]);
    // memory.atomic.wait32, memory.atomic.wait64, memory.atomic.notify
    f0.extend_from_slice(&[0x20, 0, 0x20, 1, 0x42, 0, 0xfe, 0x01, 0x02, 0x00, 0x1a]);
    f0.extend_from_slice(&[0x20, 0, 0x42, 0, 0x42, 0, 0xfe, 0x02, 0x03, 0x10, 0x1a]);
    f0.extend_from_slice(&[0x20, 0, 0x41, 1, 0xfe, 0x00, 0x02, 0x00, 0x1a]);
    // Return i32.atomic.load + i32.atomic.load8_u + i32.atomic.load16_u + i32.wrap_i64(i64.atomic.load)
    f0.extend_from_slice(&[
        0x20, 0, 0xfe, 0x10, 0x02, 0x00, // i32.atomic.load
        0x20, 0, 0xfe, 0x12, 0x00, 0x04, // i32.atomic.load8_u
        0x6a, // add
        0x20, 0, 0xfe, 0x13, 0x01, 0x08, // i32.atomic.load16_u
        0x6a, // add
        0x20, 0, 0xfe, 0x11, 0x03, 0x10, // i64.atomic.load
        0xa7, // i32.wrap_i64
        0x6a, // add
    ]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f, 0x7f], &[0x7f])]),
        func_sec(&[0]),
        mem_sec,
        export_sec(&[("atomic_ops", 0, 0), ("memory", 2, 0)]),
        code_sec(&[enc_body(&[], &f0)]),
    ]);

    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            optimize: true,
            ..Default::default()
        },
    )
    .expect("aarch64 StoreCdylib Wasm Threads compilation must succeed");

    let (meta, flags, _, _, sp_hdr, _) = verify_store_elf_and_desc("a64_store_threads", &img);
    assert_ne!(flags & 4, 0, "flags bit2 (uses_threads) must be set");
    assert_eq!(sp_hdr, 0, "non-GC module must have null safepoint_header");
    assert!(meta.uses_threads);
    assert_eq!(meta.defined_mems.len(), 1);
    assert!(meta.defined_mems[0].5, "defined memory must be shared");

    // Confirm real ARMv8-A atomic & barrier instructions appear in llvm-objdump output!
    let dir = std::env::temp_dir().join(format!("wtime-a64-atomics-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("out.so");
    std::fs::write(&path, &img.elf).unwrap();
    let out = Command::new("llvm-objdump")
        .args(["--triple=aarch64", "-d", path.to_str().unwrap()])
        .output()
        .expect("llvm-objdump required");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(out.status.success());
    let disasm = String::from_utf8_lossy(&out.stdout);
    for mnemonic in ["dmb", "ldar", "stlr", "ldaxr", "stlxr", "clrex"] {
        assert!(
            disasm.contains(mnemonic),
            "expected `{mnemonic}` in AArch64 Wasm Threads disassembly"
        );
    }
}

#[test]
fn aarch64_store_cdylib_imports_exports_tables_mems_globals_eh() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_u32, section, type_sec, wasm_module,
    };

    // Types:
    //   0: (func (param i32 i64 f32 f64 v128 i32 i32 i32 i32 i32) (result i32 i64 f32 f64 v128 i32 i32 i32 i32))
    //      -> exercises stack args AND overflow return buffer in BOTH host & export trampolines!
    //   1: (func (param i32) (result i32))
    //   2: (func (param i32))  -- tag payload type
    //   3: (func)              -- start func
    let big_params: &[u8] = &[0x7f, 0x7e, 0x7d, 0x7c, 0x7b, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f];
    let big_rets: &[u8] = &[0x7f, 0x7e, 0x7d, 0x7c, 0x7b, 0x7f, 0x7f, 0x7f, 0x7f];
    let t_sec = type_sec(&[
        (big_params, big_rets),
        (&[0x7f], &[0x7f]),
        (&[0x7f], &[]),
        (&[], &[]),
    ]);

    // Imports (5 total: 1 func, 1 table, 1 mem, 1 global, 1 tag):
    let mut imp_body = Vec::new();
    let push_str = |buf: &mut Vec<u8>, s: &str| {
        leb_u32(buf, s.len() as u32);
        buf.extend_from_slice(s.as_bytes());
    };
    leb_u32(&mut imp_body, 5);
    // 1. func "env" "host_big" type 0
    push_str(&mut imp_body, "env");
    push_str(&mut imp_body, "host_big");
    imp_body.extend_from_slice(&[0x00, 0x00]);
    // 2. table "env" "imp_tbl" funcref min=2 max=8
    push_str(&mut imp_body, "env");
    push_str(&mut imp_body, "imp_tbl");
    imp_body.extend_from_slice(&[0x01, 0x70, 0x01, 0x02, 0x08]);
    // 3. memory "env" "imp_mem" min=1 max=4
    push_str(&mut imp_body, "env");
    push_str(&mut imp_body, "imp_mem");
    imp_body.extend_from_slice(&[0x02, 0x01, 0x01, 0x04]);
    // 4. global "env" "imp_glob" (mut i32)
    push_str(&mut imp_body, "env");
    push_str(&mut imp_body, "imp_glob");
    imp_body.extend_from_slice(&[0x03, 0x7f, 0x01]);
    // 5. tag "env" "imp_tag" type 2
    push_str(&mut imp_body, "env");
    push_str(&mut imp_body, "imp_tag");
    imp_body.extend_from_slice(&[0x04, 0x00, 0x02]);

    // Defined functions:
    //   func 1 (def 0): type 0 -> calls imported func 0 (`host_big`)
    //   func 2 (def 1): type 1 -> throws/catches with try_table + tag 1, calls table 0 via call_indirect, uses mem 0 & 1, global 0 & 1
    //   func 3 (def 2): type 3 -> start func
    let f_sec = func_sec(&[0, 1, 3]);
    // Defined table 1: funcref min=1 max=4
    let tbl_sec = section(4, &[0x01, 0x70, 0x01, 0x01, 0x04]);
    // Defined memory 1: min=1 max=2
    let mem_sec = section(5, &[0x01, 0x01, 0x01, 0x02]);
    // Defined tag 1: type 2 (section 13)
    let tag_sec = section(13, &[0x01, 0x00, 0x02]);
    // Defined global 1: (mut i64) = 1234
    let mut glob_body = Vec::new();
    glob_body.extend_from_slice(&[0x01, 0x7e, 0x01, 0x42, 0xd2, 0x09, 0x0b]);
    let glob_sec = section(6, &glob_body);
    // Start section (section 8): func 3
    let start_sec = section(8, &[0x03]);
    // Active element segment placing func 2 into table 0 slot 0
    let elem_sec = section(9, &[0x01, 0x00, 0x41, 0x00, 0x0b, 0x01, 0x02]);

    // Export func, mem, table, global, tag
    let exp_sec = export_sec(&[
        ("call_big", 0, 1),
        ("eh_and_misc", 0, 2),
        ("def_tbl", 1, 1),
        ("def_mem", 2, 1),
        ("def_glob", 3, 1),
        ("def_tag", 4, 1),
    ]);

    // func 1 body: forward all 10 params to imported func 0
    let mut b1 = Vec::new();
    for i in 0..10u8 {
        b1.extend_from_slice(&[0x20, i]);
    }
    b1.extend_from_slice(&[0x10, 0x00]); // call 0

    // func 2 body: try_table catching tag 1 (throws param 0), reads imp_glob, touches mem 1
    let mut b2 = Vec::new();
    b2.extend_from_slice(&[
        0x02, 0x7f, // block (result i32)
        0x1f, 0x40, // try_table (empty result)
        0x01, // 1 catch clause
        0x00, 0x01, 0x00, // catch tag=1 -> label 0 (outer block expects i32!)
        0x20, 0, // local.get 0
        0x08, 0x01, // throw tag 1
        0x0b, // end try_table
        0x41, 0x00, // fallback i32.const 0
        0x0b, // end block
        0x23, 0x00, // global.get 0 (imported global)
        0x6a, // i32.add
        0x3f, 0x01, // memory.size 1 (multi-memory)
        0x6a, // i32.add
        0xfc, 0x10, 0x01, // table.size 1
        0x6a, // i32.add
        0x20, 0, 0x45, // if param == 0 -> call_indirect table 0 type 1
        0x04, 0x40, 0x41, 0x01, 0x41, 0x00, 0x11, 0x01, 0x00, 0x1a, 0x0b,
    ]);

    // func 3 (start): bump imported global 0 by 1
    let b3 = vec![0x23, 0x00, 0x41, 0x01, 0x6a, 0x24, 0x00];

    let wasm = wasm_module(&[
        t_sec,
        section(2, &imp_body),
        f_sec,
        tbl_sec,
        mem_sec,
        tag_sec,
        glob_sec,
        exp_sec,
        start_sec,
        elem_sec,
        code_sec(&[enc_body(&[], &b1), enc_body(&[], &b2), enc_body(&[], &b3)]),
    ]);

    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            optimize: true,
            ..Default::default()
        },
    )
    .expect("aarch64 StoreCdylib full imports/exports/EH compilation must succeed");

    let (meta, flags, _, _, _, _) = verify_store_elf_and_desc("a64_store_full_eh", &img);
    assert_ne!(flags & 2, 0, "flags bit1 (uses_exceptions) must be set");
    assert!(meta.uses_exceptions);
    assert_eq!(meta.start_func, Some(3));
    assert_eq!(meta.imported_funcs.len(), 1);
    assert_eq!(meta.imported_tables.len(), 1);
    assert_eq!(meta.imported_mems.len(), 1);
    assert_eq!(meta.imported_globals.len(), 1);
    assert_eq!(meta.imported_tags.len(), 1);
    assert_eq!(meta.defined_mems.len(), 1);
    assert_eq!(meta.defined_tables.len(), 1);
    assert_eq!(meta.defined_globals.len(), 1);
    assert_eq!(meta.defined_tags.len(), 1);
    assert_eq!(meta.all_tag_layouts.len(), 2);
    assert_eq!(meta.exported_funcs.len(), 2);
    assert_eq!(meta.exported_tables.len(), 1);
    assert_eq!(meta.exported_mems.len(), 1);
    assert_eq!(meta.exported_globals.len(), 1);
    assert_eq!(meta.exported_tags.len(), 1);
    assert!(meta.host_tramp_sigs.len() >= 3);
    assert_eq!(meta.host_tramp_sigs.len(), meta.export_tramp_sigs.len());
}

#[test]
fn aarch64_wave_b_mul_wide_and_widen_reduce_neon_parity() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, leb_u32, section, type_sec, wasm_module,
    };

    let push_i64 = |v: &mut Vec<u8>, mut val: i64| {
        v.push(0x42);
        loop {
            let byte = (val & 0x7f) as u8;
            val >>= 7;
            let done = (val == 0 && (byte & 0x40) == 0) || (val == -1 && (byte & 0x40) != 0);
            if done {
                v.push(byte);
                break;
            }
            v.push(byte | 0x80);
        }
    };

    let emit_schoolbook_mul_wide = |out: &mut Vec<u8>,
                                    a: u8,
                                    b: u8,
                                    alo: u8,
                                    ahi: u8,
                                    blo: u8,
                                    bhi: u8,
                                    p1: u8,
                                    p2: u8,
                                    lo_out: u8,
                                    hi_out: u8| {
        out.extend_from_slice(&[0x20, a, 0x20, b, 0x7e, 0x21, lo_out]);
        out.extend_from_slice(&[0x20, b]);
        push_i64(out, 0xffff_ffff);
        out.extend_from_slice(&[0x83, 0x21, blo, 0x20, b, 0x42, 32, 0x88, 0x21, bhi]);
        out.extend_from_slice(&[0x20, a]);
        push_i64(out, 0xffff_ffff);
        out.extend_from_slice(&[0x83, 0x21, alo, 0x20, a, 0x42, 32, 0x88, 0x21, ahi]);
        out.extend_from_slice(&[
            0x20, alo, 0x20, bhi, 0x7e, 0x21, p1, 0x20, ahi, 0x20, blo, 0x7e, 0x21, p2,
        ]);
        out.extend_from_slice(&[0x20, alo, 0x20, blo, 0x7e, 0x42, 32, 0x88, 0x20, p1]);
        push_i64(out, 0xffff_ffff);
        out.extend_from_slice(&[0x83, 0x7c, 0x20, p2]);
        push_i64(out, 0xffff_ffff);
        out.extend_from_slice(&[0x83, 0x7c]);
        out.extend_from_slice(&[
            0x42, 32, 0x88, 0x20, p1, 0x42, 32, 0x88, 0x7c, 0x20, p2, 0x42, 32, 0x88, 0x7c, 0x20,
            ahi, 0x20, bhi, 0x7e, 0x7c, 0x21, hi_out,
        ]);
    };

    // f0: `mul_wide(case_id: i32) -> i32` (runtime + const10 + add_carry Select(1,0))
    let mut b0 = Vec::new();
    b0.extend_from_slice(&[
        0x20, 0, 0x41, 4, 0x74, 0x29, 3, 0, 0x21, 1, 0x20, 0, 0x41, 4, 0x74, 0x29, 3, 8, 0x21, 2,
    ]);
    emit_schoolbook_mul_wide(&mut b0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
    b0.extend_from_slice(&[
        0x20, 9, 0x20, 2, 0x7c, 0x21, 13, 0x42, 1, 0x42, 0, 0x20, 13, 0x20, 9, 0x54, 0x1b, 0x21,
        14, 0x20, 13, 0x21, 11, 0x20, 10, 0x20, 14, 0x7c, 0x21, 12,
    ]);
    b0.extend_from_slice(&[0x42, 10, 0x21, 2]);
    emit_schoolbook_mul_wide(&mut b0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
    b0.extend_from_slice(&[
        0x20, 11, 0x20, 9, 0x85, 0x20, 12, 0x20, 10, 0x85, 0x42, 7, 0x89, 0x85, 0x21, 11, 0x20, 11,
        0x20, 11, 0x42, 32, 0x88, 0x85, 0xa7,
    ]);

    // f1: `widen_reduce(n: i32) -> i32` (U32ZextSum + U32XorZextSum on NEON `uaddlp`)
    let mut b1 = Vec::new();
    b1.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 1, 0x41,
        2, 0x74, 0x20, 1, 0x41,
    ]);
    leb_i32(&mut b1, 0x7f4a_7c15u32 as i32);
    b1.extend_from_slice(&[0x6c, 0x41]);
    leb_i32(&mut b1, 0x8000_0005u32 as i32);
    b1.extend_from_slice(&[
        0x73, 0x36, 2, 0x80, 0x20, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    b1.extend_from_slice(&[0x20, 0, 0x41]);
    leb_i32(&mut b1, 0x9e37_79b1u32 as i32);
    b1.extend_from_slice(&[0x6c, 0x41]);
    leb_i32(&mut b1, 0x8000_0001u32 as i32);
    b1.extend_from_slice(&[0x72, 0x21, 2]);
    // U32ZextSum
    b1.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x42, 17, 0x21, 3, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 3, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x20, 0xad, 0x7c, 0x21, 3, 0x20, 1,
        0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // U32XorZextSum
    b1.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x42, 29, 0x21, 4, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 4, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x20, 0x20, 2, 0x73, 0xad, 0x7c, 0x21,
        4, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    b1.extend_from_slice(&[
        0x20, 3, 0x20, 4, 0x42, 5, 0x89, 0x85, 0x21, 3, 0x20, 3, 0x20, 3, 0x42, 32, 0x88, 0x85,
        0xa7,
    ]);

    let pairs: [(u64, u64); 4] = [
        (0, 0),
        (u64::MAX, u64::MAX),
        (0x8000_0000_ffff_ffff, 0xdead_beef_cafe_babe),
        (0x1122_3344_5566_7788, 0x99aa_bbcc_ddee_ff01),
    ];
    let mut data_payload = vec![1, 0, 0x41, 0, 0x0b];
    leb_u32(&mut data_payload, (pairs.len() * 16) as u32);
    for (a, b) in pairs {
        data_payload.extend_from_slice(&a.to_le_bytes());
        data_payload.extend_from_slice(&b.to_le_bytes());
    }

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[("mul_wide", 0, 0), ("widen_reduce", 0, 1), ("memory", 2, 0)]),
        code_sec(&[
            enc_body(&[(14, 0x7e)], &b0),
            enc_body(&[(2, 0x7f), (2, 0x7e)], &b1),
        ]),
        section(11, &data_payload),
    ]);

    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            optimize: true,
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("aarch64_wave_b", &img.elf);
    let calls = [
        ("mul_wide", Value::I32(0)),
        ("mul_wide", Value::I32(1)),
        ("mul_wide", Value::I32(2)),
        ("mul_wide", Value::I32(3)),
        ("widen_reduce", Value::I32(0)),
        ("widen_reduce", Value::I32(1)),
        ("widen_reduce", Value::I32(3)),
        ("widen_reduce", Value::I32(4)),
        ("widen_reduce", Value::I32(5)),
        ("widen_reduce", Value::I32(15)),
        ("widen_reduce", Value::I32(16)),
        ("widen_reduce", Value::I32(17)),
        ("widen_reduce", Value::I32(33)),
    ];
    assert_aarch64_image_matches_oracle("aarch64 wave b", &wasm, &calls, 16, &img);
}

#[test]
fn aarch64_byte_mask32_neon_parity_and_squid_cold_tail() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_u32, section, type_sec, wasm_module,
    };
    let push_simd = |out: &mut Vec<u8>, op: u32| {
        out.push(0xfd);
        leb_u32(out, op);
    };
    let push_v128_load = |out: &mut Vec<u8>, off: u32| {
        out.push(0xfd);
        out.push(0x00);
        out.push(0x00);
        leb_u32(out, off);
    };
    // f0 (marked cold): x + 99
    let f0 = [0x20, 0, 0x41, 0xe3, 0x00, 0x6a];
    // f1 (hot 2-stream Avx2ByteMask32 lowered to NEON):
    //   param p: i32 -> scans [p..p+32] == b'A' min_u [p+3..p+35] == b'Z'
    let mut f1 = Vec::new();
    f1.extend_from_slice(&[0x41, b'A']);
    push_simd(&mut f1, 0x0f);
    f1.extend_from_slice(&[0x21, 1]);
    f1.extend_from_slice(&[0x41, b'Z']);
    push_simd(&mut f1, 0x0f);
    f1.extend_from_slice(&[0x21, 2]);
    // lo
    f1.extend_from_slice(&[0x20, 0]);
    push_v128_load(&mut f1, 0);
    f1.extend_from_slice(&[0x20, 1]);
    push_simd(&mut f1, 0x23);
    f1.extend_from_slice(&[0x20, 0]);
    push_v128_load(&mut f1, 3);
    f1.extend_from_slice(&[0x20, 2]);
    push_simd(&mut f1, 0x23);
    push_simd(&mut f1, 0x77);
    push_simd(&mut f1, 0x64);
    // hi
    f1.extend_from_slice(&[0x20, 0]);
    push_v128_load(&mut f1, 16);
    f1.extend_from_slice(&[0x20, 1]);
    push_simd(&mut f1, 0x23);
    f1.extend_from_slice(&[0x20, 0]);
    push_v128_load(&mut f1, 19);
    f1.extend_from_slice(&[0x20, 2]);
    push_simd(&mut f1, 0x23);
    push_simd(&mut f1, 0x77);
    push_simd(&mut f1, 0x64);
    f1.extend_from_slice(&[0x41, 16, 0x74, 0x72]);

    let mut mem_init = vec![b'x'; 80];
    for &i in &[0usize, 5, 15, 16, 22, 31, 33] {
        mem_init[i] = b'A';
    }
    for &i in &[3usize, 8, 18, 19, 25, 34, 36] {
        mem_init[i] = b'Z';
    }
    let mut data_payload = vec![1, 0, 0x41, 0, 0x0b];
    leb_u32(&mut data_payload, mem_init.len() as u32);
    data_payload.extend_from_slice(&mem_init);
    let mut cold_payload = Vec::new();
    let cname = b"squid:cold";
    leb_u32(&mut cold_payload, cname.len() as u32);
    cold_payload.extend_from_slice(cname);
    cold_payload.extend_from_slice(&[1, 1, 0]); // v1, 1 func: f0

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        section(5, &[1, 1, 1, 2]),
        export_sec(&[("cold_fn", 0, 0), ("scan2", 0, 1), ("memory", 2, 0)]),
        code_sec(&[enc_body(&[], &f0), enc_body(&[(2, 0x7b)], &f1)]),
        section(11, &data_payload),
        section(0, &cold_payload),
    ]);

    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            optimize: true,
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("aarch64_bytemask32_cold", &img.elf);
    let calls = [
        ("cold_fn", Value::I32(10)),
        ("scan2", Value::I32(0)),
        ("scan2", Value::I32(1)),
        ("scan2", Value::I32(2)),
        ("scan2", Value::I32(65501)), // exact boundary: 65501 + 3 + 32 == 65536
        ("scan2", Value::I32(65502)), // OOB trap: 65502 + 3 + 32 == 65537
    ];
    assert_aarch64_image_matches_oracle("aarch64 bytemask32 + cold", &wasm, &calls, 16, &img);
}

#[test]
fn aarch64_pure_worker_export_disasm_and_symbols() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, section, type_sec, wasm_module,
    };
    let table_p = vec![1, 0x70, 0x01, 2, 2];
    let elem_p = vec![1, 0x00, 0x41, 0, 0x0b, 2, 0, 1];
    // f0: (i32×4)->i32 => a + b + c + d
    let f0 = vec![0x20, 0, 0x20, 1, 0x6a, 0x20, 2, 0x6a, 0x20, 3, 0x6a];
    // f1: (i64×4)->i64 => a + b + c + d
    let f1 = vec![0x20, 0, 0x20, 1, 0x7c, 0x20, 2, 0x7c, 0x20, 3, 0x7c];
    let wasm = wasm_module(&[
        type_sec(&[
            (&[0x7f, 0x7f, 0x7f, 0x7f], &[0x7f]),
            (&[0x7e, 0x7e, 0x7e, 0x7e], &[0x7e]),
        ]),
        func_sec(&[0, 1]),
        section(4, &table_p),
        section(5, &[1, 1, 1, 2]),
        export_sec(&[("memory", 2, 0)]),
        section(9, &elem_p),
        code_sec(&[enc_body(&[], &f0), enc_body(&[], &f1)]),
    ]);
    for guard_pages in [false, true] {
        let img = compile_wasm_to_aarch64_for_test(
            &wasm,
            &A64CompileOptions {
                target: X64Target::BlotCdylib,
                optimize: true,
                guard_pages,
                ..Default::default()
            },
        )
        .expect("aarch64 pure worker cdylib compile failed");
        assert!(
            img.export_vaddrs
                .iter()
                .any(|(name, _)| name == "blot_aot_call_pure_worker"),
            "missing blot_aot_call_pure_worker export (guard_pages={guard_pages})"
        );
        verify_disasm_aarch64(
            if guard_pages {
                "a64_pure_worker_guard"
            } else {
                "a64_pure_worker_noguard"
            },
            &img.elf,
        );
    }
}

const COPY_DIRS: [(u8, u8); 7] = [(0, 0), (0, 1), (0, 2), (2, 0), (2, 1), (2, 2), (3, 2)];

fn host_views_module() -> Vec<u8> {
    use crate::x64::tests_unit::{
        code_sec, enc_body, enc_str, export_sec, func_sec, section, type_sec, wasm_module,
    };
    let mut imports = vec![2];
    for (module, name) in [("env", "inspect"), ("squid:par", "dispatch")] {
        enc_str(&mut imports, module);
        enc_str(&mut imports, name);
        imports.extend([0, 0]);
    }
    let mut exports = vec![
        ("memory".to_owned(), 2, 0),
        ("squid:host_ro".into(), 2, 1),
        ("squid:host_rw".into(), 2, 2),
        ("squid:host_rw_second".into(), 2, 3),
        ("squid:host_ro_second".into(), 2, 4),
    ];
    // Wasm index 2 is the real four-argument worker installed in table slot 0.
    let mut bodies = vec![enc_body(&[], &[0x20, 0])];
    let mut add = |name: &str, body: &[u8]| {
        exports.push((name.into(), 0, bodies.len() as u32 + 2));
        bodies.push(enc_body(
            if name == "sum" { &[(1, 0x7f)] } else { &[] },
            body,
        ));
    };
    add("inspect", &[0x20, 0, 0x10, 0]);
    add("dispatch", &[0x20, 0, 0x10, 1]);
    // The host supplies dst/src offsets in mem0 words 0 and 1, and length as an argument.
    let offsets = [0x41, 0, 0x28, 2, 0, 0x41, 4, 0x28, 2, 0];
    for (dst, src) in COPY_DIRS {
        let mut op = offsets.to_vec();
        op.extend([0x20, 0, 0xfc, 10, dst, src, 0x20, 0]);
        add(&format!("copy{dst}{src}"), &op);
    }
    add(
        "fill",
        &[0x41, 0, 0x28, 2, 0, 0x41, 33, 0x20, 0, 0xfc, 11, 2, 0x20, 0],
    );
    // Write and read back 32 bits at the requested byte offset in RW.
    add(
        "scalar",
        &[
            0x20, 0, 0x41, 42, 0x36, 0x42, 2, 0, 0x20, 0, 0x28, 0x42, 2, 0,
        ],
    );
    add(
        "vector",
        &[
            0x20, 0, 0x41, 0, 0xfd, 0, 0x40, 1, 0, 0xfd, 11, 0x40, 2, 0, 0x20, 0, 0xfd, 0, 0x40, 2,
            0, 0xfd, 0x16, 15,
        ],
    );
    // Replace lane 3 with RO[1], store just that lane to RW, read it back.
    add(
        "lane",
        &[
            0x20, 0, 0x41, 1, 0x41, 0, 0xfd, 0, 0x40, 2, 0, 0xfd, 0x54, 0x40, 1, 0, 3, 0xfd, 0x58,
            0x40, 2, 0, 3, 0x20, 0, 0x2d, 0x40, 2, 0,
        ],
    );
    // Sum a descending prefix of RO bytes. The view can be rebound between calls.
    add(
        "sum",
        &[
            0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 0, 0x45, 0x0d, 1, 0x20, 0, 0x41, 1,
            0x6b, 0x22, 0, 0x2d, 0x40, 1, 0, 0x20, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x20, 1,
        ],
    );
    add("size", &[0x3f, 2]);
    let mut types = vec![0; bodies.len()];
    types[0] = 1;
    let exports: Vec<_> = exports
        .iter()
        .map(|(n, k, i)| (n.as_str(), *k, *i))
        .collect();
    wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7f; 4], &[0x7f])]),
        section(2, &imports),
        func_sec(&types),
        section(4, &[1, 0x70, 1, 1, 1]),
        section(5, &[5, 1, 1, 3, 1, 0, 1, 1, 0, 1, 1, 0, 1, 1, 0, 1]),
        export_sec(&exports),
        section(9, &[1, 0, 0x41, 0, 0x0b, 1, 2]),
        code_sec(&bodies),
    ])
}

#[test]
fn aarch64_host_view_bind_access_and_dispatch() {
    use crate::x64::{OFF_IN_CALL, TRAP_HOST, TRAP_OOB};
    let wasm = host_views_module();
    for hardened in [false, true] {
        let img = compile_wasm_to_aarch64_for_test(
            &wasm,
            &A64CompileOptions {
                spectre_mitigations: hardened,
                ..Default::default()
            },
        )
        .unwrap();
        let mut indexed_byte = super::asm::A64Asm::new();
        indexed_byte.ldrb_reg(
            super::asm::Reg::X0,
            super::asm::Reg::X22,
            super::asm::Reg::X16,
            false,
        );
        let load = u32::from_le_bytes(indexed_byte.code.try_into().unwrap());
        assert!(
            img.text
                .as_chunks::<4>()
                .0
                .iter()
                .any(|&word| u32::from_le_bytes(word) & !31 == load),
            "RO byte loop must use its cached base and checked index"
        );
        let exp: BTreeMap<_, _> = img.export_vaddrs.iter().cloned().collect();
        let mut vm = A64Vm::new(&img);
        let trap = vm.alloc_seg(8);
        let result = vm.alloc_seg(8);
        let name_buf = vm.alloc_seg(32);
        let ac = vm.alloc_seg(32);
        let call = |vm: &mut A64Vm, name: &str, args: &[u64]| {
            vm.x[..args.len()].copy_from_slice(args);
            vm.run_until_ret(exp[name], 500_000)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            vm.x[0]
        };
        let callback = vm.alloc_seg(16);
        let mut stub = super::asm::A64Asm::new();
        stub.movz(false, super::asm::Reg::X0, 0, 0);
        stub.ret();
        vm.write_bytes(callback, &stub.code).unwrap();
        let ctx = call(&mut vm, "blot_aot_new", &[0, callback, 0, trap]);
        assert_ne!(ctx, 0);
        let mem = vm.read_u64(ctx + OFF_MEM_BASE as u64).unwrap();
        let buf = vm.alloc_seg(128);
        let ro = "blot_aot_bind_ro_memory";
        let rw = "blot_aot_bind_rw_memory";
        for (api, i) in [(ro, 1), (rw, 2)] {
            assert_eq!(call(&mut vm, api, &[ctx, i, mem + 65536, 1]), 1);
            assert_eq!(call(&mut vm, api, &[ctx, i, u64::MAX - 1, 4]), 1);
        }
        assert_eq!(call(&mut vm, ro, &[ctx, 1, buf, 32]), 0);
        assert_eq!(call(&mut vm, rw, &[ctx, 2, buf + 32, 32]), 0);
        assert_eq!(call(&mut vm, rw, &[ctx, 3, buf + 64, 32]), 0);
        assert_eq!(call(&mut vm, rw, &[ctx, 2, buf + 31, 4]), 1);
        assert_eq!(call(&mut vm, rw, &[ctx, 2, buf + 63, 4]), 1);
        assert_eq!(call(&mut vm, ro, &[ctx, 1, buf + 31, 4]), 1);
        vm.write_bytes(ac, &ctx.to_le_bytes()).unwrap();
        let guest = |vm: &mut A64Vm, name: &str, arg| {
            vm.write_bytes(name_buf, name.as_bytes()).unwrap();
            vm.x[..6].copy_from_slice(&[ctx, name_buf, name.len() as u64, arg, result, trap]);
            vm.run_until_ret(exp["blot_aot_call_export"], 500_000)
                .unwrap();
            (vm.x[0], vm.read_u64(result).unwrap())
        };
        let bases = [mem, buf, buf + 32, buf + 64];
        for (dst, src) in COPY_DIRS {
            let from = bases[src as usize] + 8;
            let to = bases[dst as usize] + 10;
            let data: Vec<u8> = (0..20).collect();
            vm.write_bytes(from, &data).unwrap();
            vm.write_bytes(mem, &[10, 0, 0, 0, 8, 0, 0, 0]).unwrap();
            let name = format!("copy{dst}{src}");
            assert_eq!(guest(&mut vm, &name, 20).0, 0);
            assert_eq!(vm.read_bytes(to, 20).unwrap(), data);
            vm.write_bytes(mem + 4, &u32::MAX.to_le_bytes()).unwrap();
            assert_eq!(guest(&mut vm, &name, 20).0, 1);
            assert_eq!(vm.read_bytes(trap, 1).unwrap(), [TRAP_OOB]);
            assert_eq!(vm.read_bytes(to, 20).unwrap(), data);
        }
        vm.write_bytes(mem, &0u32.to_le_bytes()).unwrap();
        assert_eq!(guest(&mut vm, "fill", 32).0, 0);
        assert_eq!(vm.read_bytes(buf + 32, 32).unwrap(), [33; 32]);
        assert_eq!(guest(&mut vm, "fill", 33).0, 1);
        assert_eq!(guest(&mut vm, "scalar", 28), (0, 42));
        assert_eq!(guest(&mut vm, "scalar", 29).0, 1);
        vm.write_bytes(buf, &[7; 32]).unwrap();
        assert_eq!(guest(&mut vm, "vector", 16), (0, 7));
        assert_eq!(guest(&mut vm, "lane", 31), (0, 7));
        assert_eq!(guest(&mut vm, "sum", 32), (0, 224));
        assert_eq!(guest(&mut vm, "sum", 33).0, 1);
        assert_eq!(guest(&mut vm, "dispatch", 0).0, 2);
        assert_eq!(vm.read_bytes(trap, 1).unwrap(), [TRAP_HOST]);
        for i in [2, 3] {
            assert_eq!(call(&mut vm, "blot_aot_unbind_rw_memory", &[ctx, i]), 0);
        }
        assert_eq!(call(&mut vm, rw, &[ctx, 2, 0, 0]), 0);
        vm.write_bytes(ctx + OFF_IN_CALL as u64, &[1]).unwrap();
        assert_eq!(
            call(
                &mut vm,
                "blot_aot_call_pure_worker",
                &[ac, 0, buf, result, trap]
            ),
            2
        );
        assert_eq!(vm.read_bytes(trap, 1).unwrap(), [TRAP_HOST]);
        assert_eq!(call(&mut vm, "blot_aot_unbind_rw_memory", &[ctx, 2]), 1);
        vm.write_bytes(ctx + OFF_IN_CALL as u64, &[0]).unwrap();
        assert_eq!(call(&mut vm, "blot_aot_unbind_rw_memory", &[ctx, 2]), 0);
        vm.write_bytes(ctx + OFF_IN_CALL as u64, &[1]).unwrap();
        assert_eq!(
            call(
                &mut vm,
                "blot_aot_call_pure_worker",
                &[ac, 0, buf, result, trap]
            ),
            0
        );
        vm.write_bytes(ctx + OFF_IN_CALL as u64, &[0]).unwrap();
        assert_eq!(call(&mut vm, "blot_aot_unbind_ro_memory", &[ctx, 1]), 0);
        assert_eq!(guest(&mut vm, "dispatch", 0).0, 0);
        assert_eq!(guest(&mut vm, "sum", 1).0, 1);
    }
}

#[test]
fn aarch64_nested_forwarding_allocation_size_and_context_restore() {
    use crate::x64::gc_rt::{GC_OFF_ALLOC_LIMIT, GC_OFF_ALLOC_PTR, GC_OFF_STACK_CHAIN};
    use crate::x64::tests_unit::{
        code_sec, enc_str, export_sec, func_sec, leb_u32, section, wasm_module,
    };
    use crate::x64::{
        OFF_MEM_RESERVE_BYTES, OFF_STORE_CANON_MAP, OFF_STORE_FUNC_REFS, OFF_STORE_PTR,
        STORE_OFF_GC_COLLECT_FN, STORE_OFF_HOST_CALL_FN, StoreContextRestore,
    };
    fn body(n: u8, target: u8, calls: usize) -> Vec<u8> {
        let mut b = vec![1, n, 0x63, 0]; // n locals of type (ref null 0)
        for i in 0..n {
            b.extend([0x41, i + 1, 0xfb, 0, 0, 0x21, i]); // local[i] = struct.new(i+1)
        }
        b.extend([0x41, 0]);
        for _ in 0..calls {
            b.extend([0x10, target, 0x6a]);
        }
        for i in 0..n {
            b.extend([0x20, i, 0xfb, 2, 0, 0, 0x6a]);
        }
        b.push(0x0b);
        let mut out = Vec::new();
        leb_u32(&mut out, b.len() as u32);
        out.extend(b);
        out
    }
    let mut imports = vec![1];
    enc_str(&mut imports, "env");
    enc_str(&mut imports, "collect");
    imports.extend([0, 1]);
    let mut secs = vec![
        section(1, &[2, 0x5f, 1, 0x7f, 0, 0x60, 0, 1, 0x7f]),
        section(2, &imports),
        func_sec(&[1, 1]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[("run", 0, 1)]),
        code_sec(&[body(6, 2, 1), body(5, 0, 8)]),
    ];
    let wasm = wasm_module(&secs);
    let mut hint = Vec::new();
    enc_str(&mut hint, "squid:cold");
    hint.extend([1, 2, 1, 2]);
    secs.push(section(0, &hint));
    let cold = wasm_module(&secs);
    let mut sizes = Vec::new();
    for (input, size, restore) in [
        (&wasm, false, StoreContextRestore::Inline),
        (&wasm, true, StoreContextRestore::Inline),
        (&cold, false, StoreContextRestore::Inline),
        (&wasm, true, StoreContextRestore::Shared),
    ] {
        let img = compile_wasm_to_aarch64_for_test(
            input,
            &A64CompileOptions {
                target: X64Target::StoreCdylib,
                optimize: false,
                optimize_for_size: size,
                store_context_restore: restore,
                ..Default::default()
            },
        )
        .unwrap();
        sizes.push(img.text.len());
        let mut vm = A64Vm::new(&img);
        let desc = vm.alloc_seg(96);
        vm.x[0] = desc;
        vm.run_until_ret(img.export_vaddrs[0].1, 1000).unwrap();
        let code = vm.read_u64(desc + 16).unwrap();
        let hdr = vm.read_u64(desc + 32).unwrap();
        assert_eq!(vm.read_u32(hdr + 4).unwrap(), 3);
        let mut maps = BTreeMap::new();
        for i in 0..vm.read_u32(hdr).unwrap() {
            let at = hdr + 16 + 16 * u64::from(i);
            let pc = code + u64::from(vm.read_u32(at).unwrap());
            maps.insert(
                pc,
                (
                    vm.read_u32(at + 4).unwrap(),
                    vm.read_u32(at + 8).unwrap(),
                    vm.read_u32(at + 12).unwrap(),
                ),
            );
        }
        let slots = hdr + u64::from(vm.read_u32(hdr + 12).unwrap());
        let target = |vm: &A64Vm, off| {
            let table = vm.read_u64(desc + off).unwrap();
            table.wrapping_add_signed(i64::from(vm.read_u32(table).unwrap() as i32))
        };
        let entry = target(&vm, 72);
        let tramp = target(&vm, 80);
        let state = vm.alloc_seg(4096);
        let ctx = vm.alloc_seg(4096);
        let host_ctx = vm.alloc_seg(64);
        let refs = vm.alloc_seg(32);
        let funcref = vm.alloc_seg(32);
        let mem_desc = vm.alloc_seg(32);
        let canon = vm.alloc_seg(16);
        let heap = vm.alloc_seg(4096);
        let gc = vm.alloc_seg(8);
        let host = vm.alloc_seg(8);
        for (addr, v) in [
            (ctx + OFF_STORE_PTR as u64, state),
            (ctx + OFF_STORE_CANON_MAP as u64, canon),
            (ctx + OFF_STORE_FUNC_REFS as u64, refs),
            (refs, funcref),
            (funcref, tramp),
            (funcref + 8, host_ctx),
            (ctx + OFF_MEM_RESERVE_BYTES as u64, mem_desc),
            (host_ctx + 16, state),
            (host_ctx + 24, mem_desc),
            (state + GC_OFF_ALLOC_PTR as u64, heap),
            (state + GC_OFF_ALLOC_LIMIT as u64, heap),
            (state + STORE_OFF_HOST_CALL_FN as u64, host),
            (state + STORE_OFF_GC_COLLECT_FN as u64, gc),
        ] {
            vm.write_bytes(addr, &v.to_le_bytes()).unwrap();
        }
        let mut moved = Vec::new();
        let mut host_calls = 0;
        let mut nested_bits = 0;
        let mut spill_roots = 0;
        vm.x[18] = 0x1234_5678;
        vm.x[28] = ctx;
        vm.x[30] = RET_SENTINEL;
        vm.pc = entry;
        for _ in 0..50_000 {
            if vm.pc == RET_SENTINEL {
                break;
            }
            if vm.pc != gc && vm.pc != host {
                vm.step().unwrap();
                continue;
            }
            let mut ret = if vm.pc == gc {
                vm.x[2]
            } else {
                host_calls += 1;
                let chain = vm.read_u64(state + GC_OFF_STACK_CHAIN as u64).unwrap();
                vm.read_u64(chain + 16).unwrap()
            };
            let mut save: [u64; 5] = std::array::from_fn(|i| ret - 16 - 8 * i as u64);
            let mut roots = Vec::new();
            let mut depth = 0;
            while let Some(&(frame, first, packed)) = maps.get(&vm.read_u64(ret).unwrap()) {
                let sp = ret + 8;
                let live = (packed >> 22) & 31;
                if depth > 0 {
                    nested_bits |= live;
                }
                let count = packed & 0x3f_ffff;
                spill_roots += count;
                for i in 0..count {
                    roots.push(
                        sp + u64::from(vm.read_u32(slots + 4 * u64::from(first + i)).unwrap()),
                    );
                }
                ret = sp + u64::from(frame);
                let mut pos = 0;
                for (i, addr) in save.iter_mut().enumerate() {
                    if live & (1 << i) != 0 {
                        roots.push(*addr);
                    }
                    if (packed >> 27) & (1 << i) != 0 {
                        *addr = ret - 16 - 8 * pos;
                        pos += 1;
                    }
                }
                depth += 1;
            }
            if vm.pc == host {
                assert_eq!(depth, 2);
            }
            let mut forwarding = BTreeMap::new();
            for addr in roots {
                let old = vm.read_u64(addr).unwrap();
                if old == 0 {
                    continue;
                }
                let new = *forwarding.entry(old).or_insert_with(|| {
                    assert!(!moved.contains(&old), "observed an unforwarded pointer");
                    let bytes = vm.read_bytes(old, 16).unwrap().to_vec();
                    let new = vm.alloc_seg(16);
                    vm.write_bytes(new, &bytes).unwrap();
                    vm.write_bytes(old, &[0; 16]).unwrap();
                    moved.push(old);
                    new
                });
                vm.write_bytes(addr, &new.to_le_bytes()).unwrap();
            }
            if vm.pc == gc {
                let limit = vm.read_u64(state + GC_OFF_ALLOC_PTR as u64).unwrap() + vm.x[1];
                vm.write_bytes(state + GC_OFF_ALLOC_LIMIT as u64, &limit.to_le_bytes())
                    .unwrap();
            } else {
                vm.write_bytes(vm.x[3], &1u64.to_le_bytes()).unwrap();
            }
            vm.x[0] = 0;
            vm.pc = vm.x[30];
        }
        assert_eq!(vm.pc, RET_SENTINEL);
        assert_eq!(vm.x[16], 0);
        assert_eq!(vm.x[0], 21 + 15 + 8);
        assert_eq!(host_calls, 8);
        assert_eq!(nested_bits, 31);
        assert!(spill_roots > 0);
        assert_eq!(vm.x[18], 0x1234_5678);
    }
    eprintln!(
        "AArch64 nested fixture .text bytes (inline, size, cold, size+shared restore): {sizes:?}"
    );
    assert!(sizes[1] < sizes[0]);
    assert_eq!(sizes[2], sizes[1]);
    assert!(sizes[3] < sizes[1]);
}

#[test]
fn aarch64_fp_linear_density_avoids_spilling_short_fp_chains() {
    use super::regalloc::{A64Loc, allocate};
    use crate::x64::{
        ir::lower_wasm_to_ir,
        module::admit_x64_module,
        tests_unit::{enc_body, export_sec, func_sec, section, wasm_module},
        verify::verify_ir,
    };
    // Keep 32 FP inputs live across three independent multiply/add chains.
    let mut body: Vec<u8> = Vec::new();
    // Params: l0..l31 = 32 f32 values. Compute 3 dot-product sums using l0..l11 against l12..l15,
    // then add all 16 original params at the end so every param stays live across the chain.
    // sum0 = l0*l12 + l1*l13 + l2*l14 + l3*l15
    // sum1 = l4*l12 + l5*l13 + l6*l14 + l7*l15
    // sum2 = l8*l12 + l9*l13 + l10*l14 + l11*l15
    for base in [0u8, 4, 8] {
        body.extend_from_slice(&[
            0x20,
            base,
            0x20,
            12,
            0x94, // f32.mul
            0x20,
            base + 1,
            0x20,
            13,
            0x94,
            0x92, // f32.add
            0x20,
            base + 2,
            0x20,
            14,
            0x94,
            0x92,
            0x20,
            base + 3,
            0x20,
            15,
            0x94,
            0x92,
            0x21,
            32 + (base / 4), // local.set sum_k
        ]);
    }
    // Keep all 32 params live past the chains by folding them into the return value.
    body.extend_from_slice(&[0x20, 32, 0x20, 33, 0x92, 0x20, 34, 0x92]);
    for p in 0..32u8 {
        body.extend_from_slice(&[0x20, p, 0x92]);
    }

    let mut ty_body = vec![1u8, 0x60, 32];
    ty_body.extend(std::iter::repeat_n(0x7du8, 32));
    ty_body.extend_from_slice(&[1, 0x7d]);
    let mut code = vec![1u8];
    code.extend_from_slice(&enc_body(&[(3, 0x7d)], &body));
    let wasm = wasm_module(&[
        section(1, &ty_body),
        func_sec(&[0]),
        export_sec(&[("compose", 0, 0)]),
        section(10, &code),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let mut ir = lower_wasm_to_ir(val.decoded(), &module, 0).unwrap();
    let effects =
        crate::x64::opt::compute_module_effects(std::slice::from_ref(&ir), &module, None).unwrap();
    crate::x64::opt::optimize_func_stage2(&mut ir, &module, &effects, None).unwrap();
    verify_ir(&ir, &module).unwrap();

    let alloc = allocate(&ir, None).unwrap();
    assert!(
        ir.params
            .iter()
            .any(|v| matches!(alloc.locs[v.0 as usize], A64Loc::Spill(_)))
    );
    for v in ir
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter_map(|i| i.res)
    {
        if ir.val_tys[v.0 as usize].is_fp() {
            assert!(matches!(alloc.locs[v.0 as usize], A64Loc::Fp(_)));
        }
    }
}

#[test]
fn aarch64_store_checked_outlines_execute_and_preserve_gc_pcs() {
    use crate::x64::gc_rt::{GC_OFF_ALLOC_LIMIT, GC_OFF_ALLOC_PTR};
    use crate::x64::tests_unit::{code_sec, enc_body, export_sec, func_sec, section, wasm_module};
    use crate::x64::{
        NativeOutlineFunction, NativeOutlinePlan, NativeOutlineSite, NativeStartupFunction,
        NativeStartupPlan, OFF_STORE_CANON_MAP, OFF_STORE_PTR, STORE_OFF_GC_COLLECT_FN,
    };
    let mut ops = vec![0x20, 0, 0x45, 0x04, 0x40, 0x41, 7, 0x0f, 0x0b, 0x20, 0];
    for i in 0..16 {
        ops.extend_from_slice(&[0x20, 0, if i % 2 == 0 { 0x6a } else { 0x73 }]);
    }
    let leaf = enc_body(&[], &ops);
    ops.extend_from_slice(&[0xfb, 0, 0, 0xfb, 2, 0, 0]);
    let body = enc_body(&[], &ops);
    let wasm = wasm_module(&[
        section(1, &[2, 0x5f, 1, 0x7f, 0, 0x60, 1, 0x7f, 1, 0x7f]),
        func_sec(&[1, 1, 1]),
        export_sec(&[("a", 0, 0), ("b", 0, 1), ("leaf", 0, 2)]),
        code_sec(&[body.clone(), body, leaf]),
    ]);
    let opts = A64CompileOptions {
        target: X64Target::StoreCdylib,
        optimize: false,
        ..Default::default()
    };
    let order = [1, 2, 0];
    let baseline = |plan| {
        super::compile_wasm_to_aarch64_so_with_startup_layout(&wasm, &opts, &order, plan).unwrap()
    };
    let (_, original) = baseline(None);
    let startup = NativeStartupPlan::new(
        crate::sha256::digest(&wasm),
        (0..2)
            .map(|id| NativeStartupFunction {
                defined_ordinal: id,
                block_count: original.functions[id as usize].blocks.len() as u32,
                hot_blocks: vec![0],
            })
            .collect(),
        true,
    )
    .unwrap();
    let engine = Engine::new(Config {
        features: x64_validate_features(),
        limits: x64_validate_limits(),
    })
    .unwrap();
    let mut store = Store::new(&engine);
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &engine.compile(&wasm).unwrap())
        .unwrap();
    for plan in [None, Some(&startup)] {
        let (base, before) = baseline(plan);
        let mut functions = Vec::new();
        let mut expected = Vec::new();
        for f in &before.functions {
            let mut raw = Vec::new();
            for frag in std::iter::once(&f.entry).chain(&f.cold) {
                raw.extend(
                    base[frag.clone()]
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|w| u32::from_le_bytes(*w)),
                );
            }
            // Recover this fixture's pre-link BL and cross-fragment transfer placeholders.
            for i in 0..raw.len() {
                if raw[i] >> 26 == 0b100101 {
                    raw[i] = 0x9400_0000;
                }
                if raw[i] >> 26 == 0b000101 && raw.get(i + 1..i + 3) == Some(&[0xd503201f; 2]) {
                    raw[i..i + 3].copy_from_slice(&[0x90000018, 0x91000318, 0xd61f0300]);
                }
            }
            let start = raw
                .windows(12)
                .position(|w| {
                    w.iter()
                        .all(|v| matches!(v & 0x7fe0_fc00, 0x0b00_0000 | 0x4a00_0000 | 0x2a00_0000))
                })
                .unwrap_or_else(|| panic!("missing arithmetic sequence: {raw:x?}"));
            if f.defined_ordinal == 0 {
                expected = raw[start..start + 12]
                    .iter()
                    .flat_map(|w| w.to_le_bytes())
                    .collect();
            }
            functions.push(NativeOutlineFunction {
                defined_ordinal: f.defined_ordinal,
                body_sha256: crate::sha256::digest(
                    &raw.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<_>>(),
                ),
                sites: vec![NativeOutlineSite {
                    start: (4 * start) as u32,
                    end: (4 * (start + 12)) as u32,
                    group: 17,
                }],
            });
        }
        let leaf = functions.pop().unwrap();
        let outline = NativeOutlinePlan::new(functions.clone()).unwrap();
        let compile = |o: &NativeOutlinePlan| {
            super::compile_wasm_to_aarch64_so_with_startup_layout_and_outline(
                &wasm, &opts, &order, o, plan,
            )
        };
        let (elf, map) = compile(&outline).unwrap();
        if plan.is_none() {
            assert_eq!(
                super::compile_wasm_to_aarch64_so_with_layout_and_outline(
                    &wasm, &opts, &order, &outline
                )
                .unwrap(),
                elf
            );
            for (edit, reason) in [
                (0, "digest"),
                (1, "aligned"),
                (2, "unsaved LR"),
                (3, "conflicting"),
            ] {
                let mut bad = functions.clone();
                match edit {
                    0 => bad[0].body_sha256[0] ^= 1,
                    1 => bad[0].sites[0].start += 1,
                    2 => bad[1] = leaf.clone(),
                    _ => {
                        bad[1].sites[0].start += 4;
                        bad[1].sites[0].end += 4;
                    }
                }
                assert!(
                    compile(&NativeOutlinePlan::new(bad).unwrap())
                        .unwrap_err()
                        .to_string()
                        .contains(reason)
                );
            }
        }
        let text = elf_section_range(&elf, b".text");
        let text_before = elf_section_range(&base, b".text").len();
        eprintln!(
            "AArch64 outline split={} .text {} -> {} bytes",
            plan.is_some(),
            text_before,
            text.len()
        );
        assert!(text.len() < text_before);
        let thunk = text.end - expected.len() - 4;
        assert_eq!(elf[thunk..text.end - 4], expected);
        assert_eq!(elf[text.end - 4..text.end], 0xd65f03c0u32.to_le_bytes());
        for (di, f) in map.functions[..2].iter().enumerate() {
            let pc = functions[di].sites[0].start as usize;
            let at = if let Some(cold) = &f.cold {
                assert!(pc >= before.functions[di].entry.len());
                cold.start + pc - before.functions[di].entry.len()
            } else {
                f.entry.start + pc
            };
            let word = u32::from_le_bytes(elf[at..at + 4].try_into().unwrap());
            assert_eq!(word >> 26, 0b100101);
            assert_eq!(at + ((word & 0x03ffffff) as usize) * 4, thunk);
            assert!(f.blocks.iter().any(|r| r.contains(&at)));
        }
        let ro = elf_section_range(&elf, b".rodata");
        let sym = elf_section_range(&elf, b".dynsym").start + 32;
        let descriptor = u64::from_le_bytes(elf[sym..sym + 8].try_into().unwrap());
        let img = A64CompiledImage {
            text_vaddr: text.start as u64,
            text: elf[text].to_vec(),
            rodata_vaddr: ro.start as u64,
            rodata: elf[ro].to_vec(),
            elf,
            export_vaddrs: vec![("wt_store_get_desc".into(), descriptor)],
            entry_vaddr: None,
            inc_reused_funcs: 0,
        };
        let (_, _, guest, end, header, _) =
            verify_store_elf_and_desc("aarch64_checked_outlines", &img);
        assert_eq!(end as usize, thunk + expected.len() + 4);
        let mut vm = A64Vm::new(&img);
        assert_eq!(vm.read_u32(header).unwrap(), 2);
        let table = header + u64::from(vm.read_u32(header + 8).unwrap());
        let ctx = vm.alloc_seg(4096);
        let state = vm.alloc_seg(4096);
        let heap = vm.alloc_seg(4096);
        let canon = vm.alloc_seg(16);
        let collect = vm.alloc_seg(4);
        for (addr, v) in [
            (ctx + OFF_STORE_PTR as u64, state),
            (ctx + OFF_STORE_CANON_MAP as u64, canon),
            (state + GC_OFF_ALLOC_PTR as u64, heap),
            (state + STORE_OFF_GC_COLLECT_FN as u64, collect),
        ] {
            vm.write_bytes(addr, &v.to_le_bytes()).unwrap();
        }
        vm.x[28] = ctx;
        for (di, name) in ["a", "b"].into_iter().enumerate() {
            let expected_pc = guest + u64::from(vm.read_u32(table + 16 * (1 - di) as u64).unwrap());
            let External::Func(fun) = inst.export(&store, name).unwrap() else {
                panic!()
            };
            for key in [0, 5, -11] {
                let RunOutcome::Returned(values) = store.invoke(fun, &[Value::I32(key)]).unwrap()
                else {
                    panic!()
                };
                vm.write_bytes(state + GC_OFF_ALLOC_LIMIT as u64, &0u64.to_le_bytes())
                    .unwrap();
                vm.x[0] = key as u32 as u64;
                vm.pc = map.functions[di].entry.start as u64;
                vm.x[30] = RET_SENTINEL;
                let mut visits = (0, 0);
                for _ in 0..1000 {
                    if vm.pc == RET_SENTINEL {
                        break;
                    }
                    if vm.pc == thunk as u64 {
                        visits.0 += 1;
                    }
                    if vm.pc == collect {
                        visits.1 += 1;
                        assert_eq!(vm.read_u64(vm.x[2]).unwrap(), expected_pc);
                        vm.write_bytes(
                            state + GC_OFF_ALLOC_LIMIT as u64,
                            &(heap + 4096).to_le_bytes(),
                        )
                        .unwrap();
                        vm.x[0] = 0;
                        vm.pc = vm.x[30];
                    } else {
                        vm.step().unwrap();
                    }
                }
                assert_eq!(vm.pc, RET_SENTINEL);
                assert_eq!(visits, (i32::from(key != 0), i32::from(key != 0)));
                assert_eq!(vm.x[16], 0);
                assert_eq!(values, [Value::I32(vm.x[0] as i32)]);
            }
        }
    }
}

#[test]
fn aarch64_outline_rejects_unproved_sites_even_with_exact_digest() {
    use super::{
        asm::{A64Asm, A64RelocTarget, Reg},
        lower::{Fragment, StartupCode},
        outline,
    };
    use crate::x64::NativeOutlineSite;
    fn check(name: &str, emit: impl FnOnce(&mut A64Asm), start: u32, end: u32) {
        let mut a = outline::recording(A64Asm::new);
        a.movz(true, Reg::X0, 7, 0);
        emit(&mut a);
        a.movz(true, Reg::X1, 8, 0);
        a.finish().unwrap();
        let digest = crate::sha256::digest(&a.code);
        let mut receipt = StartupCode {
            blocks: vec![(Fragment::Entry, 0..a.pos())],
            cold: None,
        };
        let site = NativeOutlineSite {
            start,
            end,
            group: 0,
        };
        assert!(
            outline::apply(
                &mut a,
                &mut receipt,
                digest,
                &[site],
                &[true],
                &mut Default::default()
            )
            .is_err(),
            "{name}"
        );
    }
    check("SP write", |a| a.sub_imm(true, Reg::SP, Reg::SP, 16), 0, 8);
    check(
        "LR read",
        |a| a.add_r(true, Reg::X0, Reg::LR, Reg::X1),
        0,
        8,
    );
    check("LR write", |a| a.ldr_uimm(true, Reg::LR, Reg::SP, 0), 0, 8);
    check(
        "opaque encoding of an eligible move",
        |a| a.emit(0xd28000e0),
        0,
        8,
    );
    check("return", |a| a.ret(), 0, 8);
    check(
        "relocated call",
        |a| a.bl_reloc(A64RelocTarget::Func(0)),
        0,
        8,
    );
    check(
        "ADRP pair straddling start",
        |a| a.adr_reloc(Reg::X0, A64RelocTarget::LocalRodata(0)),
        8,
        16,
    );
    check(
        "PC relative",
        |a| {
            let l = a.new_label();
            a.adr(Reg::X0, l);
            a.bind(l);
        },
        0,
        8,
    );
    check(
        "local branch",
        |a| {
            let l = a.new_label();
            a.b(l);
            a.bind(l);
        },
        0,
        8,
    );
    check(
        "internal label",
        |a| {
            let l = a.new_label();
            a.bind(l);
        },
        0,
        8,
    );
    check(
        "GC safepoint",
        |a| a.record_safepoint(8, vec![4], vec![], 0, 0),
        0,
        8,
    );
    check("partial instruction", |_| {}, 0, 7);
    check("outside body", |_| {}, 4, 12);
    check(
        "instruction limit",
        |a| {
            for _ in 0..24 {
                a.movz(true, Reg::X1, 8, 0);
            }
        },
        0,
        100,
    );
}

#[test]
fn aarch64_outline_far_calls_keep_lr_across_veneers() {
    use super::{
        asm::{A64Asm, A64RelocTarget, Reg, patch_a64_relocs},
        outline::Thunks,
    };
    let mut body = A64Asm::new();
    body.add_imm(true, Reg::X0, Reg::X0, 1);
    body.add_imm(true, Reg::X0, Reg::X0, 2);
    let words = body
        .code
        .as_chunks::<4>()
        .0
        .iter()
        .map(|w| u32::from_le_bytes(*w))
        .collect();
    let mut thunks = Thunks::new([(9, words)].into());
    let mut helpers = vec![None; super::FIRST_OUTLINE_HELPER as usize];
    let mut caller = A64Asm::new();
    caller.mov_r(true, Reg::X2, Reg::LR);
    caller.bl_reloc(A64RelocTarget::Helper(super::FIRST_OUTLINE_HELPER + 9));
    caller.br(Reg::X2);
    thunks.bind_calls(&mut caller, 0, &mut helpers);
    let mut text = caller.code;
    // Forecast large fragments to force two islands, without allocating 256 MiB.
    for _ in 0..2 {
        thunks.before_fragment(&mut text, &mut helpers, 1 << 27);
    }
    thunks.link(&mut text, &mut helpers).unwrap();
    patch_a64_relocs(&mut text, 0, 0, &caller.relocs, |target| {
        let A64RelocTarget::Helper(h) = target else {
            panic!()
        };
        Ok(helpers[h as usize].unwrap() as u64)
    })
    .unwrap();
    let img = A64CompiledImage {
        elf: vec![],
        text_vaddr: 4096,
        rodata_vaddr: 0,
        rodata: vec![],
        text,
        export_vaddrs: vec![],
        entry_vaddr: None,
        inc_reused_funcs: 0,
    };
    let mut vm = A64Vm::new(&img);
    assert_eq!(vm.run_until_ret(4096, 10).unwrap(), 8);
    assert_eq!(vm.x[0], 3);
    assert_eq!(vm.x[30], 4096 + 8);
}
