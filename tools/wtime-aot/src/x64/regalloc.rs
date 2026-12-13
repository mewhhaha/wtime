//! Fast exact cross-block liveness + clobber-aware linear-scan register allocator,
//! plus the single source of truth for internal Wasm ABI layouts and helper clobbers.
//!
//! Register partition (internal Wasm ABI):
//! - Fixed / pinned:
//!   - `Rsp`: native stack pointer (16-byte aligned at calls)
//!   - `R15`: `Ctx*`
//!   - `R14`: `mem_base` (fixed virtual `mmap` base — invariant across `memory.grow`)
//!   - `R13`: `mem_len` (current byte length of memory — updated in-place by `memory.grow`)
//!   - `R12`: pinned hottest scalar mutable global (when present; else unused)
//! - Scratch (never allocated):
//!   - `R11` / `Xmm15`: primary scratch & parallel-move cycle-breaking temporary
//!   - `R10` / `Xmm14`: secondary scratch & parallel-move mem-to-mem copy temporary
//! - Allocatable GP (9 regs):
//!   - Caller-saved (7): `Rax, Rcx, Rdx, Rsi, Rdi, R8, R9`
//!   - Callee-saved (2): `Rbx, Rbp`
//! - Allocatable XMM (14 regs):
//!   - Caller-saved (8): `Xmm0..Xmm7`
//!   - Callee-saved (6, Stage 2 internal convention): `Xmm8..Xmm13`

mod coalesce;

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

use super::asm::{Gp, Xmm};
use super::ir::{IntBinOp, IrFunc, Op, Term, Ty, Val, ValRefKind};
use super::module::{
    CompileBudget, GC_EXT_I31_TAG_HI, MAX_FRAME_BYTES, MAX_LIVENESS_BYTES, MAX_LIVENESS_WORK_UNITS,
};

/// Pure scalar constant value that can be rematerialized cheaply at use sites with zero stack slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RematConst {
    I32(i32),
    I64(i64),
    F32(u32),
    F64(u64),
}

impl RematConst {
    #[inline]
    pub const fn is_zero(self) -> bool {
        matches!(
            self,
            RematConst::I32(0) | RematConst::I64(0) | RematConst::F32(0) | RematConst::F64(0)
        )
    }
}

/// Physical location assigned to an SSA `Val`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loc {
    Gp(Gp),
    Xmm(Xmm),
    /// Stack spill slot at `[rsp + offset]` (8-byte aligned for scalars, 16-byte aligned for V128).
    Spill(i32),
    /// Rematerialized constant (zero stack slot, zero def code, zero register/clobber interference).
    Remat(RematConst),
    /// Rematerialized address offset `base_reg + disp` (zero stack slot, zero def code, computed
    /// at use sites via a single 1-cycle `lea` while `base_val` stays pinned in `base_reg`).
    RematAddr {
        base_val: Val,
        base_reg: Gp,
        disp: i32,
        is64: bool,
    },
}

/// Optional module-wide extra callee-saved GP registers and ISA clobber flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllocConfig {
    /// True when `layout.pinned_global.is_none()`, freeing `R12` as a 3rd callee-saved GP register.
    pub allow_r12: bool,
    /// True when `layout.fixed_mem_bytes.is_some()`, freeing `R13` as a 4th callee-saved GP register.
    pub allow_r13: bool,
    /// Free the memory base in memoryless leaf functions.
    pub allow_r14: bool,
    /// True when BMI2 `shlx`/`shrx`/`sarx` are enabled, eliminating `RCX` clobbers on variable shifts.
    pub has_bmi2: bool,
    /// True when AVX-512VL (`x64-v4`) is enabled, unlocking `Xmm16..Xmm31` (30 allocatable XMM regs).
    pub allow_xmm16_31: bool,
    /// True when compiling for multi-module `X64Target::StoreCdylib`.
    pub is_store: bool,
    /// Number of imported functions (`0..n_imports`), used to identify cross-module calls in `StoreCdylib`.
    pub n_imports: usize,
    /// Coalesce block arguments for optimized shared-context Store modules.
    pub coalesce_joins: bool,
    /// Host-bound read-only memories eligible for per-function descriptor caching.
    pub host_ro_mem_mask: u64,
    /// True when native `StoreCdylib` fuel metering (`STORE_OFF_FUEL`) is enabled.
    pub consume_fuel: bool,
}

impl AllocConfig {
    /// Calls can switch memory contexts, including when the caller has no memory.
    /// In `StoreCdylib`, memoryless functions whose transitive call graph never executes
    /// an import or indirect/ref call can safely borrow both `R13` and `R14` as callee-saved
    /// GP registers across internal calls.
    pub fn for_function(mut self, ir: &IrFunc) -> Self {
        if self.allow_r14 {
            if self.is_store {
                let may_clobber_mem_regs = ir.blocks.iter().any(|bb| {
                    let term_switches = match bb.term {
                        Term::ReturnCall { func, .. } | Term::CallCatch { func, .. } => {
                            (func as usize) < self.n_imports || ir.callee_may_clobber_mem_regs(func)
                        }
                        Term::ReturnCallIndirect { .. } | Term::CallIndirectCatch { .. } => true,
                        _ => false,
                    };
                    term_switches
                        || bb.insts.iter().any(|inst| match inst.op {
                            Op::Call { func, .. } => {
                                (func as usize) < self.n_imports
                                    || ir.callee_may_clobber_mem_regs(func)
                            }
                            Op::CallIndirect { .. }
                            | Op::ContNew { .. }
                            | Op::ContBind { .. }
                            | Op::ContSuspend { .. }
                            | Op::ContSwitch { .. }
                            | Op::ContResume { .. } => true,
                            _ => false,
                        })
                });
                if may_clobber_mem_regs {
                    self.allow_r14 = false;
                    self.allow_r13 = false;
                } else {
                    self.allow_r13 = true;
                }
            } else {
                self.allow_r14 = !ir.blocks.iter().any(|bb| {
                    matches!(
                        bb.term,
                        Term::ReturnCall { .. }
                            | Term::ReturnCallIndirect { .. }
                            | Term::CallCatch { .. }
                            | Term::CallIndirectCatch { .. }
                    ) || bb
                        .insts
                        .iter()
                        .any(|inst| matches!(inst.op, Op::Call { .. } | Op::CallIndirect { .. }))
                });
            }
        }
        self
    }

    pub fn gp_callee_saved(self) -> ([Gp; 5], usize) {
        let mut regs = [Gp::Rbx, Gp::Rbp, Gp::R12, Gp::R13, Gp::R14];
        let mut n = 2usize;
        if self.allow_r12 {
            regs[n] = Gp::R12;
            n += 1;
        }
        if self.allow_r13 {
            regs[n] = Gp::R13;
            n += 1;
        }
        if self.allow_r14 {
            regs[n] = Gp::R14;
            n += 1;
        }
        (regs, n)
    }

    #[inline]
    pub const fn is_callee_saved_gp(self, g: Gp) -> bool {
        matches!(g, Gp::Rbx | Gp::Rbp)
            || (self.allow_r12 && matches!(g, Gp::R12))
            || (self.allow_r13 && matches!(g, Gp::R13))
            || (self.allow_r14 && matches!(g, Gp::R14))
    }

    #[inline]
    pub const fn is_alloc_gp(self, g: Gp) -> bool {
        matches!(
            g,
            Gp::Rax | Gp::Rcx | Gp::Rdx | Gp::Rsi | Gp::Rdi | Gp::R8 | Gp::R9 | Gp::Rbx | Gp::Rbp
        ) || (self.allow_r12 && matches!(g, Gp::R12))
            || (self.allow_r13 && matches!(g, Gp::R13))
            || (self.allow_r14 && matches!(g, Gp::R14))
    }

    #[inline]
    pub const fn is_alloc_xmm(self, x: Xmm) -> bool {
        let id = x.id();
        id <= 13 || (self.allow_xmm16_31 && id >= 16)
    }
}

pub(super) const HOST_RO_BASE: Gp = Gp::Rbx;
pub(super) const HOST_RO_LEN: Gp = Gp::Rbp;

pub const CALL_GP_ARGS: [Gp; 6] = [Gp::Rdi, Gp::Rsi, Gp::Rdx, Gp::Rcx, Gp::R8, Gp::R9];
pub const CALL_FP_ARGS: [Xmm; 8] = [
    Xmm::Xmm0,
    Xmm::Xmm1,
    Xmm::Xmm2,
    Xmm::Xmm3,
    Xmm::Xmm4,
    Xmm::Xmm5,
    Xmm::Xmm6,
    Xmm::Xmm7,
];
pub const CALL_GP_RETS: [Gp; 7] = [Gp::Rax, Gp::Rdx, Gp::Rcx, Gp::Rsi, Gp::Rdi, Gp::R8, Gp::R9];
pub const CALL_FP_RETS: [Xmm; 8] = CALL_FP_ARGS;

#[allow(dead_code)]
pub const GP_CALLER_SAVED: [Gp; 7] = [Gp::Rax, Gp::Rcx, Gp::Rdx, Gp::Rsi, Gp::Rdi, Gp::R8, Gp::R9];
#[allow(dead_code)]
pub const GP_CALLEE_SAVED: [Gp; 2] = [Gp::Rbx, Gp::Rbp];
#[allow(dead_code)]
pub const GP_ALLOC: [Gp; 9] = [
    Gp::Rax,
    Gp::Rcx,
    Gp::Rdx,
    Gp::Rsi,
    Gp::Rdi,
    Gp::R8,
    Gp::R9,
    Gp::Rbx,
    Gp::Rbp,
];
#[allow(dead_code)]
pub const XMM_CALLER_SAVED: [Xmm; 8] = [
    Xmm::Xmm0,
    Xmm::Xmm1,
    Xmm::Xmm2,
    Xmm::Xmm3,
    Xmm::Xmm4,
    Xmm::Xmm5,
    Xmm::Xmm6,
    Xmm::Xmm7,
];
pub const XMM_CALLEE_SAVED: [Xmm; 6] = [
    Xmm::Xmm8,
    Xmm::Xmm9,
    Xmm::Xmm10,
    Xmm::Xmm11,
    Xmm::Xmm12,
    Xmm::Xmm13,
];
pub const XMM_ALLOC: [Xmm; 14] = [
    Xmm::Xmm0,
    Xmm::Xmm1,
    Xmm::Xmm2,
    Xmm::Xmm3,
    Xmm::Xmm4,
    Xmm::Xmm5,
    Xmm::Xmm6,
    Xmm::Xmm7,
    Xmm::Xmm8,
    Xmm::Xmm9,
    Xmm::Xmm10,
    Xmm::Xmm11,
    Xmm::Xmm12,
    Xmm::Xmm13,
];
pub const XMM_ALLOC_30: [Xmm; 30] = [
    Xmm::Xmm0,
    Xmm::Xmm1,
    Xmm::Xmm2,
    Xmm::Xmm3,
    Xmm::Xmm4,
    Xmm::Xmm5,
    Xmm::Xmm6,
    Xmm::Xmm7,
    Xmm::Xmm8,
    Xmm::Xmm9,
    Xmm::Xmm10,
    Xmm::Xmm11,
    Xmm::Xmm12,
    Xmm::Xmm13,
    Xmm::Xmm16,
    Xmm::Xmm17,
    Xmm::Xmm18,
    Xmm::Xmm19,
    Xmm::Xmm20,
    Xmm::Xmm21,
    Xmm::Xmm22,
    Xmm::Xmm23,
    Xmm::Xmm24,
    Xmm::Xmm25,
    Xmm::Xmm26,
    Xmm::Xmm27,
    Xmm::Xmm28,
    Xmm::Xmm29,
    Xmm::Xmm30,
    Xmm::Xmm31,
];

/// Bitmask over `Gp::id()` (bits 0..15).
pub const MASK_GP_CALLER: u16 =
    (1 << 0) | (1 << 1) | (1 << 2) | (1 << 6) | (1 << 7) | (1 << 8) | (1 << 9);
pub const MASK_RAX: u16 = 1 << 0;
pub const MASK_RAX_RDX: u16 = (1 << 0) | (1 << 2);
pub const MASK_RCX: u16 = 1 << 1;
/// Bitmask over `Xmm::id()` (caller-saved `Xmm0..Xmm7` and `Xmm16..Xmm31`; `Xmm8..Xmm13` are callee-saved in Stage 2).
pub const MASK_XMM_CALLER: u32 = ((1u32 << 8) - 1) | (0xffffu32 << 16);

/// Single source of truth for internal runtime helper clobber masks `(gp_mask, xmm_mask)`.
///
/// Every helper guarantees preservation of `Rbx, Rbp, R12..R15` (except `MemGrow` which updates
/// `R13 = mem_len` in place) and all allocated `Xmm0..Xmm13` & `Xmm16..Xmm31` (helpers use only scratch `Xmm14`/`Xmm15`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperKind {
    /// Input in `Xmm15`, returns int in `Rax` + trap code in `R11d`; clobbers only `Rax, R10, R11, Xmm14, Xmm15`.
    Trunc,
    /// Input in `Rdi`, returns `old_pages | -1` in `Rax`, updates `R13`; clobbers caller-saved GP only.
    MemGrow,
    /// Inputs in `Rdi, Rsi, Rdx`, returns trap in `R11d`; clobbers caller-saved GP only.
    MemCopy,
    /// Inputs in `Rdi, Rsi, Rdx`, returns trap in `R11d`; clobbers caller-saved GP only.
    MemFill,
}

#[inline]
pub const fn helper_clobbers(kind: HelperKind) -> (u16, u32) {
    match kind {
        HelperKind::Trunc => (MASK_RAX, 0),
        HelperKind::MemGrow | HelperKind::MemCopy | HelperKind::MemFill => (MASK_GP_CALLER, 0),
    }
}

/// Typed slot placement for internal Wasm call arguments or multi-value return buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbiSlot {
    Gp(Gp),
    Xmm(Xmm),
    /// Byte offset from the start of the outgoing arg area (`[rsp + off]`) or return buffer (`[buf + off]`).
    Stack(i32),
}

/// Unified typed ABI layout shared by caller, callee, and stack-frame sizing.
pub struct AbiLayout {
    pub slots: Vec<AbiSlot>,
    /// 16-byte aligned byte size required for overflow slots (0 if all values fit in registers).
    pub stack_bytes: i32,
}

fn checked_align_i32(v: i32, align: i32) -> Result<i32, String> {
    let mask = align - 1;
    v.checked_add(mask)
        .map(|x| x & !mask)
        .ok_or_else(|| "x64: ABI/frame i32 offset overflow".to_string())
}

pub fn layout_args_stack_bytes<I: IntoIterator<Item = Ty>>(tys: I) -> Result<i32, String> {
    let (mut ng, mut nf, mut off) = (0usize, 0usize, 0i32);
    for ty in tys {
        if ty.is_fp() {
            if nf < CALL_FP_ARGS.len() {
                nf += 1;
            } else {
                let (sz, align) = if ty == Ty::V128 { (16, 16) } else { (8, 8) };
                off = checked_align_i32(off, align)?;
                off = off.checked_add(sz).ok_or("x64: arg stack size overflow")?;
            }
        } else if ng < CALL_GP_ARGS.len() {
            ng += 1;
        } else {
            off = checked_align_i32(off, 8)?;
            off = off.checked_add(8).ok_or("x64: arg stack size overflow")?;
        }
    }
    checked_align_i32(off, 16)
}

pub fn layout_rets_stack_bytes<I: IntoIterator<Item = Ty>>(tys: I) -> Result<i32, String> {
    let (mut ng, mut nf, mut off) = (0usize, 0usize, 0i32);
    for ty in tys {
        if ty.is_fp() {
            if nf < CALL_FP_RETS.len() {
                nf += 1;
            } else {
                let (sz, align) = if ty == Ty::V128 { (16, 16) } else { (8, 8) };
                off = checked_align_i32(off, align)?;
                off = off.checked_add(sz).ok_or("x64: ret stack size overflow")?;
            }
        } else if ng < CALL_GP_RETS.len() {
            ng += 1;
        } else {
            off = checked_align_i32(off, 8)?;
            off = off.checked_add(8).ok_or("x64: ret stack size overflow")?;
        }
    }
    checked_align_i32(off, 16)
}

#[inline]
pub fn for_each_arg_slot<I, F>(tys: I, mut f: F) -> Result<i32, String>
where
    I: IntoIterator<Item = Ty>,
    F: FnMut(usize, AbiSlot),
{
    let (mut ng, mut nf, mut off) = (0usize, 0usize, 0i32);
    for (idx, ty) in tys.into_iter().enumerate() {
        let slot = if ty.is_fp() {
            if nf < CALL_FP_ARGS.len() {
                let x = CALL_FP_ARGS[nf];
                nf += 1;
                AbiSlot::Xmm(x)
            } else {
                let (sz, align) = if ty == Ty::V128 { (16, 16) } else { (8, 8) };
                off = checked_align_i32(off, align)?;
                let s = AbiSlot::Stack(off);
                off = off.checked_add(sz).ok_or("x64: arg stack size overflow")?;
                s
            }
        } else if ng < CALL_GP_ARGS.len() {
            let g = CALL_GP_ARGS[ng];
            ng += 1;
            AbiSlot::Gp(g)
        } else {
            off = checked_align_i32(off, 8)?;
            let s = AbiSlot::Stack(off);
            off = off.checked_add(8).ok_or("x64: arg stack size overflow")?;
            s
        };
        f(idx, slot);
    }
    checked_align_i32(off, 16)
}

#[inline]
pub fn for_each_ret_slot<I, F>(tys: I, mut f: F) -> Result<i32, String>
where
    I: IntoIterator<Item = Ty>,
    F: FnMut(usize, AbiSlot),
{
    let (mut ng, mut nf, mut off) = (0usize, 0usize, 0i32);
    for (idx, ty) in tys.into_iter().enumerate() {
        let slot = if ty.is_fp() {
            if nf < CALL_FP_RETS.len() {
                let x = CALL_FP_RETS[nf];
                nf += 1;
                AbiSlot::Xmm(x)
            } else {
                let (sz, align) = if ty == Ty::V128 { (16, 16) } else { (8, 8) };
                off = checked_align_i32(off, align)?;
                let s = AbiSlot::Stack(off);
                off = off.checked_add(sz).ok_or("x64: ret stack size overflow")?;
                s
            }
        } else if ng < CALL_GP_RETS.len() {
            let g = CALL_GP_RETS[ng];
            ng += 1;
            AbiSlot::Gp(g)
        } else {
            off = checked_align_i32(off, 8)?;
            let s = AbiSlot::Stack(off);
            off = off.checked_add(8).ok_or("x64: ret stack size overflow")?;
            s
        };
        f(idx, slot);
    }
    checked_align_i32(off, 16)
}

pub fn layout_args(tys: &[Ty]) -> Result<AbiLayout, String> {
    let mut slots = Vec::with_capacity(tys.len());
    let stack_bytes = for_each_arg_slot(tys.iter().copied(), |_, s| slots.push(s))?;
    Ok(AbiLayout { slots, stack_bytes })
}

pub fn layout_rets(tys: &[Ty]) -> Result<AbiLayout, String> {
    let mut slots = Vec::with_capacity(tys.len());
    let stack_bytes = for_each_ret_slot(tys.iter().copied(), |_, s| slots.push(s))?;
    Ok(AbiLayout { slots, stack_bytes })
}

/// Sentinel `SafepointPlan::inst_idx` denoting a block-entry safepoint (used by resumable
/// native fuel-yield checks at function entry `bb0` and loop headers).
pub const SAFEPOINT_BLOCK_ENTRY: u32 = u32::MAX - 1;

/// Precise GC stack map plan for a single safepoint inside a function.
///
/// Keyed by `(block_id, inst_idx)` where `inst_idx == u32::MAX` denotes the block's terminator
/// (`CallCatch`, `CallIndirectCatch`, or non-tail fallback `ReturnCall`/`ReturnCallIndirect`).
/// Offsets are relative to `rsp` while executing inside the function's frame (`[rsp + off]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SafepointPlan {
    pub block_id: u32,
    pub inst_idx: u32,
    /// Sorted unique frame offsets holding live `ValRefKind::GcRef` values (`anyref`/`eqref`/`struct`/`array`).
    pub gc_slots: Vec<i32>,
    /// Sorted unique frame offsets holding live `ValRefKind::ExternRef` values.
    pub ext_slots: Vec<i32>,
    /// Sorted unique GP registers holding live `ValRefKind::GcRef` values at an inline GC alloc safepoint.
    pub gc_regs: Vec<Gp>,
    /// Sorted unique GP registers holding live `ValRefKind::ExternRef` values at an inline GC alloc safepoint.
    pub ext_regs: Vec<Gp>,
}

/// Computes the required `u64` word capacity of the fixed frame continuation payload buffer
/// for a single `Op::Cont*` instruction (word 0 holds `caller_ret_rsp`, words `1..` hold in/out payload).
pub fn cont_op_buf_words(ir: &IrFunc, op: &Op) -> usize {
    let args_words = |args: super::ir::ValRange| -> usize {
        ir.pool_slice(args)
            .iter()
            .map(|&v| {
                if ir.val_tys[v.0 as usize] == Ty::V128 {
                    2
                } else {
                    1
                }
            })
            .sum()
    };
    match *op {
        Op::ContNew { .. } => 2,
        Op::ContBind { args, .. } => 2 + args_words(args),
        Op::ContSuspend {
            args, out_words, ..
        } => 1 + args_words(args).max(out_words as usize),
        Op::ContSwitch {
            args, out_words, ..
        } => 1 + (1 + args_words(args)).max(out_words as usize),
        Op::ContResume {
            args,
            handlers_len,
            max_out_words,
            ..
        } => 1 + (2 + 2 * (handlers_len as usize) + args_words(args)).max(max_out_words as usize),
        _ => 0,
    }
}

pub struct AllocResult {
    pub locs: Vec<Loc>,
    /// Block order emitted linearly (reachable blocks in RPO order).
    pub block_order: Vec<u32>,
    /// Extra memory with its base and byte length held in callee-saved registers.
    pub(super) cached_host_ro: Option<u32>,
    /// Callee-saved GP registers actually modified (`Rbx`, `Rbp`).
    pub used_callee_gp: Vec<Gp>,
    /// Callee-saved XMM registers actually modified (`Xmm8..Xmm13`), saved in frame at `saved_xmm_base`.
    pub used_callee_xmm: Vec<Xmm>,
    /// 16-byte aligned offset in this frame (`[rsp + saved_xmm_base]`) where `used_callee_xmm` are saved.
    pub saved_xmm_base: i32,
    /// Total stack bytes subtracted from `rsp` below pushed callee-saved regs (keeps `rsp` 16-byte aligned).
    pub frame_size: i32,
    /// Offset of the outgoing stack-arg area (always 0 when non-empty).
    pub outgoing_arg_bytes: i32,
    /// Offset in this frame (`[rsp + ret_buf_off]`) reserved for callee overflow returns (16-byte aligned).
    pub ret_buf_off: i32,
    /// Size of `ret_buf` (0 if no call in this function has overflow returns).
    pub ret_buf_bytes: i32,
    /// Frame slot (`[rsp + off]`) saving incoming `[r15 + OFF_RET_SPILL_PTR]` when THIS function has overflow returns.
    pub saved_ret_ptr_off: Option<i32>,
    /// Frame slot (`[rsp + off]`) saving caller's `R15` (`Ctx*`) across cross-module/indirect calls in `StoreCdylib`.
    pub store_saved_r15_off: Option<i32>,
    /// 16-byte aligned stack buffer offset (`[rsp + cont_buf_off]`) for `HELPER_STORE_CONT_OP`
    /// payload transfers (`0` when this function contains no stack-switching ops).
    pub cont_buf_off: i32,
    /// 16-byte aligned byte size of the continuation payload buffer (`0` when unused).
    pub cont_buf_bytes: i32,
    /// Per-block (`block_id`-indexed) bitmask of GP registers live-in at block entry (excluding `block.params`).
    pub block_live_in_gp: Vec<u16>,
    /// Per-block (`block_id`-indexed) bitmask of XMM registers live-in at block entry (excluding `block.params`).
    pub block_live_in_xmm: Vec<u32>,
    /// Sorted by `(block_id, inst_idx)` precise GC safepoint root plans (empty when `!ir.uses_gc`).
    pub safepoints: Vec<SafepointPlan>,
}

impl AllocResult {
    /// Looks up the precise GC safepoint plan for `(block_id, inst_idx)` (`u32::MAX` for terminator).
    pub fn safepoint_for(&self, block_id: u32, inst_idx: u32) -> Option<&SafepointPlan> {
        self.safepoints
            .binary_search_by_key(&(block_id, inst_idx), |sp| (sp.block_id, sp.inst_idx))
            .ok()
            .map(|i| &self.safepoints[i])
    }
}

#[derive(Clone, Copy)]
struct Clobber {
    pos: u32,
    gp_mask: u16,
    xmm_mask: u32,
}

#[derive(Clone, Copy)]
struct Interval {
    val: u32,
    start: u32,
    end: u32,
    /// Index into `segs_pool` when `seg_len > 0` (live range has holes); `seg_len == 0` means single `[start, end)`.
    seg_off: u32,
    seg_len: u16,
    ty: Ty,
    clob_gp: u16,
    clob_xmm: u32,
    score: u64,
    remat: Option<RematConst>,
    remat_addr: Option<(u32, i32, bool)>,
    /// True when this non-zero constant is loop-invariant (defined at lower loop depth than a use)
    /// and may occupy a free callee-saved GP register to avoid in-loop constant rematerialization.
    remat_hoisted: bool,
}

#[derive(Clone, Copy)]
struct ActiveEntry {
    start: u32,
    end: u32,
    seg_off: u32,
    seg_len: u16,
    reg_idx: u8,
    val: u32,
    score: u64,
    remat: Option<RematConst>,
    remat_addr: Option<(u32, i32, bool)>,
    pinned_by_remat: bool,
}

#[inline]
fn segs_overlap(a: &[(u32, u32)], b: &[(u32, u32)]) -> bool {
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        let (as_, ae) = a[i];
        let (bs, be) = b[j];
        if as_ < be && bs < ae {
            return true;
        }
        if ae <= be {
            i += 1;
        } else {
            j += 1;
        }
    }
    false
}

#[inline]
fn active_overlaps_iv(a: &ActiveEntry, iv: &Interval, pool: &[(u32, u32)]) -> bool {
    if a.end <= iv.start || iv.end <= a.start {
        return false;
    }
    // Linear scan visits intervals in start order. A contiguous active
    // value necessarily covers the incoming interval's first live tick.
    if a.seg_len == 0 {
        return true;
    }
    let off = a.seg_off as usize;
    let sa = &pool[off..off + a.seg_len as usize];
    // Skip holes before the incoming interval, which can be a large
    // prefix on a long-lived value in a branch-heavy function.
    let first = if sa[0].1 > iv.start {
        0
    } else {
        sa.partition_point(|&(_, end)| end <= iv.start)
    };
    let sa = &sa[first..];
    if iv.seg_len == 0 {
        return sa.first().is_some_and(|&(start, _)| start < iv.end);
    }
    let off = iv.seg_off as usize;
    segs_overlap(sa, &pool[off..off + iv.seg_len as usize])
}

// During the register scans, spills are assigned values without a physical slot yet.
const PENDING_SPILL: i32 = -1;

#[derive(Default)]
struct SpillColor {
    end: u32,
    offset: i32,
    width: i32,
    // Empty for a single contiguous live range. Once a color has holes, keep a
    // disjoint set of exact segments so checking a hole never scans its history.
    occupied: BTreeMap<u32, u32>,
}

impl SpillColor {
    fn fits(&self, start: u32, ranges: &[(u32, u32)]) -> bool {
        // Of the disjoint occupied ranges, only the one starting last before
        // the candidate's end needs to be checked for overlap.
        self.end <= start
            || (!self.occupied.is_empty()
                && ranges.iter().all(|&(start, end)| {
                    self.occupied
                        .range(..end)
                        .next_back()
                        .is_none_or(|(_, &prev_end)| prev_end <= start)
                }))
    }

    fn occupy(&mut self, iv: &Interval, ranges: &[(u32, u32)]) {
        if self.end <= iv.start {
            self.occupied.clear();
        } else {
            // A long-lived color may lend the same hole to many short-lived
            // values. Retire their segments as the scan moves past them.
            while self
                .occupied
                .first_key_value()
                .is_some_and(|(_, &end)| end <= iv.start)
            {
                self.occupied.pop_first();
            }
        }
        if iv.seg_len != 0 || !self.occupied.is_empty() {
            self.occupied.extend(ranges.iter().copied());
        }
        self.end = self.end.max(iv.end);
    }
}

fn color_spills(
    spills: &mut [&Interval],
    pool: &[(u32, u32)],
    hint_peers: &[[u32; 4]],
    locs: &mut [Loc],
    budget: Option<&CompileBudget>,
) -> Result<i32, String> {
    super::sort::sort_by_u64_u64_key(spills, |iv| {
        (
            (u64::from(iv.start) << 32) | u64::from(iv.end),
            u64::from(iv.val),
        )
    });
    let mut heaps = [BinaryHeap::new(), BinaryHeap::new()];
    let mut colors: Vec<SpillColor> = Vec::new();
    let mut bytes = 0;
    for (idx, &iv) in spills.iter().enumerate() {
        if let Some(budget) = budget
            && ((idx & 4095) == 0 || iv.seg_len >= 256)
        {
            budget.check_deadline()?;
        }
        // Safepoint maps classify the live value in each slot at that site.
        // GP values, including traced refs, can share colors with scalar FP.
        let vector = iv.ty == Ty::V128;
        let width = if vector { 16 } else { 8 };
        let heap: &mut BinaryHeap<Reverse<(u32, usize)>> = &mut heaps[usize::from(vector)];
        let single = [(iv.start, iv.end)];
        let ranges = if iv.seg_len == 0 {
            &single[..]
        } else {
            &pool[iv.seg_off as usize..][..iv.seg_len as usize]
        };
        // A temporary color uses -2 and below, distinct from pending spills and
        // the default location of values in unreachable blocks.
        let peer = hint_peers[iv.val as usize].iter().find_map(|&peer| {
            if peer != u32::MAX
                && let Loc::Spill(id) = locs[peer as usize]
                && id < PENDING_SPILL
            {
                let color = (-2 - id) as usize;
                if colors[color].width == width && colors[color].fits(iv.start, ranges) {
                    return Some(color);
                }
            }
            None
        });
        // An update can leave old heap entries behind. Each stale entry is
        // removed at most once and the first current entry is the earliest end.
        while let Some(&Reverse((end, color))) = heap.peek() {
            if colors[color].end == end {
                break;
            }
            heap.pop();
        }
        let earliest = heap.peek().copied();
        let reuse = peer
            .or_else(|| {
                earliest
                    .filter(|&Reverse((end, _))| end <= iv.start)
                    .map(|Reverse((_, color))| color)
            })
            .or_else(|| {
                // Sample a bounded prefix of the active heap. Segment queries
                // use a predecessor lookup even for colors with many occupants.
                heap.as_slice()
                    .iter()
                    .take(16)
                    .map(|&Reverse((_, color))| color)
                    .find(|&color| colors[color].fits(iv.start, ranges))
            });
        let color = if let Some(color) = reuse {
            color
        } else {
            bytes += width;
            if bytes > MAX_FRAME_BYTES {
                return Err(format!(
                    "x64: spill area ({bytes} B) exceeds frame cap {MAX_FRAME_BYTES} B"
                ));
            }
            let color = colors.len();
            colors.push(SpillColor {
                width,
                ..SpillColor::default()
            });
            color
        };
        let slot = &mut colors[color];
        let old_end = slot.end;
        slot.occupy(iv, ranges);
        if reuse.is_none() || slot.end != old_end {
            let entry = Reverse((slot.end, color));
            if earliest == Some(Reverse((old_end, color))) {
                *heap.peek_mut().unwrap() = entry;
            } else {
                heap.push(entry);
            }
        }
        locs[iv.val as usize] = Loc::Spill(-2 - color as i32);
    }

    // Give the optional join coalescer a compact, width-aligned layout.
    let mut offset = 0;
    for width in [16, 8] {
        for slot in colors.iter_mut().filter(|slot| slot.width == width) {
            slot.offset = offset;
            offset += width;
        }
    }
    for iv in spills {
        let loc = &mut locs[iv.val as usize];
        if let Loc::Spill(id) = *loc {
            *loc = Loc::Spill(colors[(-2 - id) as usize].offset);
        }
    }
    Ok(bytes)
}

#[derive(Clone, Copy, Default)]
struct SpillSlot {
    first: usize,
    weight: u64,
    width: i32,
    offset: i32,
}

fn pack_spill_slots(
    spills: &[&Interval],
    locs: &mut [Loc],
    val_weight: &[u32],
    spill_bytes: i32,
    budget: Option<&CompileBudget>,
) -> Result<i32, String> {
    if spill_bytes == 0 {
        return Ok(0);
    }
    let mut slots = vec![SpillSlot::default(); spill_bytes as usize / 8];
    for (idx, &iv) in spills.iter().enumerate() {
        if let Some(budget) = budget
            && (idx & 4095) == 0
        {
            budget.check_deadline()?;
        }
        let vi = iv.val as usize;
        if let Loc::Spill(off) = locs[vi] {
            let slot = &mut slots[off as usize / 8];
            if slot.width == 0 {
                slot.first = idx;
            }
            slot.width = if iv.ty == Ty::V128 { 16 } else { 8 };
            // Count definitions and uses with their block weights. The register
            // eviction score also divides by lifetime, which is irrelevant here.
            slot.weight += u64::from(val_weight[vi]);
        }
    }
    let mut order_keys: Vec<(u64, u64, u32)> = (0..slots.len())
        .filter(|&i| slots[i].width != 0)
        .map(|i| (u64::MAX - slots[i].weight, slots[i].first as u64, i as u32))
        .collect();
    // The first occupant in scan order identifies the original color index,
    // even after handing the join coalescer width-aligned physical offsets.
    super::sort::sort_u64_u64_u32(&mut order_keys);
    let mut order: Vec<usize> = order_keys.into_iter().map(|(_, _, i)| i as usize).collect();
    if let Some(budget) = budget {
        budget.check_deadline()?;
    }
    // A vector can leave an 8-byte alignment gap for the next scalar. With
    // an odd scalar count, keep the coldest scalar paired with the frame tail
    // so that packing never increases the size of the spill area.
    if order.iter().filter(|&&i| slots[i].width == 8).count() % 2 == 1
        && let Some(last_scalar) = order.iter().rposition(|&i| slots[i].width == 8)
    {
        order[last_scalar..].rotate_left(1);
    }
    let mut end = 0;
    let mut gap = None;
    for i in order {
        let slot = &mut slots[i];
        if slot.width == 16 && end & 15 != 0 {
            gap = Some(end);
            end += 8;
        }
        slot.offset = if let Some(off) = gap.take_if(|_| slot.width == 8) {
            off
        } else {
            let off = end;
            end += slot.width;
            off
        };
    }
    for iv in spills {
        if let Loc::Spill(off) = &mut locs[iv.val as usize] {
            *off = slots[*off as usize / 8].offset;
        }
    }
    debug_assert!(end <= spill_bytes);
    Ok(end)
}

/// Computes RPO order of reachable blocks, exact cross-block liveness, and linear-scan allocation.
#[allow(dead_code)]
pub fn allocate(ir: &IrFunc) -> Result<AllocResult, String> {
    allocate_with_config(ir, AllocConfig::default(), None)
}

/// Computes RPO order, exact cross-block liveness, and linear-scan allocation with default register partition.
#[allow(dead_code)]
pub fn allocate_with_budget(
    ir: &IrFunc,
    budget: Option<&CompileBudget>,
) -> Result<AllocResult, String> {
    allocate_with_config(ir, AllocConfig::default(), budget)
}

/// Reusable per-worker scratch buffers for `allocate_with_config_and_scratch`, eliminating
/// per-function CFG, liveness-helper, and interval heap allocations.
#[derive(Default)]
pub struct RegallocScratch {
    succ_offs: Vec<u32>,
    succ_data: Vec<u32>,
    succ_seen: Vec<u32>,
    visited: Vec<bool>,
    postorder: Vec<u32>,
    dfs: Vec<(u32, usize)>,
    rpo_pos: Vec<u32>,
    is_trap_blk: Vec<bool>,
    has_call_blk: Vec<bool>,
    has_store_blk: Vec<bool>,
    has_unchecked_mem_blk: Vec<bool>,
    placed: Vec<bool>,
    block_pos_in_order: Vec<u32>,
    block_start: Vec<u32>,
    block_end: Vec<u32>,
    loop_depth: Vec<u8>,
    rpo_pred_counts: Vec<u32>,
    rpo_pred_offs: Vec<u32>,
    rpo_pred_data: Vec<u32>,
    backedges: Vec<(u32, u32)>,
    rpo_depth: Vec<u8>,
    loop_seen: Vec<u32>,
    loop_wl: Vec<u32>,
    cb_hull: Vec<(u32, u32)>,
    last_use_in_blk: Vec<(u32, u32)>,
    def_pos: Vec<u32>,
    def_block: Vec<u32>,
    last_use: Vec<u32>,
    cross_block: Vec<bool>,
    val_remat: Vec<Option<RematConst>>,
    val_remat_addr: Vec<Option<(u32, i32, bool)>>,
    val_iv_span: Vec<(u32, u32, u16)>,
    clobbers: Vec<Clobber>,
    clob_seg: Vec<(u16, u32)>,
    live_use: Vec<u64>,
    live_def: Vec<u64>,
    live_in: Vec<u64>,
    live_out: Vec<u64>,
    cb_seg_first: Vec<(u32, u32)>,
    cb_seg_extra_idx: Vec<u32>,
    cb_seg_overflow: Vec<bool>,
    segs_pool: Vec<(u32, u32)>,
    cb_id: Vec<u32>,
    cb_vals: Vec<u32>,
    val_weight: Vec<u32>,
    max_use_loop_depth: Vec<u8>,
    val_non_trap: Vec<bool>,
    hint_gp: Vec<Option<Gp>>,
    hint_xmm: Vec<Option<Xmm>>,
    hint_peers: Vec<[u32; 4]>,
    first_edge_arg: Vec<u32>,
    assigned: Vec<bool>,
    val_clob_gp: Vec<u16>,
    val_clob_xmm: Vec<u32>,
    gp_intervals: Vec<Interval>,
    fp_intervals: Vec<Interval>,
    active_gp: Vec<ActiveEntry>,
    active_fp: Vec<ActiveEntry>,
    gc_safepoint_pos: Vec<u32>,
    gc_call_safepoint_pos: Vec<u32>,
    gc_safepoint_blocks: Vec<bool>,
    gc_live_stamp: Vec<u32>,
    gc_live_vals: Vec<u32>,
}

#[inline]
fn reset_fill<T: Copy>(v: &mut Vec<T>, len: usize, fill: T) {
    v.clear();
    if v.capacity() > 16_384 && len <= 4096 {
        v.shrink_to(4096);
    }
    v.resize(len, fill);
}

/// Computes RPO order, exact cross-block liveness (charging concurrent peak liveness memory BEFORE
/// allocation), constant rematerialization, spill-slot coalescing, and linear-scan allocation while
/// polling `budget`'s cooperative deadline.
pub fn allocate_with_config(
    ir: &IrFunc,
    cfg: AllocConfig,
    budget: Option<&CompileBudget>,
) -> Result<AllocResult, String> {
    let mut scratch = RegallocScratch::default();
    allocate_with_config_and_scratch(ir, cfg, budget, &mut scratch)
}

/// Same as `allocate_with_config`, reusing worker-local `RegallocScratch` buffers.
pub fn allocate_with_config_and_scratch(
    ir: &IrFunc,
    cfg: AllocConfig,
    budget: Option<&CompileBudget>,
    scratch: &mut RegallocScratch,
) -> Result<AllocResult, String> {
    allocate_with_config_pgo_and_scratch(ir, cfg, None, budget, scratch)
}

/// Same as `allocate_with_config_and_scratch`, additionally guiding hot/cold block placement
/// with `WTPGO2` edge weights when `pgo` is supplied.
pub fn allocate_with_config_pgo_and_scratch(
    ir: &IrFunc,
    cfg: AllocConfig,
    pgo: Option<&crate::pgo::PgoProfile>,
    budget: Option<&CompileBudget>,
    scratch: &mut RegallocScratch,
) -> Result<AllocResult, String> {
    if let Some(b) = budget {
        b.check_deadline()?;
    }
    let (gp_callee_buf, gp_callee_len) = cfg.gp_callee_saved();
    let gp_callee = &gp_callee_buf[..gp_callee_len];
    let n_blocks = ir.blocks.len();
    let n_vals = ir.val_tys.len();

    // 1. Compute reachable block order (RPO) and hot-fallthrough trace layout using flat CSR
    //    `succ_offs`/`succ_data` and worker-local scratch buffers (zero per-block `Vec`s).
    scratch.succ_offs.clear();
    scratch.succ_data.clear();
    scratch.postorder.clear();
    let block_order: Vec<u32> = if n_blocks == 1 {
        let mut has_self = false;
        ir.blocks[0].term.for_each_succ(&ir.br_tables, |s| {
            if s.0 == 0 {
                has_self = true;
            }
        });
        scratch
            .succ_offs
            .extend_from_slice(&[0, u32::from(has_self)]);
        if has_self {
            scratch.succ_data.push(0);
        }
        scratch.postorder.push(0);
        scratch.backedges.clear();
        reset_fill(&mut scratch.rpo_depth, 1, u8::from(has_self));
        if has_self {
            scratch.backedges.push((0, 0));
        }
        reset_fill(&mut scratch.rpo_pos, 1, 0u32);
        reset_fill(&mut scratch.block_pos_in_order, 1, 0u32);
        vec![0u32]
    } else {
        reset_fill(&mut scratch.succ_seen, n_blocks, u32::MAX);
        scratch.succ_offs.reserve(n_blocks + 1);
        scratch.succ_offs.push(0);
        for (bi, bb) in ir.blocks.iter().enumerate() {
            if let Some(b) = budget
                && (bi & 4095) == 4095
            {
                b.check_deadline()?;
            }
            let stamp = bi as u32;
            bb.term.for_each_succ(&ir.br_tables, |s| {
                let sid = s.0 as usize;
                if scratch.succ_seen[sid] != stamp {
                    scratch.succ_seen[sid] = stamp;
                    scratch.succ_data.push(s.0);
                }
            });
            scratch.succ_offs.push(scratch.succ_data.len() as u32);
        }
        reset_fill(&mut scratch.visited, n_blocks, false);
        scratch.dfs.clear();
        scratch.dfs.push((0, 0));
        scratch.visited[0] = true;
        let mut dfs_steps: usize = 0;
        while let Some((b, si)) = scratch.dfs.last_mut() {
            dfs_steps += 1;
            if let Some(bg) = budget
                && (dfs_steps & 4095) == 0
            {
                bg.check_deadline()?;
            }
            let cur = *b as usize;
            let ss = scratch.succ_offs[cur] as usize;
            let se = scratch.succ_offs[cur + 1] as usize;
            if *si < se - ss {
                let nxt = scratch.succ_data[ss + *si];
                *si += 1;
                if !scratch.visited[nxt as usize] {
                    scratch.visited[nxt as usize] = true;
                    scratch.dfs.push((nxt, 0));
                }
            } else {
                scratch.postorder.push(*b);
                scratch.dfs.pop();
            }
        }
        scratch.postorder.reverse();
        let n_ord = scratch.postorder.len();
        reset_fill(&mut scratch.rpo_pos, n_blocks, u32::MAX);
        for (ri, &b) in scratch.postorder.iter().enumerate() {
            scratch.rpo_pos[b as usize] = ri as u32;
        }

        // Compute RPO loop nesting depths up front so hot-fallthrough trace layout keeps inner
        // loop bodies inline instead of letting an outer-loop backedge steal fallthrough from an
        // inner loop header (eliminating double-taken branches in nested loops).
        reset_fill(&mut scratch.rpo_depth, n_ord, 0u8);
        scratch.backedges.clear();
        if n_ord > 1 || scratch.succ_offs[1] > 0 {
            for (ri, &bid) in scratch.postorder.iter().enumerate() {
                let ss = scratch.succ_offs[bid as usize] as usize;
                let se = scratch.succ_offs[bid as usize + 1] as usize;
                for &sid in &scratch.succ_data[ss..se] {
                    let sri = scratch.rpo_pos[sid as usize];
                    if sri != u32::MAX && sri <= ri as u32 {
                        scratch.backedges.push((sri, ri as u32));
                    }
                }
            }
            if !scratch.backedges.is_empty() {
                reset_fill(&mut scratch.rpo_pred_counts, n_ord, 0u32);
                let mut total_rp = 0usize;
                for &bid in &scratch.postorder {
                    let ss = scratch.succ_offs[bid as usize] as usize;
                    let se = scratch.succ_offs[bid as usize + 1] as usize;
                    for &sid in &scratch.succ_data[ss..se] {
                        let sri = scratch.rpo_pos[sid as usize];
                        if sri != u32::MAX {
                            scratch.rpo_pred_counts[sri as usize] += 1;
                            total_rp += 1;
                        }
                    }
                }
                scratch.rpo_pred_offs.clear();
                scratch.rpo_pred_offs.reserve(n_ord + 1);
                let mut off = 0u32;
                for ri in 0..n_ord {
                    scratch.rpo_pred_offs.push(off);
                    off += scratch.rpo_pred_counts[ri];
                    scratch.rpo_pred_counts[ri] = scratch.rpo_pred_offs[ri];
                }
                scratch.rpo_pred_offs.push(off);
                scratch.rpo_pred_data.clear();
                scratch.rpo_pred_data.resize(total_rp, 0u32);
                for (ri, &bid) in scratch.postorder.iter().enumerate() {
                    let ss = scratch.succ_offs[bid as usize] as usize;
                    let se = scratch.succ_offs[bid as usize + 1] as usize;
                    for &sid in &scratch.succ_data[ss..se] {
                        let sri = scratch.rpo_pos[sid as usize];
                        if sri != u32::MAX {
                            let pos = scratch.rpo_pred_counts[sri as usize] as usize;
                            scratch.rpo_pred_counts[sri as usize] = (pos + 1) as u32;
                            scratch.rpo_pred_data[pos] = ri as u32;
                        }
                    }
                }
                reset_fill(&mut scratch.loop_seen, n_ord, u32::MAX);
                super::sort::sort_u32_pairs(&mut scratch.backedges);
                for &(header, latch) in scratch.backedges.iter().take(512) {
                    let stamp = header;
                    if scratch.loop_seen[header as usize] != stamp {
                        scratch.loop_seen[header as usize] = stamp;
                        scratch.rpo_depth[header as usize] =
                            scratch.rpo_depth[header as usize].saturating_add(1).min(4);
                    }
                    if latch != header && scratch.loop_seen[latch as usize] != stamp {
                        scratch.loop_seen[latch as usize] = stamp;
                        scratch.rpo_depth[latch as usize] =
                            scratch.rpo_depth[latch as usize].saturating_add(1).min(4);
                        scratch.loop_wl.clear();
                        scratch.loop_wl.push(latch);
                        while let Some(cur) = scratch.loop_wl.pop() {
                            let ps = scratch.rpo_pred_offs[cur as usize] as usize;
                            let pe = scratch.rpo_pred_offs[cur as usize + 1] as usize;
                            for &p in &scratch.rpo_pred_data[ps..pe] {
                                if p > header && scratch.loop_seen[p as usize] != stamp {
                                    scratch.loop_seen[p as usize] = stamp;
                                    scratch.rpo_depth[p as usize] =
                                        scratch.rpo_depth[p as usize].saturating_add(1).min(4);
                                    scratch.loop_wl.push(p);
                                }
                            }
                        }
                    }
                }
            }
        }

        // 1b. Hot-fallthrough trace layout over reachable blocks (always starts with bb0).
        reset_fill(&mut scratch.is_trap_blk, n_blocks, false);
        reset_fill(&mut scratch.has_call_blk, n_blocks, false);
        reset_fill(&mut scratch.has_store_blk, n_blocks, false);
        reset_fill(&mut scratch.has_unchecked_mem_blk, n_blocks, false);
        for &b in &scratch.postorder {
            let bb = &ir.blocks[b as usize];
            let mut trap = matches!(bb.term, Term::Unreachable | Term::ThrowActive);
            let mut call = matches!(
                bb.term,
                Term::ReturnCall { .. }
                    | Term::ReturnCallIndirect { .. }
                    | Term::CallCatch { .. }
                    | Term::CallIndirectCatch { .. }
            );
            let mut store = false;
            let mut unchecked_mem = false;
            for inst in &bb.insts {
                match inst.op {
                    Op::Trap(_) | Op::MemGrow(_) | Op::MemGrowIdx { .. } | Op::TableGrow { .. } => {
                        trap = true
                    }
                    Op::Call { .. } | Op::CallIndirect { .. } => call = true,
                    op if op.is_cont_call() => call = true,
                    Op::Store { checked, .. } | Op::V128StoreLane { checked, .. } => {
                        store = true;
                        if !checked {
                            unchecked_mem = true;
                        }
                    }
                    Op::StoreMem { .. }
                    | Op::V128StoreLaneMem { .. }
                    | Op::AtomicStore { .. }
                    | Op::AtomicRmw { .. }
                    | Op::AtomicCmpxchg { .. } => {
                        store = true;
                        unchecked_mem = true;
                    }
                    Op::StoreScaled { .. } => {
                        store = true;
                    }
                    Op::Load { checked: false, .. }
                    | Op::LoadMem { .. }
                    | Op::AtomicLoad { .. }
                    | Op::AtomicWait { .. }
                    | Op::AtomicNotify { .. }
                    | Op::V128LoadLane { checked: false, .. }
                    | Op::V128LoadLaneMem { .. }
                    | Op::BoundsCheck { .. }
                    | Op::MemCopy { .. }
                    | Op::MemCopyIdx { .. }
                    | Op::MemFill { .. }
                    | Op::MemFillIdx { .. }
                    | Op::MemInit { .. }
                    | Op::TableInit { .. }
                    | Op::TableCopy { .. }
                    | Op::TableFill { .. }
                    | Op::MemCopyConst {
                        dst_checked: false, ..
                    }
                    | Op::MemCopyConst {
                        src_checked: false, ..
                    }
                    | Op::MemFillConst { checked: false, .. } => {
                        unchecked_mem = true;
                    }
                    Op::MemCopyConst { .. } | Op::MemFillConst { .. } => store = true,
                    _ => {}
                }
            }
            scratch.is_trap_blk[b as usize] = trap;
            scratch.has_call_blk[b as usize] = call;
            scratch.has_store_blk[b as usize] = store;
            scratch.has_unchecked_mem_blk[b as usize] = unchecked_mem;
        }
        // Backward propagation in reverse RPO: any non-entry block whose every successor is a
        // cold trap/unreachable block (e.g., error-formatting or abort-call helper blocks before
        // `unreachable`) is itself cold and sunk to the function tail.
        for &b in scratch.postorder.iter().rev() {
            let bu = b as usize;
            if b == 0 || scratch.is_trap_blk[bu] {
                continue;
            }
            let ss = scratch.succ_offs[bu] as usize;
            let se = scratch.succ_offs[bu + 1] as usize;
            if ss < se
                && scratch.succ_data[ss..se]
                    .iter()
                    .all(|&s| scratch.is_trap_blk[s as usize])
            {
                scratch.is_trap_blk[bu] = true;
            }
        }

        let succ_offs_ro = &scratch.succ_offs;
        let succ_data_ro = &scratch.succ_data;
        let is_trap_blk = &scratch.is_trap_blk;
        let has_call_blk = &scratch.has_call_blk;
        let has_store_blk = &scratch.has_store_blk;
        let has_unchecked_mem_blk = &scratch.has_unchecked_mem_blk;
        let rpo_pos_ro = &scratch.rpo_pos;
        let rpo_depth_ro = &scratch.rpo_depth;
        let func_bi = ir.func_index.saturating_sub(cfg.n_imports) as u32;
        let pgo_edges = pgo.filter(|p| p.has_func_edges(func_bi));
        let cand_score = |cur: u32, cand: u32, is_then: bool, placed: &[bool]| -> i32 {
            let mut s = 0i32;
            if is_trap_blk[cand as usize] {
                s += 1000;
            } else if pgo_edges.is_some_and(|p| p.is_cold_edge_site(func_bi, cand)) {
                s += 400;
            }
            let cur_ri = rpo_pos_ro[cur as usize] as usize;
            let cand_ri = rpo_pos_ro[cand as usize] as usize;
            let cur_d = if cur_ri < rpo_depth_ro.len() {
                rpo_depth_ro[cur_ri]
            } else {
                0
            };
            let cand_d = if cand_ri < rpo_depth_ro.len() {
                rpo_depth_ro[cand_ri]
            } else {
                0
            };
            if cur_d >= 2 {
                if cand_d >= cur_d {
                    s -= 300;
                } else {
                    s += 300;
                }
            }
            if is_then
                && let Term::CmpBranch { kind, a, b, .. } = ir.blocks[cur as usize].term
                && matches!(
                    kind,
                    super::ir::CmpBranchKind::F32(_) | super::ir::CmpBranchKind::F64(_)
                )
                && a != b
            {
                s += 500;
            }
            let cbb = &ir.blocks[cand as usize];
            let ss = succ_offs_ro[cand as usize] as usize;
            let se = succ_offs_ro[cand as usize + 1] as usize;
            let backedges_to_placed_hdr = succ_data_ro[ss..se]
                .iter()
                .any(|&x| placed[x as usize] && ir.blocks[x as usize].is_loop_header);
            if (cbb.is_loop_header || backedges_to_placed_hdr) && cand_d >= cur_d {
                s -= 100;
            }
            if has_call_blk[cand as usize] {
                s += 40;
            }
            if has_store_blk[cand as usize] {
                s += 20;
            }
            if !cbb.is_loop_header && cbb.insts.len() > 4 {
                s += 10;
            }
            let mut unchecked = has_unchecked_mem_blk[cand as usize];
            if !unchecked
                && cbb.insts.is_empty()
                && let Term::CmpBranch { then_bb, .. } | Term::BranchIf { then_bb, .. } = cbb.term
            {
                unchecked = has_unchecked_mem_blk[then_bb.0 as usize];
            }
            if unchecked {
                s += 15;
            }
            s
        };

        let mut block_order = Vec::with_capacity(n_ord);
        reset_fill(&mut scratch.placed, n_blocks, false);
        let placed = &mut scratch.placed;
        // Pass 1: place all hot / non-trap blocks in contiguous traces (sinking cold trap/abort
        // blocks out of hot loops so they neither pollute I-cache nor split/clobber hot ranges).
        // Pass 2: append remaining cold trap/unreachable blocks at the tail of the function.
        for pass in 0..2 {
            for &seed in &scratch.postorder {
                if placed[seed as usize] {
                    continue;
                }
                if pass == 0
                    && seed != 0
                    && (is_trap_blk[seed as usize]
                        || pgo_edges.is_some_and(|p| p.is_cold_edge_site(func_bi, seed)))
                {
                    continue;
                }
                let mut cur = seed;
                loop {
                    placed[cur as usize] = true;
                    block_order.push(cur);
                    let next = match ir.blocks[cur as usize].term {
                        Term::Jump { target, .. } => (!placed[target.0 as usize]
                            && (pass == 1 || !is_trap_blk[target.0 as usize]))
                            .then_some(target.0),
                        Term::BranchIf {
                            then_bb, else_bb, ..
                        }
                        | Term::CmpBranch {
                            then_bb, else_bb, ..
                        } => {
                            let t_ok = !placed[then_bb.0 as usize];
                            let e_ok = !placed[else_bb.0 as usize] && else_bb != then_bb;
                            match (t_ok, e_ok) {
                                (true, true) => {
                                    let mut ts = cand_score(cur, then_bb.0, true, placed);
                                    let mut es = cand_score(cur, else_bb.0, false, placed);
                                    if let Some(p) = pgo_edges
                                        && let Some(prefer_then) = p.preferred_branch_succ(
                                            func_bi, cur, then_bb.0, else_bb.0,
                                        )
                                    {
                                        if prefer_then {
                                            ts -= 600;
                                        } else {
                                            es -= 600;
                                        }
                                    }
                                    // Prefer linear fallthrough on triangle `if` diamonds
                                    // (`cur -> arm -> merge`, e.g. `if right < end { ... }`) so
                                    // the single-pred arm falls straight into `merge` without a
                                    // forward jump + unconditional jump back!
                                    let resolve_merge = |b: u32| -> u32 {
                                        let bb = &ir.blocks[b as usize];
                                        if bb.params.is_empty()
                                            && bb.insts.is_empty()
                                            && let Term::Jump { target, .. } = bb.term
                                        {
                                            target.0
                                        } else {
                                            b
                                        }
                                    };
                                    let is_tri = |arm: u32, merge: u32| -> bool {
                                        let eff_merge = resolve_merge(merge);
                                        !is_trap_blk[arm as usize]
                                            && !has_call_blk[arm as usize]
                                            && !ir.blocks[arm as usize].is_loop_header
                                            && ir.blocks[arm as usize].preds == 1
                                            && matches!(
                                                ir.blocks[arm as usize].term,
                                                Term::Jump { target, .. } if target.0 == merge || target.0 == eff_merge
                                            )
                                    };
                                    if is_tri(then_bb.0, else_bb.0) {
                                        ts -= 150;
                                    } else if is_tri(else_bb.0, then_bb.0) {
                                        es -= 150;
                                    }
                                    let best = if (ts, rpo_pos_ro[then_bb.0 as usize])
                                        <= (es, rpo_pos_ro[else_bb.0 as usize])
                                    {
                                        then_bb.0
                                    } else {
                                        else_bb.0
                                    };
                                    (pass == 1 || !is_trap_blk[best as usize]).then_some(best)
                                }
                                (true, false) => (pass == 1 || !is_trap_blk[then_bb.0 as usize])
                                    .then_some(then_bb.0),
                                (false, true) => (pass == 1 || !is_trap_blk[else_bb.0 as usize])
                                    .then_some(else_bb.0),
                                (false, false) => None,
                            }
                        }
                        Term::CallCatch { ok_bb, .. } | Term::CallIndirectCatch { ok_bb, .. } => {
                            (!placed[ok_bb.0 as usize]
                                && (pass == 1 || !is_trap_blk[ok_bb.0 as usize]))
                                .then_some(ok_bb.0)
                        }
                        Term::BrTable { .. }
                        | Term::Return { .. }
                        | Term::ReturnCall { .. }
                        | Term::ReturnCallIndirect { .. }
                        | Term::ThrowActive
                        | Term::Unreachable => None,
                    };
                    match next {
                        Some(nxt) => cur = nxt,
                        None => break,
                    }
                }
            }
        }
        reset_fill(&mut scratch.block_pos_in_order, n_blocks, u32::MAX);
        for (oi, &b) in block_order.iter().enumerate() {
            scratch.block_pos_in_order[b as usize] = oi as u32;
        }
        block_order
    };
    let n_ord = scratch.postorder.len();

    // 2. Assign linear program positions (2 ticks per instruction: even=use, odd=def).
    reset_fill(&mut scratch.block_start, n_ord, 0u32);
    reset_fill(&mut scratch.block_end, n_ord, 0u32);
    let block_start = &mut scratch.block_start;
    let block_end = &mut scratch.block_end;
    reset_fill(&mut scratch.def_pos, n_vals, u32::MAX);
    reset_fill(&mut scratch.def_block, n_vals, u32::MAX);
    reset_fill(&mut scratch.last_use, n_vals, 0u32);
    reset_fill(&mut scratch.cross_block, n_vals, false);
    reset_fill(&mut scratch.val_remat, n_vals, None);
    reset_fill(&mut scratch.val_remat_addr, n_vals, None);
    scratch.clobbers.clear();
    let def_pos = &mut scratch.def_pos;
    let def_block = &mut scratch.def_block;
    let last_use = &mut scratch.last_use;
    let cross_block = &mut scratch.cross_block;
    let val_remat = &mut scratch.val_remat;
    let val_remat_addr = &mut scratch.val_remat_addr;
    let clobbers = &mut scratch.clobbers;
    let mut slp_bcast_avoid_xmm0: Vec<u32> = Vec::new();
    scratch.gc_safepoint_pos.clear();
    scratch.gc_call_safepoint_pos.clear();
    let gc_safepoint_pos = &mut scratch.gc_safepoint_pos;
    let gc_call_safepoint_pos = &mut scratch.gc_call_safepoint_pos;
    let gc_safepoint_blocks = &mut scratch.gc_safepoint_blocks;
    reset_fill(
        gc_safepoint_blocks,
        if ir.uses_gc { n_ord } else { 0 },
        false,
    );
    let mut max_outgoing_arg_bytes = 0i32;
    let mut max_ret_buf_bytes = 0i32;
    let mut max_cont_buf_words = 0usize;
    let mut needs_store_saved_r15 = false;
    let self_param_stack_bytes =
        layout_args_stack_bytes(ir.params.iter().map(|&pv| ir.val_tys[pv.0 as usize]))?;

    let mut tick = 0u32;
    let mut scan_steps: usize = 0;
    for (oi, &bid) in block_order.iter().enumerate() {
        let bb = &ir.blocks[bid as usize];
        block_start[oi] = tick;
        for &p in &bb.params {
            let vi = p.0 as usize;
            def_pos[vi] = tick;
            def_block[vi] = oi as u32;
            // Ensure all params of the same block overlap on `[tick, tick + 1]` so they get distinct locations.
            if last_use[vi] < tick + 1 {
                last_use[vi] = tick + 1;
            }
        }
        tick += 2;
        if cfg.is_store && cfg.consume_fuel && (bid == 0 || bb.is_loop_header) {
            // `HELPER_STORE_FUEL_YIELD` is preserve-all, but requires 16B stack alignment before `call`.
            clobbers.push(Clobber {
                pos: tick,
                gp_mask: 0,
                xmm_mask: 0,
            });
            if ir.uses_gc {
                gc_safepoint_pos.push(tick);
                gc_safepoint_blocks[oi] = true;
            }
        }
        for inst in &bb.insts {
            scan_steps += 1;
            if let Some(bg) = budget
                && (scan_steps & 4095) == 0
            {
                bg.check_deadline()?;
            }
            let pos_use = tick;
            let pos_def = tick + 1;
            let is_gc_alloc = ir.uses_gc && inst.op.is_gc_alloc();
            inst.op.for_each_use(&ir.val_pool, |v| {
                let vi = v.0 as usize;
                if def_block[vi] != oi as u32 {
                    cross_block[vi] = true;
                }
                if pos_use > last_use[vi] {
                    last_use[vi] = pos_use;
                }
            });
            if is_gc_alloc {
                gc_safepoint_pos.push(pos_use);
                gc_safepoint_blocks[oi] = true;
            }
            match inst.op {
                Op::Call { args, rets, .. } | Op::CallIndirect { args, rets, .. } => {
                    if cfg.is_store
                        && match inst.op {
                            Op::Call { func, .. } => ir.callee_may_switch_context(func),
                            Op::CallIndirect { .. } => true,
                            _ => false,
                        }
                    {
                        needs_store_saved_r15 = true;
                    }
                    if ir.uses_gc {
                        gc_safepoint_pos.push(pos_use);
                        gc_call_safepoint_pos.push(pos_use);
                        gc_safepoint_blocks[oi] = true;
                    }
                    clobbers.push(Clobber {
                        pos: pos_use,
                        gp_mask: MASK_GP_CALLER,
                        xmm_mask: MASK_XMM_CALLER,
                    });
                    let arg_stack_bytes = layout_args_stack_bytes(
                        ir.pool_slice(args)
                            .iter()
                            .map(|&av| ir.val_tys[av.0 as usize]),
                    )?;
                    if arg_stack_bytes > max_outgoing_arg_bytes {
                        max_outgoing_arg_bytes = arg_stack_bytes;
                    }
                    let ret_slice = ir.pool_slice(rets);
                    for &rv in ret_slice {
                        let vi = rv.0 as usize;
                        def_pos[vi] = pos_def;
                        def_block[vi] = oi as u32;
                        if last_use[vi] < pos_def + 1 {
                            last_use[vi] = pos_def + 1;
                        }
                    }
                    let ret_stack_bytes = layout_rets_stack_bytes(
                        ret_slice.iter().map(|&rv| ir.val_tys[rv.0 as usize]),
                    )?;
                    if ret_stack_bytes > max_ret_buf_bytes {
                        max_ret_buf_bytes = ret_stack_bytes;
                    }
                }
                op if op.is_cont_call() => {
                    let words = cont_op_buf_words(ir, &op);
                    if words > max_cont_buf_words {
                        max_cont_buf_words = words;
                    }
                    if ir.uses_gc {
                        gc_safepoint_pos.push(pos_use);
                        gc_call_safepoint_pos.push(pos_use);
                        gc_safepoint_blocks[oi] = true;
                    }
                    clobbers.push(Clobber {
                        pos: pos_use,
                        gp_mask: MASK_GP_CALLER,
                        xmm_mask: MASK_XMM_CALLER,
                    });
                }
                Op::MemCopy { .. }
                | Op::MemCopyIdx { .. }
                | Op::MemInit { .. }
                | Op::TableInit { .. }
                | Op::TableCopy { .. }
                | Op::TableGrow { .. }
                | Op::TableFill { .. }
                | Op::ArrayNew { .. }
                | Op::ArrayNewDefault { .. }
                | Op::ArrayNewData { .. }
                | Op::ArrayNewElem { .. }
                | Op::ArrayFill { .. }
                | Op::ArrayCopy { .. }
                | Op::ArrayInitData { .. }
                | Op::ArrayInitElem { .. }
                | Op::AtomicWait { .. }
                | Op::AtomicNotify { .. } => {
                    let (gp_mask, xmm_mask) = helper_clobbers(HelperKind::MemCopy);
                    clobbers.push(Clobber {
                        pos: pos_use,
                        gp_mask,
                        xmm_mask,
                    });
                }
                Op::AtomicRmw { op, .. } => {
                    let gp_mask = match op {
                        super::ir::AtomicRmwOp::And
                        | super::ir::AtomicRmwOp::Or
                        | super::ir::AtomicRmwOp::Xor => {
                            (1u16 << Gp::Rax.id()) | (1u16 << Gp::Rcx.id())
                        }
                        _ => 1u16 << Gp::Rax.id(),
                    };
                    clobbers.push(Clobber {
                        pos: pos_use,
                        gp_mask,
                        xmm_mask: 0,
                    });
                }
                Op::AtomicCmpxchg { .. } => {
                    clobbers.push(Clobber {
                        pos: pos_use,
                        gp_mask: 1u16 << Gp::Rax.id(),
                        xmm_mask: 0,
                    });
                }
                Op::MemFill { .. } | Op::MemFillIdx { .. } => {
                    let (gp_mask, xmm_mask) = helper_clobbers(HelperKind::MemFill);
                    clobbers.push(Clobber {
                        pos: pos_use,
                        gp_mask,
                        xmm_mask,
                    });
                }
                Op::MemGrow(_) | Op::MemGrowIdx { .. } => {
                    let (gp_mask, xmm_mask) = helper_clobbers(HelperKind::MemGrow);
                    clobbers.push(Clobber {
                        pos: pos_use,
                        gp_mask,
                        xmm_mask,
                    });
                }
                Op::Trunc(_, _) => {
                    let (gp_mask, xmm_mask) = helper_clobbers(HelperKind::Trunc);
                    clobbers.push(Clobber {
                        pos: pos_use,
                        gp_mask,
                        xmm_mask,
                    });
                }
                Op::I32Bin(op, _, _) | Op::I64Bin(op, _, _) => match op {
                    IntBinOp::DivS
                    | IntBinOp::DivU
                    | IntBinOp::DivUNz
                    | IntBinOp::RemS
                    | IntBinOp::RemU
                    | IntBinOp::RemUNz
                    | IntBinOp::MulHiS
                    | IntBinOp::MulHiU => {
                        clobbers.push(Clobber {
                            pos: pos_use,
                            gp_mask: MASK_RAX_RDX,
                            xmm_mask: 0,
                        });
                    }
                    IntBinOp::Shl | IntBinOp::ShrS | IntBinOp::ShrU => {
                        if !cfg.has_bmi2 {
                            clobbers.push(Clobber {
                                pos: pos_use,
                                gp_mask: MASK_RCX,
                                xmm_mask: 0,
                            });
                        }
                    }
                    IntBinOp::Rotl | IntBinOp::Rotr => {
                        clobbers.push(Clobber {
                            pos: pos_use,
                            gp_mask: MASK_RCX,
                            xmm_mask: 0,
                        });
                    }
                    _ => {}
                },
                Op::I64BinImm(
                    op @ (IntBinOp::DivS | IntBinOp::DivU | IntBinOp::RemS | IntBinOp::RemU),
                    _,
                    imm,
                ) => {
                    let is_pow2 = if matches!(op, IntBinOp::DivU | IntBinOp::RemU) {
                        u64::from(imm as u32).is_power_of_two()
                    } else {
                        i64::from(imm).unsigned_abs().is_power_of_two()
                    };
                    if !is_pow2 {
                        clobbers.push(Clobber {
                            pos: pos_use,
                            gp_mask: MASK_RAX_RDX,
                            xmm_mask: 0,
                        });
                    }
                }
                Op::F64AxpyLoop { .. } | Op::VecReduceLoop { .. } => {
                    clobbers.push(Clobber {
                        pos: pos_use,
                        gp_mask: MASK_RAX_RDX | MASK_RCX,
                        xmm_mask: (1 << 0) | (1 << 1) | (1 << 2),
                    });
                }
                Op::VecElemLoop { .. } => {
                    clobbers.push(Clobber {
                        pos: pos_use,
                        gp_mask: MASK_RAX_RDX | MASK_RCX | (1 << Gp::Rsi.id()),
                        xmm_mask: (1 << 0) | (1 << 1) | (1 << 2),
                    });
                }
                Op::SimdOuterLoop { .. } => {
                    clobbers.push(Clobber {
                        pos: pos_use,
                        gp_mask: MASK_RAX_RDX
                            | MASK_RCX
                            | (1 << Gp::Rsi.id())
                            | (1 << Gp::Rdi.id()),
                        xmm_mask: 0x3fff,
                    });
                }
                Op::PgoRecordCi { .. } => {
                    clobbers.push(Clobber {
                        pos: pos_use,
                        gp_mask: 1 << Gp::Rax.id(),
                        xmm_mask: 0,
                    });
                }
                Op::SlpWideChain { desc_idx, args } if !cfg.allow_xmm16_31 => {
                    clobbers.push(Clobber {
                        pos: pos_use,
                        gp_mask: 0,
                        xmm_mask: 1 << 0,
                    });
                    let n_loads = ir.wide_chains[desc_idx as usize].n_loads as usize;
                    for &bv in &ir.pool_slice(args)[1 + n_loads..] {
                        slp_bcast_avoid_xmm0.push(bv.0);
                    }
                }
                Op::ExnAlloc { .. } if cfg.is_store => {
                    // `HELPER_STORE_EXN_ALLOC` is preserve-all, but still requires 16B stack alignment before `call`.
                    clobbers.push(Clobber {
                        pos: pos_use,
                        gp_mask: 0,
                        xmm_mask: 0,
                    });
                }
                _ => {}
            }
            if let Some(res) = inst.res {
                let vi = res.0 as usize;
                def_pos[vi] = pos_def;
                def_block[vi] = oi as u32;
                if last_use[vi] < pos_def {
                    last_use[vi] = pos_def;
                }
                val_remat[vi] = match inst.op {
                    Op::ConstI32(c) => Some(RematConst::I32(c)),
                    Op::ConstI64(c) => Some(RematConst::I64(c)),
                    Op::ConstF32(b) => Some(RematConst::F32(b)),
                    Op::ConstF64(b) => Some(RematConst::F64(b)),
                    Op::GcNull | Op::ExternNull => Some(RematConst::I64(0)),
                    Op::GcConstI31(enc) => Some(RematConst::I64(i64::from(enc))),
                    Op::ExternConstI31(enc) => {
                        Some(RematConst::I64((GC_EXT_I31_TAG_HI | u64::from(enc)) as i64))
                    }
                    _ => None,
                };
                val_remat_addr[vi] = match inst.op {
                    Op::I32BinImm(IntBinOp::Add, base, disp) if disp != 0 => {
                        Some((base.0, disp, false))
                    }
                    Op::I64BinImm(IntBinOp::Add, base, disp) if disp != 0 => {
                        Some((base.0, disp, true))
                    }
                    _ => None,
                };
            }
            tick += 2;
        }
        let pos_term = tick;
        match bb.term {
            Term::CallCatch {
                func,
                args,
                ok_bb,
                catch_args,
                ..
            } => {
                if cfg.is_store && ir.callee_may_switch_context(func) {
                    needs_store_saved_r15 = true;
                }
                for &v in ir.pool_slice(args) {
                    let vi = v.0 as usize;
                    if def_block[vi] != oi as u32 {
                        cross_block[vi] = true;
                    }
                    if pos_term > last_use[vi] {
                        last_use[vi] = pos_term;
                    }
                }
                for &v in ir.pool_slice(catch_args) {
                    let vi = v.0 as usize;
                    if def_block[vi] != oi as u32 {
                        cross_block[vi] = true;
                    }
                    if pos_term + 1 > last_use[vi] {
                        last_use[vi] = pos_term + 1;
                    }
                }
                clobbers.push(Clobber {
                    pos: pos_term,
                    gp_mask: MASK_GP_CALLER,
                    xmm_mask: MASK_XMM_CALLER,
                });
                if ir.uses_gc {
                    gc_safepoint_pos.push(pos_term);
                    gc_call_safepoint_pos.push(pos_term);
                    gc_safepoint_blocks[oi] = true;
                }
                let arg_stack_bytes = layout_args_stack_bytes(
                    ir.pool_slice(args)
                        .iter()
                        .map(|&av| ir.val_tys[av.0 as usize]),
                )?;
                if arg_stack_bytes > max_outgoing_arg_bytes {
                    max_outgoing_arg_bytes = arg_stack_bytes;
                }
                let ret_stack_bytes = layout_rets_stack_bytes(
                    ir.blocks[ok_bb.0 as usize]
                        .params
                        .iter()
                        .map(|&rv| ir.val_tys[rv.0 as usize]),
                )?;
                if ret_stack_bytes > max_ret_buf_bytes {
                    max_ret_buf_bytes = ret_stack_bytes;
                }
            }
            Term::CallIndirectCatch {
                idx,
                args,
                ok_bb,
                catch_args,
                ..
            } => {
                if cfg.is_store {
                    needs_store_saved_r15 = true;
                }
                {
                    let vi = idx.0 as usize;
                    if def_block[vi] != oi as u32 {
                        cross_block[vi] = true;
                    }
                    if pos_term > last_use[vi] {
                        last_use[vi] = pos_term;
                    }
                }
                for &v in ir.pool_slice(args) {
                    let vi = v.0 as usize;
                    if def_block[vi] != oi as u32 {
                        cross_block[vi] = true;
                    }
                    if pos_term > last_use[vi] {
                        last_use[vi] = pos_term;
                    }
                }
                for &v in ir.pool_slice(catch_args) {
                    let vi = v.0 as usize;
                    if def_block[vi] != oi as u32 {
                        cross_block[vi] = true;
                    }
                    if pos_term + 1 > last_use[vi] {
                        last_use[vi] = pos_term + 1;
                    }
                }
                clobbers.push(Clobber {
                    pos: pos_term,
                    gp_mask: MASK_GP_CALLER,
                    xmm_mask: MASK_XMM_CALLER,
                });
                if ir.uses_gc {
                    gc_safepoint_pos.push(pos_term);
                    gc_call_safepoint_pos.push(pos_term);
                    gc_safepoint_blocks[oi] = true;
                }
                let arg_stack_bytes = layout_args_stack_bytes(
                    ir.pool_slice(args)
                        .iter()
                        .map(|&av| ir.val_tys[av.0 as usize]),
                )?;
                if arg_stack_bytes > max_outgoing_arg_bytes {
                    max_outgoing_arg_bytes = arg_stack_bytes;
                }
                let ret_stack_bytes = layout_rets_stack_bytes(
                    ir.blocks[ok_bb.0 as usize]
                        .params
                        .iter()
                        .map(|&rv| ir.val_tys[rv.0 as usize]),
                )?;
                if ret_stack_bytes > max_ret_buf_bytes {
                    max_ret_buf_bytes = ret_stack_bytes;
                }
            }
            Term::ReturnCall { args, .. } | Term::ReturnCallIndirect { args, .. } => {
                bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                    let vi = v.0 as usize;
                    if def_block[vi] != oi as u32 {
                        cross_block[vi] = true;
                    }
                    if pos_term > last_use[vi] {
                        last_use[vi] = pos_term;
                    }
                });
                let arg_stack_bytes = layout_args_stack_bytes(
                    ir.pool_slice(args)
                        .iter()
                        .map(|&av| ir.val_tys[av.0 as usize]),
                )?;
                if cfg.is_store {
                    max_outgoing_arg_bytes = max_outgoing_arg_bytes.max(arg_stack_bytes);
                } else if arg_stack_bytes > self_param_stack_bytes {
                    clobbers.push(Clobber {
                        pos: pos_term,
                        gp_mask: MASK_GP_CALLER,
                        xmm_mask: MASK_XMM_CALLER,
                    });
                    if ir.uses_gc {
                        gc_safepoint_pos.push(pos_term);
                        gc_call_safepoint_pos.push(pos_term);
                        gc_safepoint_blocks[oi] = true;
                    }
                    if arg_stack_bytes > max_outgoing_arg_bytes {
                        max_outgoing_arg_bytes = arg_stack_bytes;
                    }
                }
            }
            _ => {
                bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                    let vi = v.0 as usize;
                    if def_block[vi] != oi as u32 {
                        cross_block[vi] = true;
                    }
                    if pos_term > last_use[vi] {
                        last_use[vi] = pos_term;
                    }
                });
            }
        }
        block_end[oi] = if matches!(
            bb.term,
            Term::CallCatch { .. } | Term::CallIndirectCatch { .. }
        ) {
            pos_term + 2
        } else {
            pos_term + 1
        };
        tick += 2;
    }

    // 3. Exact cross-block liveness ONLY for values with `cross_block[v] == true`.
    reset_fill(&mut scratch.cb_id, n_vals, u32::MAX);
    scratch.cb_vals.clear();
    let cb_id = &mut scratch.cb_id;
    let cb_vals = &mut scratch.cb_vals;
    for vi in 0..n_vals {
        if cross_block[vi] && def_pos[vi] != u32::MAX {
            cb_id[vi] = cb_vals.len() as u32;
            cb_vals.push(vi as u32);
        }
    }
    let n_cb = cb_vals.len();
    let rpo = &scratch.postorder;
    let rpo_pos = &scratch.rpo_pos;
    let block_pos_in_order = &scratch.block_pos_in_order;
    let succ_offs = &scratch.succ_offs;
    let succ_data = &scratch.succ_data;
    let has_backedge = n_cb > 0
        && rpo.iter().enumerate().any(|(ri, &bid)| {
            let ss = succ_offs[bid as usize] as usize;
            let se = succ_offs[bid as usize + 1] as usize;
            succ_data[ss..se].iter().any(|&sid| {
                let sri = rpo_pos[sid as usize];
                sri != u32::MAX && sri <= ri as u32
            })
        });
    const MAX_SEGS_PER_VAL: usize = 64;
    const MAX_SEG_SLOTS_PER_FN: usize = 65_536;
    const SCRATCH_RECYCLE_CAP: usize = 4096;
    // Declare `_liveness_guard` BEFORE `cb_*` and `segs_pool` so Rust's LIFO drop order
    // guarantees all liveness buffers drop BEFORE releasing the reservation even on early return.
    let mut _liveness_guard = None;
    let mut cb_seg_first: Vec<(u32, u32)> = Vec::new();
    let mut cb_seg_extra_idx: Vec<u32> = Vec::new();
    let mut cb_extra_vecs: Vec<Vec<(u32, u32)>> = Vec::new();
    let mut cb_seg_overflow: Vec<bool> = Vec::new();
    let mut saved_live_in: Vec<u64> = Vec::new();
    let mut saved_live_out: Vec<u64> = Vec::new();
    let mut saved_live_words: usize = 0;
    let mut saved_sparse_live_in: Vec<Vec<u32>> = Vec::new();
    let mut saved_sparse_live_out: Vec<Vec<u32>> = Vec::new();
    let mut has_exact_segs = false;
    if n_cb > 0 {
        let words = n_cb.div_ceil(64);
        let matrix_words = n_ord
            .checked_mul(words)
            .ok_or("x64: liveness table size overflow")?;
        let matrix_bytes = matrix_words
            .checked_mul(4 * 8)
            .ok_or("x64: liveness table size overflow")?;
        // Account for BOTH `cb_hull` (8 B/val) and `last_use_in_blk` scratch (8 B/val).
        let hull_and_scratch_bytes = n_cb
            .checked_mul(2 * std::mem::size_of::<(u32, u32)>())
            .ok_or("x64: liveness hull size overflow")?;
        let base_bytes = matrix_bytes
            .checked_add(hull_and_scratch_bytes)
            .ok_or("x64: liveness memory size overflow")?;
        if base_bytes > MAX_LIVENESS_BYTES {
            // Giant functions (e.g., multi-MB Wasm-GC runtime dispatchers with tens of thousands
            // of blocks and SSA values, where only a few dozen values are live at any block edge):
            // solve exact cross-block liveness using a sparse sorted-Vec<u32> predecessor worklist!
            let mut s_use: Vec<Vec<u32>> = (0..n_ord).map(|_| Vec::new()).collect();
            let mut s_def: Vec<Vec<u32>> = (0..n_ord).map(|_| Vec::new()).collect();
            let mut def_stamp: Vec<u32> = vec![0u32; n_cb];
            let mut use_stamp: Vec<u32> = vec![0u32; n_cb];
            let mut stamp: u32 = 0;
            let mut def_use_steps: usize = 0;
            for (oi, &bid) in block_order.iter().enumerate() {
                stamp = stamp.wrapping_add(1);
                if stamp == 0 {
                    def_stamp.fill(0);
                    use_stamp.fill(0);
                    stamp = 1;
                }
                let bb = &ir.blocks[bid as usize];
                for &p in &bb.params {
                    let c = cb_id[p.0 as usize];
                    if c != u32::MAX && def_stamp[c as usize] != stamp {
                        def_stamp[c as usize] = stamp;
                        s_def[oi].push(c);
                    }
                }
                for inst in &bb.insts {
                    def_use_steps += 1;
                    if let Some(bg) = budget
                        && (def_use_steps & 4095) == 0
                    {
                        bg.check_deadline()?;
                    }
                    inst.op.for_each_use(&ir.val_pool, |v| {
                        let c = cb_id[v.0 as usize];
                        if c != u32::MAX
                            && def_stamp[c as usize] != stamp
                            && use_stamp[c as usize] != stamp
                        {
                            use_stamp[c as usize] = stamp;
                            s_use[oi].push(c);
                        }
                    });
                    if let Some(r) = inst.res {
                        let c = cb_id[r.0 as usize];
                        if c != u32::MAX && def_stamp[c as usize] != stamp {
                            def_stamp[c as usize] = stamp;
                            s_def[oi].push(c);
                        }
                    }
                    match inst.op {
                        Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                            for &r in ir.pool_slice(rets) {
                                let c = cb_id[r.0 as usize];
                                if c != u32::MAX && def_stamp[c as usize] != stamp {
                                    def_stamp[c as usize] = stamp;
                                    s_def[oi].push(c);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                    let c = cb_id[v.0 as usize];
                    if c != u32::MAX
                        && def_stamp[c as usize] != stamp
                        && use_stamp[c as usize] != stamp
                    {
                        use_stamp[c as usize] = stamp;
                        s_use[oi].push(c);
                    }
                });
                super::sort::sort_u32(&mut s_use[oi]);
                super::sort::sort_u32(&mut s_def[oi]);
            }

            // Build predecessor adjacency in `block_order` space.
            let mut preds: Vec<Vec<u32>> = vec![Vec::new(); n_ord];
            for (oi, &bid) in block_order.iter().enumerate() {
                let ss = succ_offs[bid as usize] as usize;
                let se = succ_offs[bid as usize + 1] as usize;
                for &sid in &succ_data[ss..se] {
                    let soi = block_pos_in_order[sid as usize];
                    if soi != u32::MAX {
                        preds[soi as usize].push(oi as u32);
                    }
                }
            }

            // Seed worklist in reverse RPO order (exact 1-pass convergence on DAGs).
            let mut s_live_in: Vec<Vec<u32>> = vec![Vec::new(); n_ord];
            let mut s_live_out: Vec<Vec<u32>> = vec![Vec::new(); n_ord];
            let mut wl: std::collections::VecDeque<u32> =
                std::collections::VecDeque::with_capacity(n_ord);
            let mut in_wl = vec![false; n_ord];
            for &bid_u32 in rpo.iter().rev() {
                let oi = block_pos_in_order[bid_u32 as usize];
                if oi != u32::MAX && !in_wl[oi as usize] {
                    in_wl[oi as usize] = true;
                    wl.push_back(oi);
                }
            }
            let mut tmp_out: Vec<u32> = Vec::new();
            let mut tmp_in: Vec<u32> = Vec::new();
            let mut tmp_merge: Vec<u32> = Vec::new();
            let mut steps: usize = 0;
            let mut total_elems: usize = 0;
            let max_sparse_elems = budget
                .map_or(crate::x64::module::MAX_SPARSE_LIVENESS_ELEMS, |b| {
                    b.fn_limits().max_sparse_liveness_elems
                });
            while let Some(oi_u32) = wl.pop_front() {
                steps += 1;
                if let Some(bg) = budget
                    && (steps & 1023) == 0
                {
                    bg.check_deadline()?;
                }
                let oi = oi_u32 as usize;
                in_wl[oi] = false;
                let bid = block_order[oi] as usize;
                let ss = succ_offs[bid] as usize;
                let se = succ_offs[bid + 1] as usize;
                tmp_out.clear();
                for &sid in &succ_data[ss..se] {
                    let soi = block_pos_in_order[sid as usize];
                    if soi == u32::MAX {
                        continue;
                    }
                    let sin = &s_live_in[soi as usize];
                    if sin.is_empty() {
                        continue;
                    }
                    if tmp_out.is_empty() {
                        tmp_out.extend_from_slice(sin);
                    } else {
                        tmp_merge.clear();
                        let (mut a, mut b) = (0usize, 0usize);
                        while a < tmp_out.len() && b < sin.len() {
                            match tmp_out[a].cmp(&sin[b]) {
                                std::cmp::Ordering::Less => {
                                    tmp_merge.push(tmp_out[a]);
                                    a += 1;
                                }
                                std::cmp::Ordering::Greater => {
                                    tmp_merge.push(sin[b]);
                                    b += 1;
                                }
                                std::cmp::Ordering::Equal => {
                                    tmp_merge.push(tmp_out[a]);
                                    a += 1;
                                    b += 1;
                                }
                            }
                        }
                        tmp_merge.extend_from_slice(&tmp_out[a..]);
                        tmp_merge.extend_from_slice(&sin[b..]);
                        std::mem::swap(&mut tmp_out, &mut tmp_merge);
                    }
                }
                // tmp_in = s_use[oi] ∪ (tmp_out \ s_def[oi])
                tmp_in.clear();
                let u = &s_use[oi];
                let d = &s_def[oi];
                let (mut iu, mut io, mut id) = (0usize, 0usize, 0usize);
                while iu < u.len() || io < tmp_out.len() {
                    // Advance `io` past elements in `d`.
                    while io < tmp_out.len() {
                        while id < d.len() && d[id] < tmp_out[io] {
                            id += 1;
                        }
                        if id < d.len() && d[id] == tmp_out[io] {
                            io += 1;
                        } else {
                            break;
                        }
                    }
                    match (u.get(iu).copied(), tmp_out.get(io).copied()) {
                        (Some(uv), Some(ov)) => match uv.cmp(&ov) {
                            std::cmp::Ordering::Less => {
                                tmp_in.push(uv);
                                iu += 1;
                            }
                            std::cmp::Ordering::Greater => {
                                tmp_in.push(ov);
                                io += 1;
                            }
                            std::cmp::Ordering::Equal => {
                                tmp_in.push(uv);
                                iu += 1;
                                io += 1;
                            }
                        },
                        (Some(uv), None) => {
                            tmp_in.push(uv);
                            iu += 1;
                        }
                        (None, Some(ov)) => {
                            tmp_in.push(ov);
                            io += 1;
                        }
                        (None, None) => break,
                    }
                }
                if tmp_out != s_live_out[oi] {
                    total_elems = total_elems
                        .saturating_sub(s_live_out[oi].len())
                        .saturating_add(tmp_out.len());
                    s_live_out[oi].clear();
                    s_live_out[oi].extend_from_slice(&tmp_out);
                }
                if tmp_in != s_live_in[oi] {
                    total_elems = total_elems
                        .saturating_sub(s_live_in[oi].len())
                        .saturating_add(tmp_in.len());
                    if total_elems > max_sparse_elems {
                        return Err(format!(
                            "x64: function {} sparse liveness ({total_elems} elems) exceeds cap {max_sparse_elems}",
                            ir.func_index
                        ));
                    }
                    s_live_in[oi].clear();
                    s_live_in[oi].extend_from_slice(&tmp_in);
                    for &p_oi in &preds[oi] {
                        if !in_wl[p_oi as usize] {
                            in_wl[p_oi as usize] = true;
                            wl.push_back(p_oi);
                        }
                    }
                }
            }

            // Compute exact `cb_hull` from sparse `s_live_in`, `s_live_out`, and `s_def`.
            reset_fill(&mut scratch.cb_hull, n_cb, (u32::MAX, 0u32));
            reset_fill(&mut scratch.last_use_in_blk, n_cb, (u32::MAX, 0u32));
            let cb_hull = &mut scratch.cb_hull;
            let last_use_in_blk = &mut scratch.last_use_in_blk;
            let mut out_stamp = vec![0u32; n_cb];
            let mut seen_stamp = vec![0u32; n_cb];
            let mut blk_stamp: u32 = 0;
            for (oi, &bid) in block_order.iter().enumerate() {
                let oi_u32 = oi as u32;
                let bb = &ir.blocks[bid as usize];
                let bs = block_start[oi];
                let be = block_end[oi];
                let mut t = bs + 2;
                for inst in &bb.insts {
                    inst.op.for_each_use(&ir.val_pool, |v| {
                        let c = cb_id[v.0 as usize];
                        if c != u32::MAX {
                            last_use_in_blk[c as usize] = (oi_u32, t);
                        }
                    });
                    t += 2;
                }
                let pos_term = t;
                match bb.term {
                    Term::CallCatch {
                        args, catch_args, ..
                    } => {
                        for &v in ir.pool_slice(args) {
                            let c = cb_id[v.0 as usize];
                            if c != u32::MAX {
                                last_use_in_blk[c as usize] = (oi_u32, pos_term);
                            }
                        }
                        for &v in ir.pool_slice(catch_args) {
                            let c = cb_id[v.0 as usize];
                            if c != u32::MAX {
                                last_use_in_blk[c as usize] = (oi_u32, pos_term + 1);
                            }
                        }
                    }
                    Term::CallIndirectCatch {
                        idx,
                        args,
                        catch_args,
                        ..
                    } => {
                        let ci = cb_id[idx.0 as usize];
                        if ci != u32::MAX {
                            last_use_in_blk[ci as usize] = (oi_u32, pos_term);
                        }
                        for &v in ir.pool_slice(args) {
                            let c = cb_id[v.0 as usize];
                            if c != u32::MAX {
                                last_use_in_blk[c as usize] = (oi_u32, pos_term);
                            }
                        }
                        for &v in ir.pool_slice(catch_args) {
                            let c = cb_id[v.0 as usize];
                            if c != u32::MAX {
                                last_use_in_blk[c as usize] = (oi_u32, pos_term + 1);
                            }
                        }
                    }
                    _ => {
                        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                            let c = cb_id[v.0 as usize];
                            if c != u32::MAX {
                                last_use_in_blk[c as usize] = (oi_u32, pos_term);
                            }
                        });
                    }
                }
                blk_stamp = blk_stamp.wrapping_add(1);
                if blk_stamp == 0 {
                    out_stamp.fill(0);
                    seen_stamp.fill(0);
                    blk_stamp = 1;
                }
                for &c in &s_live_out[oi] {
                    out_stamp[c as usize] = blk_stamp;
                }
                for list in [&s_live_in[oi], &s_live_out[oi], &s_def[oi]] {
                    for &c_u32 in list {
                        let c = c_u32 as usize;
                        if seen_stamp[c] == blk_stamp {
                            continue;
                        }
                        seen_stamp[c] = blk_stamp;
                        let vi = cb_vals[c] as usize;
                        let s = if def_block[vi] == oi_u32 {
                            def_pos[vi]
                        } else {
                            bs
                        };
                        let is_out = out_stamp[c] == blk_stamp;
                        let e = if is_out {
                            be
                        } else if last_use_in_blk[c].0 == oi_u32 {
                            last_use_in_blk[c].1.max(s + 1)
                        } else {
                            s + 1
                        };
                        if s < cb_hull[c].0 {
                            cb_hull[c].0 = s;
                        }
                        if e > cb_hull[c].1 {
                            cb_hull[c].1 = e;
                        }
                    }
                }
            }
            saved_sparse_live_in = s_live_in;
            if ir.uses_gc && !gc_safepoint_pos.is_empty() {
                for (oi, out_v) in s_live_out.iter_mut().enumerate() {
                    if !gc_safepoint_blocks[oi] {
                        *out_v = Vec::new();
                    }
                }
                saved_sparse_live_out = s_live_out;
            }
        } else {
            // Budget exact live-range hole storage strictly inside the remaining `MAX_LIVENESS_BYTES`
            // headroom (at most 2 MiB) so parallel workers can never exceed the documented 16 MiB/fn
            // or 256 MiB aggregate liveness caps. First segment lives inline in `cb_seg_first` (zero
            // per-value heap allocation for contiguous live ranges!); only multi-segment values with
            // real live-range holes allocate an entry in `cb_extra_vecs`.
            // For `n_ord <= 2`, disjoint multi-block holes cannot exist, so skip exact segments completely!
            let flat_hdr_bytes = n_cb
                .saturating_mul(std::mem::size_of::<(u32, u32)>() + std::mem::size_of::<u32>() + 1);
            let remaining_cap = MAX_LIVENESS_BYTES.saturating_sub(base_bytes).min(2 << 20);
            let max_cap_per_val = n_ord.min(MAX_SEGS_PER_VAL).next_power_of_two().max(4);
            let seg_cap_slots = if n_ord > 2 && remaining_cap > flat_hdr_bytes {
                // 24 B per slot conservatively covers 8 B in `cb_extra_vecs` + Vec header share + 8 B in `segs_pool`.
                ((remaining_cap - flat_hdr_bytes) / 24)
                    .min(n_cb.saturating_mul(max_cap_per_val))
                    .min(MAX_SEG_SLOTS_PER_FN)
            } else {
                0
            };
            let seg_reserve_bytes = if seg_cap_slots > 0 {
                flat_hdr_bytes.saturating_add(seg_cap_slots.saturating_mul(24))
            } else {
                0
            };
            let total_liveness_bytes = base_bytes.saturating_add(seg_reserve_bytes);
            _liveness_guard = match budget {
                Some(b) => Some(b.reserve_liveness(total_liveness_bytes)?),
                None => None,
            };
            let mut live_use = std::mem::take(&mut scratch.live_use);
            let mut live_def = std::mem::take(&mut scratch.live_def);
            let mut live_in = std::mem::take(&mut scratch.live_in);
            let mut live_out = std::mem::take(&mut scratch.live_out);
            live_use.clear();
            live_use.resize(matrix_words, 0u64);
            live_def.clear();
            live_def.resize(matrix_words, 0u64);
            live_in.clear();
            live_in.resize(matrix_words, 0u64);
            live_out.clear();
            live_out.resize(matrix_words, 0u64);

            let set_bit = |buf: &mut [u64], oi: usize, bit: usize| {
                buf[oi * words + (bit >> 6)] |= 1u64 << (bit & 63);
            };
            let has_bit = |buf: &[u64], oi: usize, bit: usize| -> bool {
                (buf[oi * words + (bit >> 6)] & (1u64 << (bit & 63))) != 0
            };

            let mut def_use_steps: usize = 0;
            for (oi, &bid) in block_order.iter().enumerate() {
                let bb = &ir.blocks[bid as usize];
                for &p in &bb.params {
                    let c = cb_id[p.0 as usize];
                    if c != u32::MAX {
                        set_bit(&mut live_def, oi, c as usize);
                    }
                }
                for inst in &bb.insts {
                    def_use_steps += 1;
                    if let Some(bg) = budget
                        && (def_use_steps & 4095) == 0
                    {
                        bg.check_deadline()?;
                    }
                    inst.op.for_each_use(&ir.val_pool, |v| {
                        let c = cb_id[v.0 as usize];
                        if c != u32::MAX && !has_bit(&live_def, oi, c as usize) {
                            set_bit(&mut live_use, oi, c as usize);
                        }
                    });
                    if let Some(r) = inst.res {
                        let c = cb_id[r.0 as usize];
                        if c != u32::MAX {
                            set_bit(&mut live_def, oi, c as usize);
                        }
                    }
                    match inst.op {
                        Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                            for &r in ir.pool_slice(rets) {
                                let c = cb_id[r.0 as usize];
                                if c != u32::MAX {
                                    set_bit(&mut live_def, oi, c as usize);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                    let c = cb_id[v.0 as usize];
                    if c != u32::MAX && !has_bit(&live_def, oi, c as usize) {
                        set_bit(&mut live_use, oi, c as usize);
                    }
                });
            }

            let mut work_units: usize = 0;
            let mut changed = true;
            // Walk blocks in reverse RPO (exact topological order on acyclic CFGs):
            // DAGs converge in 1 single pass with zero verification pass, and cyclic CFGs converge in
            // minimum loop-depth iterations while producing bit-identical `live_in`/`live_out`.
            while changed {
                if let Some(b) = budget {
                    b.check_deadline()?;
                }
                changed = false;
                for &bid_u32 in rpo.iter().rev() {
                    let bid = bid_u32 as usize;
                    let oi = block_pos_in_order[bid] as usize;
                    let ss = succ_offs[bid] as usize;
                    let se = succ_offs[bid + 1] as usize;
                    for &sid in &succ_data[ss..se] {
                        let soi = block_pos_in_order[sid as usize];
                        if soi == u32::MAX {
                            continue;
                        }
                        let soi = soi as usize;
                        work_units = work_units.saturating_add(words);
                        let max_liveness_work = budget.map_or(MAX_LIVENESS_WORK_UNITS, |b| {
                            b.fn_limits().max_liveness_work_units
                        });
                        if work_units > max_liveness_work {
                            return Err(format!(
                                "x64: function {} liveness work ({work_units}) exceeds cap {max_liveness_work}",
                                ir.func_index
                            ));
                        }
                        for w in 0..words {
                            let old = live_out[oi * words + w];
                            let nv = old | live_in[soi * words + w];
                            if nv != old {
                                live_out[oi * words + w] = nv;
                                changed = true;
                            }
                        }
                    }
                    work_units = work_units.saturating_add(words);
                    let max_liveness_work = budget.map_or(MAX_LIVENESS_WORK_UNITS, |b| {
                        b.fn_limits().max_liveness_work_units
                    });
                    if work_units > max_liveness_work {
                        return Err(format!(
                            "x64: function {} liveness work ({work_units}) exceeds cap {max_liveness_work}",
                            ir.func_index
                        ));
                    }
                    for w in 0..words {
                        let nv = live_use[oi * words + w]
                            | (live_out[oi * words + w] & !live_def[oi * words + w]);
                        if nv != live_in[oi * words + w] {
                            live_in[oi * words + w] = nv;
                            changed = true;
                        }
                    }
                }
                if !has_backedge {
                    break;
                }
            }

            // Build exact sorted, merged per-block live-range segments within the budgeted `seg_cap_slots`
            // (preserving live-range holes while falling back any overflowing value to its exact hull).
            reset_fill(&mut scratch.cb_hull, n_cb, (u32::MAX, 0u32));
            if seg_cap_slots > 0 {
                has_exact_segs = true;
                cb_seg_first = std::mem::take(&mut scratch.cb_seg_first);
                cb_seg_first.clear();
                cb_seg_first.resize(n_cb, (u32::MAX, 0u32));
                cb_seg_extra_idx = std::mem::take(&mut scratch.cb_seg_extra_idx);
                cb_seg_extra_idx.clear();
                cb_seg_extra_idx.resize(n_cb, u32::MAX);
                cb_seg_overflow = std::mem::take(&mut scratch.cb_seg_overflow);
                cb_seg_overflow.clear();
                cb_seg_overflow.resize(n_cb, false);
            }
            let mut total_seg_cap_slots = 0usize;
            reset_fill(&mut scratch.last_use_in_blk, n_cb, (u32::MAX, 0u32));
            let cb_hull = &mut scratch.cb_hull;
            let last_use_in_blk = &mut scratch.last_use_in_blk;
            for (oi, &bid) in block_order.iter().enumerate() {
                if let Some(bg) = budget
                    && (oi & 4095) == 4095
                {
                    bg.check_deadline()?;
                }
                let oi_u32 = oi as u32;
                let bb = &ir.blocks[bid as usize];
                let bs = block_start[oi];
                let be = block_end[oi];
                let mut t = bs + 2;
                for inst in &bb.insts {
                    inst.op.for_each_use(&ir.val_pool, |v| {
                        let c = cb_id[v.0 as usize];
                        if c != u32::MAX {
                            last_use_in_blk[c as usize] = (oi_u32, t);
                        }
                    });
                    t += 2;
                }
                let pos_term = t;
                match bb.term {
                    Term::CallCatch {
                        args, catch_args, ..
                    } => {
                        for &v in ir.pool_slice(args) {
                            let c = cb_id[v.0 as usize];
                            if c != u32::MAX {
                                last_use_in_blk[c as usize] = (oi_u32, pos_term);
                            }
                        }
                        for &v in ir.pool_slice(catch_args) {
                            let c = cb_id[v.0 as usize];
                            if c != u32::MAX {
                                last_use_in_blk[c as usize] = (oi_u32, pos_term + 1);
                            }
                        }
                    }
                    Term::CallIndirectCatch {
                        idx,
                        args,
                        catch_args,
                        ..
                    } => {
                        let ci = cb_id[idx.0 as usize];
                        if ci != u32::MAX {
                            last_use_in_blk[ci as usize] = (oi_u32, pos_term);
                        }
                        for &v in ir.pool_slice(args) {
                            let c = cb_id[v.0 as usize];
                            if c != u32::MAX {
                                last_use_in_blk[c as usize] = (oi_u32, pos_term);
                            }
                        }
                        for &v in ir.pool_slice(catch_args) {
                            let c = cb_id[v.0 as usize];
                            if c != u32::MAX {
                                last_use_in_blk[c as usize] = (oi_u32, pos_term + 1);
                            }
                        }
                    }
                    _ => {
                        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                            let c = cb_id[v.0 as usize];
                            if c != u32::MAX {
                                last_use_in_blk[c as usize] = (oi_u32, pos_term);
                            }
                        });
                    }
                }
                for w in 0..words {
                    let mut bits = live_in[oi * words + w]
                        | live_out[oi * words + w]
                        | live_def[oi * words + w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let c = (w << 6) + tz;
                        let vi = cb_vals[c] as usize;
                        let s = if def_block[vi] == oi_u32 {
                            def_pos[vi]
                        } else {
                            bs
                        };
                        let is_out = (live_out[oi * words + w] & (1u64 << tz)) != 0;
                        let e = if is_out {
                            be
                        } else if last_use_in_blk[c].0 == oi_u32 {
                            last_use_in_blk[c].1.max(s + 1)
                        } else {
                            s + 1
                        };
                        if s < cb_hull[c].0 {
                            cb_hull[c].0 = s;
                        }
                        if e > cb_hull[c].1 {
                            cb_hull[c].1 = e;
                        }
                        if !has_exact_segs || cb_seg_overflow[c] {
                            continue;
                        }
                        let first = &mut cb_seg_first[c];
                        if first.0 == u32::MAX {
                            *first = (s, e);
                        } else if cb_seg_extra_idx[c] == u32::MAX {
                            if s <= first.1 + 1 {
                                if e > first.1 {
                                    first.1 = e;
                                }
                            } else if 4 > MAX_SEGS_PER_VAL
                                || total_seg_cap_slots.saturating_add(4) > seg_cap_slots
                            {
                                cb_seg_overflow[c] = true;
                            } else {
                                let mut v = Vec::new();
                                v.reserve_exact(4);
                                v.push(*first);
                                v.push((s, e));
                                total_seg_cap_slots += 4;
                                cb_seg_extra_idx[c] = cb_extra_vecs.len() as u32;
                                cb_extra_vecs.push(v);
                            }
                        } else {
                            let segs = &mut cb_extra_vecs[cb_seg_extra_idx[c] as usize];
                            let last = segs.last_mut().unwrap();
                            if s <= last.1 + 1 {
                                if e > last.1 {
                                    last.1 = e;
                                }
                            } else {
                                if segs.len() == segs.capacity() {
                                    let next_cap = segs.capacity().saturating_mul(2);
                                    let add_slots = next_cap.saturating_sub(segs.capacity());
                                    if next_cap > MAX_SEGS_PER_VAL
                                        || total_seg_cap_slots.saturating_add(add_slots)
                                            > seg_cap_slots
                                    {
                                        cb_seg_overflow[c] = true;
                                        total_seg_cap_slots =
                                            total_seg_cap_slots.saturating_sub(segs.capacity());
                                        segs.clear();
                                        segs.shrink_to_fit();
                                        continue;
                                    }
                                    segs.reserve_exact(add_slots);
                                    total_seg_cap_slots += add_slots;
                                }
                                segs.push((s, e));
                            }
                        }
                    }
                }
            }
            // Recycle small scratch matrices immediately; oversized ones drop here before `_liveness_guard`.
            if live_use.capacity() <= SCRATCH_RECYCLE_CAP {
                scratch.live_use = live_use;
            }
            if live_def.capacity() <= SCRATCH_RECYCLE_CAP {
                scratch.live_def = live_def;
            }
            if ir.uses_gc && !gc_safepoint_pos.is_empty() {
                saved_live_out = live_out;
            } else if live_out.capacity() <= SCRATCH_RECYCLE_CAP {
                scratch.live_out = live_out;
            }
            saved_live_in = live_in;
            saved_live_words = words;
        }
    }

    // 4. Build O(log C) segment tree over clobbers and build exact intervals.
    let n_clob = clobbers.len();
    reset_fill(&mut scratch.clob_seg, n_clob * 2, (0u16, 0u32));
    let clob_seg = &mut scratch.clob_seg;
    for (i, c) in clobbers.iter().enumerate() {
        clob_seg[n_clob + i] = (c.gp_mask, c.xmm_mask);
    }
    for i in (1..n_clob).rev() {
        let a = clob_seg[i << 1];
        let b = clob_seg[(i << 1) | 1];
        clob_seg[i] = (a.0 | b.0, a.1 | b.1);
    }
    let query_clobbers = |mut l: usize, mut r: usize| -> (u16, u32) {
        if l >= r || n_clob == 0 {
            return (0, 0);
        }
        l += n_clob;
        r += n_clob;
        let (mut gp, mut xmm) = (0u16, 0u32);
        while l < r {
            if (l & 1) != 0 {
                gp |= clob_seg[l].0;
                xmm |= clob_seg[l].1;
                l += 1;
            }
            if (r & 1) != 0 {
                r -= 1;
                gp |= clob_seg[r].0;
                xmm |= clob_seg[r].1;
            }
            l >>= 1;
            r >>= 1;
        }
        (gp, xmm)
    };

    // 4b. Map precomputed RPO loop-depth weighting onto the trace block order (strictly in RPO so
    // hot-fallthrough block layout never turns a cold rejoin edge into a false backedge) and ABI /
    // phi / two-address hints.
    reset_fill(&mut scratch.loop_depth, n_ord, 0u8);
    if !scratch.backedges.is_empty() {
        for (ri, &bid) in scratch.postorder.iter().enumerate() {
            let oi = scratch.block_pos_in_order[bid as usize] as usize;
            scratch.loop_depth[oi] = scratch.rpo_depth[ri];
        }
    }
    let loop_depth = &scratch.loop_depth;

    // Reserve registers only if there are host reads inside a loop. Cache the
    // memory with the most loop reads, weighting nested loops more heavily.
    let cached_host_ro = if cfg.host_ro_mem_mask != 0 && !scratch.backedges.is_empty() {
        let mut weights = [0u32; 64];
        for (&bid, &depth) in block_order.iter().zip(loop_depth) {
            if depth == 0 {
                continue;
            }
            for ins in &ir.blocks[bid as usize].insts {
                let mem = match ins.op {
                    Op::LoadMem { mem, .. } | Op::V128LoadLaneMem { mem, .. } => mem,
                    _ => continue,
                };
                if mem != 0 && (cfg.host_ro_mem_mask & (1u64 << (mem - 1))) != 0 {
                    weights[mem as usize - 1] += 1 << depth;
                }
            }
        }
        weights
            .into_iter()
            .enumerate()
            .max_by_key(|&(idx, weight)| (weight, Reverse(idx)))
            .filter(|&(_, weight)| weight != 0)
            .map(|(idx, _)| idx as u32 + 1)
    } else {
        None
    };
    let mut gp_alloc_buf = [Gp::Rax; 12];
    gp_alloc_buf[..GP_CALLER_SAVED.len()].copy_from_slice(&GP_CALLER_SAVED);
    let mut gp_alloc_len = GP_CALLER_SAVED.len();
    for &reg in gp_callee {
        if cached_host_ro.is_none() || !matches!(reg, HOST_RO_BASE | HOST_RO_LEN) {
            gp_alloc_buf[gp_alloc_len] = reg;
            gp_alloc_len += 1;
        }
    }
    let gp_alloc = &gp_alloc_buf[..gp_alloc_len];

    reset_fill(&mut scratch.val_weight, n_vals, 0u32);
    reset_fill(&mut scratch.max_use_loop_depth, n_vals, 0u8);
    reset_fill(&mut scratch.hint_gp, n_vals, None);
    reset_fill(&mut scratch.hint_xmm, n_vals, None);
    reset_fill(&mut scratch.hint_peers, n_vals, [u32::MAX; 4]);
    reset_fill(&mut scratch.first_edge_arg, n_vals, u32::MAX);
    let val_weight = &mut scratch.val_weight;
    let max_use_loop_depth = &mut scratch.max_use_loop_depth;
    let hint_gp = &mut scratch.hint_gp;
    let hint_xmm = &mut scratch.hint_xmm;
    let hint_peers = &mut scratch.hint_peers;
    let first_edge_arg = &mut scratch.first_edge_arg;
    let add_peer = |peers: &mut Vec<[u32; 4]>, a: u32, b: u32| {
        if a == b {
            return;
        }
        let slot = &mut peers[a as usize];
        for entry in slot.iter_mut() {
            if *entry == b {
                return;
            }
            if *entry == u32::MAX {
                *entry = b;
                return;
            }
        }
    };
    // Priority peer insertion for SSA phi / loop-backedge copies: if `b` is already present
    // (e.g., from a commutative binop operand), append a second vote into any free slot so the
    // combined operand+phi peer beats a single-vote temporary; otherwise place `b` at slot 0.
    let add_phi_peer = |peers: &mut Vec<[u32; 4]>, a: u32, b: u32| {
        if a == b {
            return;
        }
        let slot = &mut peers[a as usize];
        if slot.contains(&b) {
            if let Some(free) = slot.iter_mut().find(|e| **e == u32::MAX) {
                *free = b;
            }
            return;
        }
        slot[3] = slot[2];
        slot[2] = slot[1];
        slot[1] = slot[0];
        slot[0] = b;
    };

    // Hint entry params with their incoming ABI registers (zero heap allocation).
    if !ir.params.is_empty() {
        let _ = for_each_arg_slot(
            ir.params.iter().map(|&pv| ir.val_tys[pv.0 as usize]),
            |idx, slot| {
                let pv = ir.params[idx];
                match slot {
                    AbiSlot::Gp(g) => hint_gp[pv.0 as usize] = Some(g),
                    AbiSlot::Xmm(x) => hint_xmm[pv.0 as usize] = Some(x),
                    AbiSlot::Stack(_) => {}
                }
            },
        );
    }

    let mut hint_steps: usize = 0;
    let is_trap_blk_ref = &scratch.is_trap_blk;
    reset_fill(&mut scratch.val_non_trap, n_vals, false);
    let val_non_trap = &mut scratch.val_non_trap;
    let mut val_uses = vec![0u32; n_vals];
    let mut join_edges = coalesce::JoinEdges::new(cfg.coalesce_joins, n_vals);
    for (oi, &bid) in block_order.iter().enumerate() {
        let bb = &ir.blocks[bid as usize];
        let is_cold_trap =
            n_blocks > 1 && is_trap_blk_ref.get(bid as usize).copied().unwrap_or(false);
        let w = if is_cold_trap {
            1u32
        } else {
            match loop_depth[oi] {
                0 => 4u32,
                1 => 64,
                2 => 1024,
                3 => 16_384,
                _ => 131_072,
            }
        };
        for &p in &bb.params {
            val_weight[p.0 as usize] = val_weight[p.0 as usize].saturating_add(w);
            if !is_cold_trap {
                val_non_trap[p.0 as usize] = true;
            }
        }
        for inst in &bb.insts {
            hint_steps += 1;
            if let Some(bg) = budget
                && (hint_steps & 4095) == 0
            {
                bg.check_deadline()?;
            }
            let cur_ld = loop_depth[oi];
            inst.op.for_each_use(&ir.val_pool, |v| {
                let vu = v.0 as usize;
                val_uses[vu] = val_uses[vu].saturating_add(1);
                val_weight[vu] = val_weight[vu].saturating_add(w);
                if !is_cold_trap && cur_ld > max_use_loop_depth[vu] {
                    max_use_loop_depth[vu] = cur_ld;
                }
                if !is_cold_trap {
                    val_non_trap[vu] = true;
                }
            });
            if let Some(r) = inst.res {
                val_weight[r.0 as usize] = val_weight[r.0 as usize].saturating_add(w);
                if !is_cold_trap {
                    val_non_trap[r.0 as usize] = true;
                }
                match inst.op {
                    Op::Copy(a) => {
                        join_edges.add(r.0, a.0, w);
                        add_peer(hint_peers, r.0, a.0);
                        add_peer(hint_peers, a.0, r.0);
                    }
                    Op::I32Bin(bop, a, b) | Op::I64Bin(bop, a, b) => {
                        add_peer(hint_peers, r.0, a.0);
                        let tie_w = (w >> 1).max(1);
                        if matches!(
                            bop,
                            IntBinOp::Add
                                | IntBinOp::Sub
                                | IntBinOp::Mul
                                | IntBinOp::And
                                | IntBinOp::Or
                                | IntBinOp::Xor
                        ) {
                            join_edges.add_tie(r.0, a.0, tie_w);
                        }
                        if matches!(
                            bop,
                            IntBinOp::Add
                                | IntBinOp::Mul
                                | IntBinOp::And
                                | IntBinOp::Or
                                | IntBinOp::Xor
                        ) {
                            add_peer(hint_peers, r.0, b.0);
                            join_edges.add_tie(r.0, b.0, tie_w);
                        }
                    }
                    Op::I32BinImm(bop, a, _) | Op::I64BinImm(bop, a, _) => {
                        add_peer(hint_peers, r.0, a.0);
                        if matches!(
                            bop,
                            IntBinOp::Add
                                | IntBinOp::Sub
                                | IntBinOp::Mul
                                | IntBinOp::And
                                | IntBinOp::Or
                                | IntBinOp::Xor
                        ) {
                            join_edges.add_tie(r.0, a.0, (w >> 1).max(1));
                        }
                    }
                    Op::I32WrapI64(a) | Op::I64ExtendI32U(a) => {
                        add_peer(hint_peers, r.0, a.0);
                        join_edges.add_tie(r.0, a.0, (w >> 1).max(1));
                    }
                    Op::V128ExtractLane {
                        kind: super::ir::SimdLaneKind::F64x2 | super::ir::SimdLaneKind::F32x4,
                        v,
                        lane: 0,
                    } => {
                        add_peer(hint_peers, r.0, v.0);
                        join_edges.add_tie(r.0, v.0, (w >> 1).max(1));
                    }
                    Op::F32Bin(bop, a, b) | Op::F64Bin(bop, a, b) => {
                        add_peer(hint_peers, r.0, a.0);
                        let tie_w = (w >> 1).max(1);
                        join_edges.add_tie(r.0, a.0, tie_w);
                        if matches!(bop, super::ir::FloatBinOp::Add | super::ir::FloatBinOp::Mul) {
                            add_peer(hint_peers, r.0, b.0);
                            join_edges.add_tie(r.0, b.0, tie_w);
                        }
                    }
                    Op::Select { a, b, .. } => {
                        add_peer(hint_peers, r.0, a.0);
                        add_peer(hint_peers, r.0, b.0);
                    }
                    Op::CmpSelect { tv, fv, .. } => {
                        add_peer(hint_peers, r.0, fv.0);
                        add_peer(hint_peers, r.0, tv.0);
                    }
                    _ => {}
                }
            }
            match inst.op {
                Op::Call { args, rets, .. } | Op::CallIndirect { args, rets, .. } => {
                    let arg_slice = ir.pool_slice(args);
                    let _ = for_each_arg_slot(
                        arg_slice.iter().map(|&av| ir.val_tys[av.0 as usize]),
                        |idx, slot| {
                            let av = arg_slice[idx];
                            match slot {
                                AbiSlot::Gp(g) if hint_gp[av.0 as usize].is_none() => {
                                    hint_gp[av.0 as usize] = Some(g);
                                }
                                AbiSlot::Xmm(x) if hint_xmm[av.0 as usize].is_none() => {
                                    hint_xmm[av.0 as usize] = Some(x);
                                }
                                _ => {}
                            }
                        },
                    );
                    let ret_slice = ir.pool_slice(rets);
                    for &rv in ret_slice {
                        val_weight[rv.0 as usize] = val_weight[rv.0 as usize].saturating_add(w);
                        if !is_cold_trap {
                            val_non_trap[rv.0 as usize] = true;
                        }
                    }
                    let _ = for_each_ret_slot(
                        ret_slice.iter().map(|&rv| ir.val_tys[rv.0 as usize]),
                        |idx, slot| {
                            let rv = ret_slice[idx];
                            match slot {
                                AbiSlot::Gp(g) => hint_gp[rv.0 as usize] = Some(g),
                                AbiSlot::Xmm(x) => hint_xmm[rv.0 as usize] = Some(x),
                                AbiSlot::Stack(_) => {}
                            }
                        },
                    );
                }
                _ => {}
            }
        }
        let cur_ld = loop_depth[oi];
        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
            let vu = v.0 as usize;
            val_uses[vu] = val_uses[vu].saturating_add(1);
            val_weight[vu] = val_weight[vu].saturating_add(w);
            if !is_cold_trap && cur_ld > max_use_loop_depth[vu] {
                max_use_loop_depth[vu] = cur_ld;
            }
            if !is_cold_trap {
                val_non_trap[vu] = true;
            }
        });
        let mut wire_edge = |target_bb: u32, args: super::ir::ValRange| {
            let params = &ir.blocks[target_bb as usize].params;
            let avals = ir.pool_slice(args);
            for (&p, &a) in params.iter().zip(avals) {
                join_edges.add(p.0, a.0, w);
                add_phi_peer(hint_peers, p.0, a.0);
                add_phi_peer(hint_peers, a.0, p.0);
                if a != p {
                    let prev = first_edge_arg[p.0 as usize];
                    if prev == u32::MAX {
                        first_edge_arg[p.0 as usize] = a.0;
                    } else if prev != a.0 {
                        add_peer(hint_peers, a.0, prev);
                        add_peer(hint_peers, prev, a.0);
                    }
                }
            }
        };
        match bb.term {
            Term::Jump { target, args } => wire_edge(target.0, args),
            Term::BranchIf {
                then_bb,
                then_args,
                else_bb,
                else_args,
                ..
            }
            | Term::CmpBranch {
                then_bb,
                then_args,
                else_bb,
                else_args,
                ..
            } => {
                wire_edge(then_bb.0, then_args);
                wire_edge(else_bb.0, else_args);
            }
            Term::BrTable { table_idx, .. } => {
                let td = &ir.br_tables[table_idx as usize];
                for &(t, a) in &td.unique_edges {
                    wire_edge(t.0, a);
                }
            }
            Term::Return { vals } => {
                let ret_slice = ir.pool_slice(vals);
                let _ = for_each_ret_slot(
                    ret_slice.iter().map(|&rv| ir.val_tys[rv.0 as usize]),
                    |idx, slot| {
                        let rv = ret_slice[idx];
                        match slot {
                            AbiSlot::Gp(g) if hint_gp[rv.0 as usize].is_none() => {
                                hint_gp[rv.0 as usize] = Some(g);
                            }
                            AbiSlot::Xmm(x) if hint_xmm[rv.0 as usize].is_none() => {
                                hint_xmm[rv.0 as usize] = Some(x);
                            }
                            _ => {}
                        }
                    },
                );
            }
            Term::ReturnCall { args, .. } | Term::ReturnCallIndirect { args, .. } => {
                let arg_slice = ir.pool_slice(args);
                let _ = for_each_arg_slot(
                    arg_slice.iter().map(|&av| ir.val_tys[av.0 as usize]),
                    |idx, slot| {
                        let av = arg_slice[idx];
                        match slot {
                            AbiSlot::Gp(g) if hint_gp[av.0 as usize].is_none() => {
                                hint_gp[av.0 as usize] = Some(g);
                            }
                            AbiSlot::Xmm(x) if hint_xmm[av.0 as usize].is_none() => {
                                hint_xmm[av.0 as usize] = Some(x);
                            }
                            _ => {}
                        }
                    },
                );
            }
            Term::CallCatch {
                args,
                ok_bb,
                catch_bb,
                catch_args,
                ..
            }
            | Term::CallIndirectCatch {
                args,
                ok_bb,
                catch_bb,
                catch_args,
                ..
            } => {
                wire_edge(catch_bb.0, catch_args);
                let arg_slice = ir.pool_slice(args);
                let _ = for_each_arg_slot(
                    arg_slice.iter().map(|&av| ir.val_tys[av.0 as usize]),
                    |idx, slot| {
                        let av = arg_slice[idx];
                        match slot {
                            AbiSlot::Gp(g) if hint_gp[av.0 as usize].is_none() => {
                                hint_gp[av.0 as usize] = Some(g);
                            }
                            AbiSlot::Xmm(x) if hint_xmm[av.0 as usize].is_none() => {
                                hint_xmm[av.0 as usize] = Some(x);
                            }
                            _ => {}
                        }
                    },
                );
                let ret_slice = &ir.blocks[ok_bb.0 as usize].params;
                let _ = for_each_ret_slot(
                    ret_slice.iter().map(|&rv| ir.val_tys[rv.0 as usize]),
                    |idx, slot| {
                        let rv = ret_slice[idx];
                        match slot {
                            AbiSlot::Gp(g) => hint_gp[rv.0 as usize] = Some(g),
                            AbiSlot::Xmm(x) => hint_xmm[rv.0 as usize] = Some(x),
                            AbiSlot::Stack(_) => {}
                        }
                    },
                );
            }
            Term::ThrowActive | Term::Unreachable => {}
        }
    }

    let mut locs = vec![Loc::Spill(0); n_vals];
    reset_fill(&mut scratch.assigned, n_vals, false);
    let assigned = &mut scratch.assigned;
    let total_exact_seg_pairs: usize = cb_extra_vecs
        .iter()
        .filter(|s| s.len() > 1 && s.len() <= u16::MAX as usize)
        .map(Vec::len)
        .sum();
    let mut segs_pool = std::mem::take(&mut scratch.segs_pool);
    segs_pool.clear();
    if segs_pool.capacity() < total_exact_seg_pairs {
        segs_pool.reserve_exact(total_exact_seg_pairs - segs_pool.len());
    }
    reset_fill(&mut scratch.val_clob_gp, n_vals, 0u16);
    reset_fill(&mut scratch.val_clob_xmm, n_vals, 0u32);
    for &bv in &slp_bcast_avoid_xmm0 {
        scratch.val_clob_xmm[bv as usize] |= 1 << 0;
    }
    reset_fill(&mut scratch.val_iv_span, n_vals, (0u32, 0u32, 0u16));
    scratch.gp_intervals.clear();
    scratch.fp_intervals.clear();
    let val_clob_gp = &mut scratch.val_clob_gp;
    let val_clob_xmm = &mut scratch.val_clob_xmm;
    let val_iv_span = &mut scratch.val_iv_span;
    let gp_intervals = &mut scratch.gp_intervals;
    let fp_intervals = &mut scratch.fp_intervals;
    let def_pos = &scratch.def_pos;
    let def_block = &scratch.def_block;
    let last_use = &scratch.last_use;
    let cb_id = &scratch.cb_id;
    let cb_hull = &scratch.cb_hull;
    let val_remat = &scratch.val_remat;
    let val_remat_addr = &scratch.val_remat_addr;
    let val_weight = &scratch.val_weight;
    let max_use_loop_depth = &scratch.max_use_loop_depth;
    let val_non_trap = &scratch.val_non_trap;
    let clobbers = &scratch.clobbers;
    for vi in 0..n_vals {
        if let Some(bg) = budget
            && (vi & 4095) == 4095
        {
            bg.check_deadline()?;
        }
        let dp = def_pos[vi];
        if dp == u32::MAX {
            continue;
        }
        let c = cb_id[vi];
        let (start, end, seg_off, seg_len, active_len, clob_gp, clob_xmm) =
            if c != u32::MAX && cb_hull[c as usize].0 != u32::MAX {
                let ci = c as usize;
                if has_exact_segs && !cb_seg_overflow[ci] && cb_seg_first[ci].0 != u32::MAX {
                    let ex_idx = cb_seg_extra_idx[ci];
                    if ex_idx == u32::MAX {
                        let (s0, e_last) = cb_seg_first[ci];
                        let lo = clobbers.partition_point(|cl| cl.pos <= s0);
                        let hi = clobbers.partition_point(|cl| cl.pos < e_last);
                        let (cg, cx) = query_clobbers(lo, hi);
                        (
                            s0,
                            e_last,
                            0,
                            0,
                            u64::from(e_last.saturating_sub(s0).max(1)),
                            cg,
                            cx,
                        )
                    } else {
                        let segs = &cb_extra_vecs[ex_idx as usize];
                        let s0 = segs[0].0;
                        let e_last = segs[segs.len() - 1].1;
                        let (mut cg, mut cx) = (0u16, 0u32);
                        let mut act = 0u64;
                        for &(s, e) in segs {
                            act += u64::from(e.saturating_sub(s).max(1));
                            let lo = clobbers.partition_point(|cl| cl.pos <= s);
                            let hi = clobbers.partition_point(|cl| cl.pos < e);
                            let (g, x) = query_clobbers(lo, hi);
                            cg |= g;
                            cx |= x;
                        }
                        let (so, sl) = if segs.len() > 1 && segs.len() <= u16::MAX as usize {
                            let off = segs_pool.len() as u32;
                            segs_pool.extend_from_slice(segs);
                            (off, segs.len() as u16)
                        } else {
                            (0, 0)
                        };
                        (s0, e_last, so, sl, act.max(1), cg, cx)
                    }
                } else {
                    // Conservative exact hull fallback when segment budget is exceeded.
                    let (s0, e_last) = cb_hull[ci];
                    let lo = clobbers.partition_point(|cl| cl.pos <= s0);
                    let hi = clobbers.partition_point(|cl| cl.pos < e_last);
                    let (cg, cx) = query_clobbers(lo, hi);
                    (
                        s0,
                        e_last,
                        0,
                        0,
                        u64::from(e_last.saturating_sub(s0).max(1)),
                        cg,
                        cx,
                    )
                }
            } else {
                let s = dp;
                let e = last_use[vi].max(s + 1);
                let clob_end = last_use[vi].max(s);
                let lo = clobbers.partition_point(|cl| cl.pos <= s);
                let hi = clobbers.partition_point(|cl| cl.pos < clob_end);
                let (cg, cx) = query_clobbers(lo, hi);
                (s, e, 0, 0, u64::from((e - s).max(1)), cg, cx)
            };
        let has_gc_call_safepoints = ir.uses_gc && !gc_call_safepoint_pos.is_empty();
        let range_crosses_call_sp = |s: u32, e: u32| -> bool {
            let lo = gc_call_safepoint_pos.partition_point(|&p| p <= s);
            let hi = gc_call_safepoint_pos.partition_point(|&p| p < e);
            lo < hi
        };
        let mut clob_gp = clob_gp;
        if has_gc_call_safepoints
            && val_remat[vi].is_none()
            && ir.val_ref_kind(Val(vi as u32)).is_traced()
        {
            let needs_spill = if seg_len > 0 {
                segs_pool[seg_off as usize..seg_off as usize + seg_len as usize]
                    .iter()
                    .any(|&(s, e)| range_crosses_call_sp(s, e))
            } else if c != u32::MAX && cb_hull[c as usize].0 != u32::MAX {
                range_crosses_call_sp(start, end)
            } else {
                range_crosses_call_sp(start, last_use[vi].max(start))
            };
            if needs_spill {
                if cfg.is_store {
                    // In StoreCdylib, traced GC/extern refs live across call safepoints may stay
                    // in callee-saved GP registers (`Rbx, Rbp, R12, R13, R14`); the host GC stack
                    // walker tracks each frame's pushed callee-saved slots and relocates them in place.
                    clob_gp |= MASK_GP_CALLER;
                } else {
                    // Force traced non-remat GC/extern refs live across any call safepoint into a
                    // spill slot so the precise copying GC can relocate them directly in `[rsp + off]`.
                    // Traced refs that only cross inline bump-alloc safepoints stay in GP registers
                    // and are spilled/reloaded strictly on the cold out-of-line GC stub!
                    clob_gp = u16::MAX;
                }
            }
        }
        let clob_xmm = clob_xmm | val_clob_xmm[vi];
        val_clob_gp[vi] = clob_gp;
        val_clob_xmm[vi] = clob_xmm;
        val_iv_span[vi] = (start, end, seg_len);
        let ty = ir.val_tys[vi];
        let mut remat_hoisted = false;
        if let Some(rc) = val_remat[vi] {
            // Always rematerialize zeros (0-cycle `xor`/`xorps`, direct immediate stores — eliminates all
            // `bb0` `cached_zeros` live ranges and stack spills!), call/clobber-crossing constants, and
            // non-loop constants (`val_weight <= 8`). Hot non-zero loop-invariant GP constants (defined
            // outside a loop and used inside) may also occupy a free callee-saved GP register (still at
            // score 0, so they never evict or spill real values).
            let crosses_clobber = if ty.is_fp() {
                (clob_xmm & MASK_XMM_CALLER) == MASK_XMM_CALLER
            } else {
                (clob_gp & MASK_GP_CALLER) == MASK_GP_CALLER
            };
            let def_ld = loop_depth[def_block[vi] as usize];
            if !rc.is_zero() && !ty.is_fp() && !crosses_clobber && def_ld < max_use_loop_depth[vi] {
                remat_hoisted = true;
            }
            let single_use_non_hoisted_i32 = matches!(rc, RematConst::I32(_))
                && def_ld >= max_use_loop_depth[vi]
                && val_uses[vi] <= 1;
            if rc.is_zero() || crosses_clobber || val_weight[vi] <= 8 || single_use_non_hoisted_i32
            {
                locs[vi] = Loc::Remat(rc);
                assigned[vi] = true;
                continue;
            }
        }
        let score = if val_remat[vi].is_some() {
            // Rematerializable constants are always preferred eviction victims over real values.
            0
        } else if !val_non_trap[vi] {
            // Cold trap-only values never evict hot normal or loop-carried values!
            1
        } else {
            // Tier strictly by deepest non-trap loop depth so short outer-loop or straight-line
            // temporaries can never evict inner-loop-carried accumulators or hoisted pointers.
            // Within each tier, keep GP dampened by `isqrt(active_len) + 16` so reused GP values
            // resist eviction by short temporaries, while scoring FP/XMM linearly by `active_len`
            // so short-lived scalar/vector arithmetic chains stay in XMM registers instead of
            // spilling partial sums across dependent operations.
            let depth_tier = u64::from(max_use_loop_depth[vi].min(7));
            let dampened_len = if ty.is_fp() {
                active_len.max(1)
            } else {
                active_len.isqrt().saturating_add(16)
            };
            let density = ((u64::from(val_weight[vi].max(1)) << 12) / dampened_len)
                .clamp(2, (1u64 << 52) - 1);
            (depth_tier << 52) | density
        };
        let iv = Interval {
            val: vi as u32,
            start,
            end,
            seg_off,
            seg_len,
            ty,
            clob_gp,
            clob_xmm,
            score,
            remat: val_remat[vi],
            remat_addr: val_remat_addr[vi],
            remat_hoisted,
        };
        if iv.ty.is_fp() {
            fp_intervals.push(iv);
        } else {
            gp_intervals.push(iv);
        }
    }
    drop(cb_extra_vecs);
    if cb_seg_first.capacity() <= SCRATCH_RECYCLE_CAP {
        scratch.cb_seg_first = cb_seg_first;
    } else {
        drop(cb_seg_first);
    }
    if cb_seg_extra_idx.capacity() <= SCRATCH_RECYCLE_CAP {
        scratch.cb_seg_extra_idx = cb_seg_extra_idx;
    } else {
        drop(cb_seg_extra_idx);
    }
    if cb_seg_overflow.capacity() <= SCRATCH_RECYCLE_CAP {
        scratch.cb_seg_overflow = cb_seg_overflow;
    } else {
        drop(cb_seg_overflow);
    }

    if let Some(bg) = budget {
        bg.check_deadline()?;
    }
    if gp_intervals.len() > 1
        && !gp_intervals
            .windows(2)
            .all(|w| (w[0].start, w[0].end) <= (w[1].start, w[1].end))
    {
        super::sort::sort_by_u64_u64_key(gp_intervals, |iv| {
            (
                (u64::from(iv.start) << 32) | u64::from(iv.end),
                u64::from(iv.val),
            )
        });
    }
    if let Some(bg) = budget {
        bg.check_deadline()?;
    }
    if fp_intervals.len() > 1
        && !fp_intervals
            .windows(2)
            .all(|w| (w[0].start, w[0].end) <= (w[1].start, w[1].end))
    {
        super::sort::sort_by_u64_u64_key(fp_intervals, |iv| {
            (
                (u64::from(iv.start) << 32) | u64::from(iv.end),
                u64::from(iv.val),
            )
        });
    }

    // 5a. Linear scan for GP intervals with exact live-range holes, dynamic R12/R13, remat,
    // forward peer clobber avoidance, and register coalescing.
    scratch.active_gp.clear();
    let active_gp = &mut scratch.active_gp;
    const GP_CALLER_COUNT: usize = 7;
    // Preferred free-reg order (indices into `gp_alloc`): non-fixed caller-saved first (`R8, R9, Rsi, Rdi`),
    // then `Rcx, Rdx, Rax`, then callee-saved (`Rbx, Rbp, R12, R13`).
    const GP_PREF_ORDER: [usize; 12] = [5, 6, 3, 4, 1, 2, 0, 7, 8, 9, 10, 11];

    for (idx, iv) in gp_intervals.iter().enumerate() {
        if let Some(bg) = budget
            && (idx & 4095) == 4095
        {
            bg.check_deadline()?;
        }
        active_gp.retain(|a| a.end > iv.start);
        let mut used_regs = 0u16;
        for a in active_gp.iter() {
            if active_overlaps_iv(a, iv, &segs_pool) {
                used_regs |= 1 << gp_alloc[a.reg_idx as usize].id();
            }
        }
        let forbidden = used_regs | iv.clob_gp;
        let max_ri = if iv.remat.is_some() && !iv.remat_hoisted {
            GP_CALLER_COUNT
        } else {
            gp_alloc.len()
        };

        // 1. Coalescing peer already assigned a non-interfering register.
        //    Vote-count across all peer slots so a register backed by both a phi target and an
        //    operand (e.g. `CmpSelect` feeding a merge phi) beats a single-vote operand register.
        let mut chosen: Option<(usize, Gp)> = None;
        {
            let mut cands: [(usize, Gp, u8); 4] = [(0, Gp::Rax, 0); 4];
            let mut n_cands = 0usize;
            for &peer in &hint_peers[iv.val as usize] {
                if peer != u32::MAX
                    && assigned[peer as usize]
                    && let Loc::Gp(g) = locs[peer as usize]
                    && (forbidden & (1 << g.id())) == 0
                    && let Some(ri) = gp_alloc[..max_ri].iter().position(|&x| x == g)
                {
                    if let Some(slot) = cands[..n_cands].iter_mut().find(|c| c.0 == ri) {
                        slot.2 += 1;
                    } else if n_cands < 4 {
                        cands[n_cands] = (ri, g, 1);
                        n_cands += 1;
                    }
                }
            }
            let mut best_votes = 0u8;
            for &(ri, g, votes) in &cands[..n_cands] {
                if votes > best_votes {
                    best_votes = votes;
                    chosen = Some((ri, g));
                }
            }
        }
        // 2. Direct ABI hint register.
        if chosen.is_none()
            && let Some(g) = hint_gp[iv.val as usize]
            && (forbidden & (1 << g.id())) == 0
            && let Some(ri) = gp_alloc[..max_ri].iter().position(|&x| x == g)
        {
            chosen = Some((ri, g));
        }
        // 3. Forward peer ABI hint & peer clobber avoidance (so loop header params avoid regs clobbered by latch).
        if chosen.is_none() {
            let mut peer_avoid = 0u16;
            let mut peer_hint: Option<Gp> = None;
            for &peer in &hint_peers[iv.val as usize] {
                if peer != u32::MAX && !assigned[peer as usize] {
                    peer_avoid |= val_clob_gp[peer as usize];
                    if peer_hint.is_none() {
                        peer_hint = hint_gp[peer as usize];
                    }
                }
            }
            if let Some(g) = peer_hint
                && ((forbidden | peer_avoid) & (1 << g.id())) == 0
                && let Some(ri) = gp_alloc[..max_ri].iter().position(|&x| x == g)
            {
                chosen = Some((ri, g));
            }
            if chosen.is_none() && peer_avoid != 0 {
                let avoid_mask = forbidden | peer_avoid;
                for &ri in &GP_PREF_ORDER {
                    if ri < max_ri && (avoid_mask & (1 << gp_alloc[ri].id())) == 0 {
                        chosen = Some((ri, gp_alloc[ri]));
                        break;
                    }
                }
            }
            if chosen.is_none() {
                for &ri in &GP_PREF_ORDER {
                    if ri < max_ri && (forbidden & (1 << gp_alloc[ri].id())) == 0 {
                        chosen = Some((ri, gp_alloc[ri]));
                        break;
                    }
                }
            }
        }

        if let Some((ri, g)) = chosen {
            locs[iv.val as usize] = Loc::Gp(g);
            assigned[iv.val as usize] = true;
            active_gp.push(ActiveEntry {
                start: iv.start,
                end: iv.end,
                seg_off: iv.seg_off,
                seg_len: iv.seg_len,
                reg_idx: ri as u8,
                val: iv.val,
                score: iv.score,
                remat: iv.remat,
                remat_addr: iv.remat_addr,
                pinned_by_remat: false,
            });
        } else if let Some(rc) = iv.remat {
            locs[iv.val as usize] = Loc::Remat(rc);
            assigned[iv.val as usize] = true;
        } else {
            // Helper: try rematerializing `base + disp` via 1-cycle `lea` instead of spilling,
            // pinning `base` in `active_gp` so no later interval can evict it.
            let try_remat_addr = |cand_start: u32,
                                  cand_end: u32,
                                  cand_clob_gp: u16,
                                  ra: Option<(u32, i32, bool)>,
                                  locs: &[Loc],
                                  assigned: &[bool],
                                  active: &mut [ActiveEntry]|
             -> Option<Loc> {
                let (base_u, disp, is64) = ra?;
                let bi = base_u as usize;
                if !assigned[bi] {
                    return None;
                }
                let Loc::Gp(bg) = locs[bi] else {
                    return None;
                };
                if (cand_clob_gp & (1 << bg.id())) != 0 {
                    return None;
                }
                let (bs, be, bseg) = val_iv_span[bi];
                if bseg != 0 || bs > cand_start || cand_end > be {
                    return None;
                }
                let entry = active.iter_mut().find(|a| a.val == base_u)?;
                entry.pinned_by_remat = true;
                Some(Loc::RematAddr {
                    base_val: Val(base_u),
                    base_reg: bg,
                    disp,
                    is64,
                })
            };
            // Find the lowest-cost evictable register (evicting ALL active entries on `ri` overlapping `iv`).
            let mut best_ri: Option<(usize, u64, usize, u32)> = None;
            for (ri, &g) in gp_alloc.iter().enumerate() {
                if (iv.clob_gp & (1 << g.id())) != 0 {
                    continue;
                }
                let (mut cnt, mut max_sc, mut max_end) = (0usize, 0u64, 0u32);
                let mut ok = true;
                for a in active_gp.iter() {
                    if a.reg_idx as usize == ri && active_overlaps_iv(a, iv, &segs_pool) {
                        if a.pinned_by_remat {
                            ok = false;
                            break;
                        }
                        cnt += 1;
                        if a.score > max_sc {
                            max_sc = a.score;
                        }
                        if a.end > max_end {
                            max_end = a.end;
                        }
                        if a.score > iv.score {
                            ok = false;
                            break;
                        }
                    }
                }
                if !ok || cnt == 0 {
                    continue;
                }
                if max_sc == iv.score && !(cnt == 1 && max_end > iv.end) {
                    continue;
                }
                let better = match best_ri {
                    None => true,
                    Some((_, bsc, bcnt, bend)) => {
                        (max_sc, cnt, Reverse(max_end)) < (bsc, bcnt, Reverse(bend))
                    }
                };
                if better {
                    best_ri = Some((ri, max_sc, cnt, max_end));
                }
            }
            // Prefer 1-cycle address rematerialization (`lea`) over spilling a real value (`score >= 2`).
            let avoid_real_spill = best_ri.is_none_or(|(_, bsc, _, _)| bsc >= 2);
            if avoid_real_spill
                && let Some(ra_loc) = try_remat_addr(
                    iv.start,
                    iv.end,
                    iv.clob_gp,
                    iv.remat_addr,
                    &locs,
                    assigned,
                    active_gp,
                )
            {
                locs[iv.val as usize] = ra_loc;
                assigned[iv.val as usize] = true;
            } else if let Some((ri, _, _, _)) = best_ri {
                let g = gp_alloc[ri];
                let mut evicted: Vec<ActiveEntry> = Vec::new();
                let mut i = active_gp.len();
                while i > 0 {
                    i -= 1;
                    if active_gp[i].reg_idx as usize == ri
                        && active_overlaps_iv(&active_gp[i], iv, &segs_pool)
                    {
                        evicted.push(active_gp.swap_remove(i));
                    }
                }
                for ev in evicted {
                    if let Some(rc) = ev.remat {
                        locs[ev.val as usize] = Loc::Remat(rc);
                    } else if let Some(ra_loc) = try_remat_addr(
                        ev.start,
                        ev.end,
                        val_clob_gp[ev.val as usize],
                        ev.remat_addr,
                        &locs,
                        assigned,
                        active_gp,
                    ) {
                        locs[ev.val as usize] = ra_loc;
                    } else {
                        locs[ev.val as usize] = Loc::Spill(PENDING_SPILL);
                    }
                }
                locs[iv.val as usize] = Loc::Gp(g);
                assigned[iv.val as usize] = true;
                active_gp.push(ActiveEntry {
                    start: iv.start,
                    end: iv.end,
                    seg_off: iv.seg_off,
                    seg_len: iv.seg_len,
                    reg_idx: ri as u8,
                    val: iv.val,
                    score: iv.score,
                    remat: iv.remat,
                    remat_addr: iv.remat_addr,
                    pinned_by_remat: false,
                });
            } else {
                locs[iv.val as usize] = Loc::Spill(PENDING_SPILL);
                assigned[iv.val as usize] = true;
            }
        }
    }

    // 5b. Linear scan for FP/V128 intervals (caller-saved Xmm0..Xmm7 + callee-saved Xmm8..Xmm13).
    scratch.active_fp.clear();
    let active_fp = &mut scratch.active_fp;
    const XMM_PREF_ORDER_14: [usize; 14] = [7, 6, 5, 4, 3, 2, 1, 0, 8, 9, 10, 11, 12, 13];
    // On `x64-v4`, prefer caller-saved `Xmm0..Xmm7`, then caller-saved `Xmm16..Xmm31` (zero prologue save cost!),
    // and finally callee-saved `Xmm8..Xmm13` (indices 8..14).
    const XMM_PREF_ORDER_30: [usize; 30] = [
        7, 6, 5, 4, 3, 2, 1, 0, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 8,
        9, 10, 11, 12, 13,
    ];
    let xmm_pool: &[Xmm] = if cfg.allow_xmm16_31 {
        &XMM_ALLOC_30
    } else {
        &XMM_ALLOC
    };
    let xmm_pref: &[usize] = if cfg.allow_xmm16_31 {
        &XMM_PREF_ORDER_30
    } else {
        &XMM_PREF_ORDER_14
    };

    for (idx, iv) in fp_intervals.iter().enumerate() {
        if let Some(bg) = budget
            && (idx & 4095) == 4095
        {
            bg.check_deadline()?;
        }
        active_fp.retain(|a| a.end > iv.start);
        let mut used_regs = 0u32;
        for a in active_fp.iter() {
            if active_overlaps_iv(a, iv, &segs_pool) {
                used_regs |= 1u32 << xmm_pool[a.reg_idx as usize].id();
            }
        }
        let forbidden = used_regs | iv.clob_xmm;
        let remat_only_caller = iv.remat.is_some();
        let xmm_allowed = |ri: usize| -> bool { !remat_only_caller || !(8..14).contains(&ri) };

        let mut chosen: Option<(usize, Xmm)> = None;
        {
            let mut cands: [(usize, Xmm, u8); 4] = [(0, Xmm::Xmm0, 0); 4];
            let mut n_cands = 0usize;
            for &peer in &hint_peers[iv.val as usize] {
                if peer != u32::MAX
                    && assigned[peer as usize]
                    && let Loc::Xmm(x) = locs[peer as usize]
                    && (forbidden & (1u32 << x.id())) == 0
                    && let Some(ri) = xmm_pool.iter().position(|&r| r == x)
                    && xmm_allowed(ri)
                {
                    if let Some(slot) = cands[..n_cands].iter_mut().find(|c| c.0 == ri) {
                        slot.2 += 1;
                    } else if n_cands < 4 {
                        cands[n_cands] = (ri, x, 1);
                        n_cands += 1;
                    }
                }
            }
            let mut best_votes = 0u8;
            for &(ri, x, votes) in &cands[..n_cands] {
                if votes > best_votes {
                    best_votes = votes;
                    chosen = Some((ri, x));
                }
            }
        }
        if chosen.is_none()
            && let Some(x) = hint_xmm[iv.val as usize]
            && (forbidden & (1u32 << x.id())) == 0
            && let Some(ri) = xmm_pool.iter().position(|&r| r == x)
            && xmm_allowed(ri)
        {
            chosen = Some((ri, x));
        }
        if chosen.is_none() {
            let mut peer_avoid = 0u32;
            let mut peer_hint: Option<Xmm> = None;
            for &peer in &hint_peers[iv.val as usize] {
                if peer != u32::MAX && !assigned[peer as usize] {
                    peer_avoid |= val_clob_xmm[peer as usize];
                    if peer_hint.is_none() {
                        peer_hint = hint_xmm[peer as usize];
                    }
                }
            }
            if let Some(x) = peer_hint
                && ((forbidden | peer_avoid) & (1u32 << x.id())) == 0
                && let Some(ri) = xmm_pool.iter().position(|&r| r == x)
                && xmm_allowed(ri)
            {
                chosen = Some((ri, x));
            }
            if chosen.is_none() && peer_avoid != 0 {
                let avoid_mask = forbidden | peer_avoid;
                for &ri in xmm_pref {
                    if xmm_allowed(ri) && (avoid_mask & (1u32 << xmm_pool[ri].id())) == 0 {
                        chosen = Some((ri, xmm_pool[ri]));
                        break;
                    }
                }
            }
            if chosen.is_none() {
                for &ri in xmm_pref {
                    if xmm_allowed(ri) && (forbidden & (1u32 << xmm_pool[ri].id())) == 0 {
                        chosen = Some((ri, xmm_pool[ri]));
                        break;
                    }
                }
            }
        }

        if let Some((ri, x)) = chosen {
            locs[iv.val as usize] = Loc::Xmm(x);
            assigned[iv.val as usize] = true;
            active_fp.push(ActiveEntry {
                start: iv.start,
                end: iv.end,
                seg_off: iv.seg_off,
                seg_len: iv.seg_len,
                reg_idx: ri as u8,
                val: iv.val,
                score: iv.score,
                remat: iv.remat,
                remat_addr: None,
                pinned_by_remat: false,
            });
        } else if let Some(rc) = iv.remat {
            locs[iv.val as usize] = Loc::Remat(rc);
            assigned[iv.val as usize] = true;
        } else {
            let mut best_ri: Option<(usize, u64, usize, u32)> = None;
            for (ri, &x) in xmm_pool.iter().enumerate() {
                if (iv.clob_xmm & (1u32 << x.id())) != 0 {
                    continue;
                }
                let (mut cnt, mut max_sc, mut max_end) = (0usize, 0u64, 0u32);
                let mut ok = true;
                for a in active_fp.iter() {
                    if a.reg_idx as usize == ri && active_overlaps_iv(a, iv, &segs_pool) {
                        cnt += 1;
                        if a.score > max_sc {
                            max_sc = a.score;
                        }
                        if a.end > max_end {
                            max_end = a.end;
                        }
                        if a.score > iv.score {
                            ok = false;
                            break;
                        }
                    }
                }
                if !ok || cnt == 0 {
                    continue;
                }
                if max_sc == iv.score && !(cnt == 1 && max_end > iv.end) {
                    continue;
                }
                let better = match best_ri {
                    None => true,
                    Some((_, bsc, bcnt, bend)) => {
                        (max_sc, cnt, Reverse(max_end)) < (bsc, bcnt, Reverse(bend))
                    }
                };
                if better {
                    best_ri = Some((ri, max_sc, cnt, max_end));
                }
            }
            if let Some((ri, _, _, _)) = best_ri {
                let x = xmm_pool[ri];
                let mut i = active_fp.len();
                while i > 0 {
                    i -= 1;
                    if active_fp[i].reg_idx as usize == ri
                        && active_overlaps_iv(&active_fp[i], iv, &segs_pool)
                    {
                        let ev = active_fp.swap_remove(i);
                        if let Some(rc) = ev.remat {
                            locs[ev.val as usize] = Loc::Remat(rc);
                        } else {
                            locs[ev.val as usize] = Loc::Spill(PENDING_SPILL);
                        }
                    }
                }
                locs[iv.val as usize] = Loc::Xmm(x);
                assigned[iv.val as usize] = true;
                active_fp.push(ActiveEntry {
                    start: iv.start,
                    end: iv.end,
                    seg_off: iv.seg_off,
                    seg_len: iv.seg_len,
                    reg_idx: ri as u8,
                    val: iv.val,
                    score: iv.score,
                    remat: iv.remat,
                    remat_addr: None,
                    pinned_by_remat: false,
                });
            } else {
                locs[iv.val as usize] = Loc::Spill(PENDING_SPILL);
                assigned[iv.val as usize] = true;
            }
        }
    }

    let mut spills: Vec<_> = gp_intervals
        .iter()
        .chain(fp_intervals.iter())
        .filter(|iv| locs[iv.val as usize] == Loc::Spill(PENDING_SPILL))
        .collect();
    let mut next_spill_off = color_spills(&mut spills, &segs_pool, hint_peers, &mut locs, budget)?;

    let outgoing_arg_bytes = max_outgoing_arg_bytes;
    let ret_buf_off = outgoing_arg_bytes;
    let ret_buf_bytes = max_ret_buf_bytes;
    let spill_base = ret_buf_off
        .checked_add(ret_buf_bytes)
        .and_then(|v| v.checked_add(15))
        .ok_or("x64: stack frame size overflow")?
        & !15;
    // Admission includes the aligned outgoing areas and the incoming argument address.
    // Bound the candidate before replacing the already valid linear-scan allocation.
    let max_pushes = (1 + gp_callee.len() as i64) * 8;
    let frame_cap = i64::from(MAX_FRAME_BYTES);
    let incoming_limit = 2 * frame_cap - i64::from(self_param_stack_bytes) - max_pushes;
    // Up to three 16-byte alignment roundings, six XMM saves, two pointer slots, and continuation buffer.
    let cont_buf_bytes = if max_cont_buf_words > 0 {
        let raw = i32::try_from(max_cont_buf_words.saturating_mul(8))
            .map_err(|_| "x64: continuation payload buffer overflow")?;
        checked_align_i32(raw, 16)?
    } else {
        0
    };
    let max_frame_tail =
        3 * 15 + 16 * XMM_CALLEE_SAVED.len() as i64 + 2 * 8 + i64::from(cont_buf_bytes);
    let spill_limit = frame_cap.min(incoming_limit) - i64::from(spill_base) - max_frame_tail;
    let gp_callee_mask = gp_callee.iter().fold(0u16, |m, g| m | (1u16 << g.id()));
    coalesce::apply(
        join_edges,
        gp_intervals,
        fp_intervals,
        &segs_pool,
        &mut locs,
        &val_uses,
        gp_alloc,
        gp_callee_mask,
        hint_gp,
        xmm_pool,
        hint_xmm,
        spill_limit,
        &mut next_spill_off,
    );
    if let Some(budget) = budget {
        budget.check_deadline()?;
    }

    next_spill_off = pack_spill_slots(&spills, &mut locs, val_weight, next_spill_off, budget)?;

    // 6. Compute exact used callee-saved sets from final assignments and aligned stack frame layout:
    //   [rsp + 0 .. outgoing_arg_bytes]                     : outgoing stack args (16-byte aligned)
    //   [rsp + ret_buf_off .. ret_buf_off + ret_buf_bytes]  : callee overflow return buffer (16-byte aligned)
    //   [rsp + spill_base .. spill_base + next_spill_off]   : SSA spills (16-byte aligned base for V128)
    //   [rsp + saved_xmm_base .. + 16*used_callee_xmm.len()]: saved callee-saved Xmm8..Xmm13 (16-byte aligned)
    //   [rsp + saved_ret_ptr_off]                           : optional saved caller ret_spill_ptr (8 bytes)
    let mut used_callee_gp_mask = if cached_host_ro.is_some() {
        (1 << HOST_RO_BASE.id()) | (1 << HOST_RO_LEN.id())
    } else {
        0
    };
    let mut used_callee_xmm_mask = 0u16;
    if ir.blocks.iter().any(|bb| {
        bb.insts
            .iter()
            .any(|ins| matches!(ins.op, Op::SimdOuterLoop { .. }))
    }) {
        used_callee_xmm_mask |= 0x3f00; // Xmm8..Xmm13
    }
    for (vi, &loc) in locs.iter().enumerate() {
        if !assigned[vi] {
            continue;
        }
        match loc {
            Loc::Gp(g) if cfg.is_callee_saved_gp(g) => used_callee_gp_mask |= 1 << g.id(),
            Loc::Xmm(x) if (8..=13).contains(&x.id()) => used_callee_xmm_mask |= 1 << x.id(),
            _ => {}
        }
    }
    let mut used_callee_gp = Vec::new();
    for &g in gp_callee {
        if (used_callee_gp_mask & (1 << g.id())) != 0 {
            used_callee_gp.push(g);
        }
    }
    let mut used_callee_xmm = Vec::new();
    for &x in &XMM_CALLEE_SAVED {
        if (used_callee_xmm_mask & (1 << x.id())) != 0 {
            used_callee_xmm.push(x);
        }
    }
    if spill_base > 0 {
        for loc in &mut locs {
            if let Loc::Spill(off) = loc {
                *off = off
                    .checked_add(spill_base)
                    .ok_or("x64: spill offset overflow")?;
            }
        }
    }
    let mut raw_frame = spill_base
        .checked_add(next_spill_off)
        .ok_or("x64: stack frame size overflow")?;
    let saved_xmm_base = if !used_callee_xmm.is_empty() {
        let base = checked_align_i32(raw_frame, 16)?;
        let xmm_bytes = (used_callee_xmm.len() as i32) * 16;
        raw_frame = base
            .checked_add(xmm_bytes)
            .ok_or("x64: stack frame size overflow")?;
        base
    } else {
        0
    };
    let self_ret_stack_bytes = layout_rets_stack_bytes(ir.result_tys.iter().copied())?;
    let saved_ret_ptr_off = if self_ret_stack_bytes > 0 {
        raw_frame = raw_frame
            .checked_add(7)
            .ok_or("x64: stack frame size overflow")?
            & !7;
        let off = raw_frame;
        raw_frame = raw_frame
            .checked_add(8)
            .ok_or("x64: stack frame size overflow")?;
        Some(off)
    } else {
        None
    };
    let store_saved_r15_off = if needs_store_saved_r15 {
        raw_frame = raw_frame
            .checked_add(7)
            .ok_or("x64: stack frame size overflow")?
            & !7;
        let off = raw_frame;
        raw_frame = raw_frame
            .checked_add(8)
            .ok_or("x64: stack frame size overflow")?;
        Some(off)
    } else {
        None
    };
    let cont_buf_off = if cont_buf_bytes > 0 {
        let base = checked_align_i32(raw_frame, 16)?;
        raw_frame = base
            .checked_add(cont_buf_bytes)
            .ok_or("x64: stack frame size overflow")?;
        base
    } else {
        0
    };

    // On function entry, `call` pushed an 8-byte return address so `rsp % 16 == 8`.
    // Pushing `k` callee-saved regs shifts `rsp` by `8*k`. We want `(8 + 8*k + frame_size) % 16 == 0`.
    let pushes_bytes = (1 + used_callee_gp.len()) as i32 * 8;
    let frame_size = if raw_frame == 0
        && clobbers.is_empty()
        && gc_safepoint_pos.is_empty()
        && !(cfg.is_store && cfg.consume_fuel)
    {
        0
    } else {
        let total = pushes_bytes
            .checked_add(raw_frame)
            .and_then(|v| v.checked_add(15))
            .ok_or("x64: stack frame size overflow")?
            & !15;
        total - pushes_bytes
    };
    if frame_size > MAX_FRAME_BYTES {
        return Err(format!(
            "x64: function {} stack frame ({frame_size} B) exceeds cap {MAX_FRAME_BYTES} B",
            ir.func_index
        ));
    }
    let incoming_stack_base = frame_size
        .checked_add(pushes_bytes)
        .and_then(|v| v.checked_add(self_param_stack_bytes))
        .ok_or("x64: incoming stack parameter offset overflow")?;
    if incoming_stack_base > MAX_FRAME_BYTES.saturating_mul(2) {
        return Err(format!(
            "x64: function {} incoming stack offset ({incoming_stack_base} B) exceeds cap",
            ir.func_index
        ));
    }

    let mut block_live_in_gp = vec![0u16; n_blocks];
    let mut block_live_in_xmm = vec![0u32; n_blocks];
    if saved_live_words > 0 {
        for (oi, &bid) in block_order.iter().enumerate() {
            let mut gp_m = 0u16;
            let mut xmm_m = 0u32;
            let base = oi * saved_live_words;
            for w in 0..saved_live_words {
                let mut bits = saved_live_in[base + w];
                while bits != 0 {
                    let tz = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let c = (w << 6) + tz;
                    let vi = cb_vals[c] as usize;
                    if assigned[vi] {
                        match locs[vi] {
                            Loc::Gp(g) => gp_m |= 1u16 << g.id(),
                            Loc::Xmm(x) => xmm_m |= 1u32 << x.id(),
                            Loc::RematAddr { base_reg, .. } => gp_m |= 1u16 << base_reg.id(),
                            Loc::Spill(_) | Loc::Remat(_) => {}
                        }
                    }
                }
            }
            block_live_in_gp[bid as usize] = gp_m;
            block_live_in_xmm[bid as usize] = xmm_m;
        }
    } else if !saved_sparse_live_in.is_empty() {
        for (oi, &bid) in block_order.iter().enumerate() {
            let mut gp_m = 0u16;
            let mut xmm_m = 0u32;
            for &c in &saved_sparse_live_in[oi] {
                let vi = cb_vals[c as usize] as usize;
                if assigned[vi] {
                    match locs[vi] {
                        Loc::Gp(g) => gp_m |= 1u16 << g.id(),
                        Loc::Xmm(x) => xmm_m |= 1u32 << x.id(),
                        Loc::RematAddr { base_reg, .. } => gp_m |= 1u16 << base_reg.id(),
                        Loc::Spill(_) | Loc::Remat(_) => {}
                    }
                }
            }
            block_live_in_gp[bid as usize] = gp_m;
            block_live_in_xmm[bid as usize] = xmm_m;
        }
    }
    // 6b. Build exact per-safepoint GC stack maps via reverse intra-block liveness from exact `saved_live_out`.
    let mut safepoints: Vec<SafepointPlan> = Vec::new();
    if ir.uses_gc && !gc_safepoint_pos.is_empty() {
        let live_stamp = &mut scratch.gc_live_stamp;
        let live_vals = &mut scratch.gc_live_vals;
        reset_fill(live_stamp, n_vals, 0);
        let mut stamp = 0u32;
        let insert_traced =
            |v: Val, live_stamp: &mut [u32], cur_stamp: u32, live_vals: &mut Vec<u32>| {
                let vi = v.0 as usize;
                if ir.val_ref_kind(v).is_traced()
                    && val_remat[vi].is_none()
                    && live_stamp[vi] != cur_stamp
                {
                    live_stamp[vi] = cur_stamp;
                    live_vals.push(v.0);
                }
            };
        let snapshot_plan = |block_id: u32,
                             inst_idx: u32,
                             allow_all_regs: bool,
                             allow_callee_regs: bool,
                             live_vals: &mut Vec<u32>,
                             live_stamp: &[u32],
                             cur_stamp: u32,
                             locs: &[Loc],
                             out: &mut Vec<SafepointPlan>|
         -> Result<(), String> {
            let mut gc_slots = Vec::new();
            let mut ext_slots = Vec::new();
            let mut gc_regs = Vec::new();
            let mut ext_regs = Vec::new();
            live_vals.retain(|&vi| live_stamp[vi as usize] == cur_stamp);
            for &vi in live_vals.iter() {
                let kind = ir.val_ref_kind(Val(vi));
                match locs[vi as usize] {
                    Loc::Spill(off) => match kind {
                        ValRefKind::GcRef => gc_slots.push(off),
                        ValRefKind::ExternRef => ext_slots.push(off),
                        ValRefKind::None => {}
                    },
                    Loc::Gp(g)
                        if allow_all_regs || (allow_callee_regs && cfg.is_callee_saved_gp(g)) =>
                    {
                        match kind {
                            ValRefKind::GcRef => gc_regs.push(g),
                            ValRefKind::ExternRef => ext_regs.push(g),
                            ValRefKind::None => {}
                        }
                    }
                    other => {
                        return Err(format!(
                            "x64: GC safepoint fn {} bb{block_id} inst {inst_idx}: live traced v{vi} ({kind:?}) in {other:?}",
                            ir.func_index
                        ));
                    }
                }
            }
            super::sort::sort_i32(&mut gc_slots);
            gc_slots.dedup();
            super::sort::sort_i32(&mut ext_slots);
            ext_slots.dedup();
            super::sort::sort_gp(&mut gc_regs);
            gc_regs.dedup();
            super::sort::sort_gp(&mut ext_regs);
            ext_regs.dedup();
            out.push(SafepointPlan {
                block_id,
                inst_idx,
                gc_slots,
                ext_slots,
                gc_regs,
                ext_regs,
            });
            Ok(())
        };

        for (oi, &bid) in block_order.iter().enumerate() {
            if !gc_safepoint_blocks[oi] {
                continue;
            }
            stamp = stamp.wrapping_add(1);
            if stamp == 0 {
                live_stamp.fill(0);
                stamp = 1;
            }
            live_vals.clear();
            if saved_live_words > 0 {
                let base = oi * saved_live_words;
                for w in 0..saved_live_words {
                    let mut bits = saved_live_out[base + w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let c = (w << 6) + tz;
                        let vi = cb_vals[c];
                        insert_traced(Val(vi), live_stamp, stamp, live_vals);
                    }
                }
            } else if !saved_sparse_live_out.is_empty() {
                for &c in &saved_sparse_live_out[oi] {
                    let vi = cb_vals[c as usize];
                    insert_traced(Val(vi), live_stamp, stamp, live_vals);
                }
            }
            let bb = &ir.blocks[bid as usize];
            match bb.term {
                Term::CallCatch {
                    args, catch_args, ..
                } => {
                    for &v in ir.pool_slice(catch_args) {
                        insert_traced(v, live_stamp, stamp, live_vals);
                    }
                    snapshot_plan(
                        bid,
                        u32::MAX,
                        false,
                        cfg.is_store,
                        live_vals,
                        live_stamp,
                        stamp,
                        &locs,
                        &mut safepoints,
                    )?;
                    for &v in ir.pool_slice(args) {
                        insert_traced(v, live_stamp, stamp, live_vals);
                    }
                }
                Term::CallIndirectCatch {
                    idx,
                    args,
                    catch_args,
                    ..
                } => {
                    for &v in ir.pool_slice(catch_args) {
                        insert_traced(v, live_stamp, stamp, live_vals);
                    }
                    snapshot_plan(
                        bid,
                        u32::MAX,
                        false,
                        cfg.is_store,
                        live_vals,
                        live_stamp,
                        stamp,
                        &locs,
                        &mut safepoints,
                    )?;
                    insert_traced(idx, live_stamp, stamp, live_vals);
                    for &v in ir.pool_slice(args) {
                        insert_traced(v, live_stamp, stamp, live_vals);
                    }
                }
                Term::ReturnCall { args, .. } | Term::ReturnCallIndirect { args, .. } => {
                    let arg_stack_bytes = layout_args_stack_bytes(
                        ir.pool_slice(args)
                            .iter()
                            .map(|&av| ir.val_tys[av.0 as usize]),
                    )?;
                    if !cfg.is_store && arg_stack_bytes > self_param_stack_bytes {
                        safepoints.push(SafepointPlan {
                            block_id: bid,
                            inst_idx: u32::MAX,
                            gc_slots: Vec::new(),
                            ext_slots: Vec::new(),
                            gc_regs: Vec::new(),
                            ext_regs: Vec::new(),
                        });
                    }
                    bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                        insert_traced(v, live_stamp, stamp, live_vals);
                    });
                }
                _ => {
                    bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                        insert_traced(v, live_stamp, stamp, live_vals);
                    });
                }
            }
            for (ii, inst) in bb.insts.iter().enumerate().rev() {
                if let Some(r) = inst.res {
                    live_stamp[r.0 as usize] = 0;
                }
                match inst.op {
                    Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                        for &rv in ir.pool_slice(rets) {
                            live_stamp[rv.0 as usize] = 0;
                        }
                        snapshot_plan(
                            bid,
                            ii as u32,
                            false,
                            cfg.is_store,
                            live_vals,
                            live_stamp,
                            stamp,
                            &locs,
                            &mut safepoints,
                        )?;
                    }
                    op if op.is_cont_call() => {
                        snapshot_plan(
                            bid,
                            ii as u32,
                            false,
                            cfg.is_store,
                            live_vals,
                            live_stamp,
                            stamp,
                            &locs,
                            &mut safepoints,
                        )?;
                    }
                    _ => {}
                }
                inst.op.for_each_use(&ir.val_pool, |v| {
                    insert_traced(v, live_stamp, stamp, live_vals);
                });
                if inst.op.is_gc_alloc() {
                    snapshot_plan(
                        bid,
                        ii as u32,
                        true,
                        true,
                        live_vals,
                        live_stamp,
                        stamp,
                        &locs,
                        &mut safepoints,
                    )?;
                }
            }
            if cfg.is_store && cfg.consume_fuel && (bid == 0 || bb.is_loop_header) {
                snapshot_plan(
                    bid,
                    SAFEPOINT_BLOCK_ENTRY,
                    true,
                    true,
                    live_vals,
                    live_stamp,
                    stamp,
                    &locs,
                    &mut safepoints,
                )?;
            }
        }
        super::sort::sort_by_u64_u64_key(&mut safepoints, |sp| {
            ((u64::from(sp.block_id) << 32) | u64::from(sp.inst_idx), 0)
        });
    }
    if saved_live_in.capacity() <= SCRATCH_RECYCLE_CAP {
        scratch.live_in = saved_live_in;
    }
    if !saved_live_out.is_empty() && saved_live_out.capacity() <= SCRATCH_RECYCLE_CAP {
        scratch.live_out = saved_live_out;
    }
    if segs_pool.capacity() <= SCRATCH_RECYCLE_CAP {
        scratch.segs_pool = segs_pool;
    }

    Ok(AllocResult {
        locs,
        block_order,
        cached_host_ro,
        used_callee_gp,
        used_callee_xmm,
        saved_xmm_base,
        frame_size,
        outgoing_arg_bytes,
        ret_buf_off,
        ret_buf_bytes,
        saved_ret_ptr_off,
        store_saved_r15_off,
        cont_buf_off,
        cont_buf_bytes,
        block_live_in_gp,
        block_live_in_xmm,
        safepoints,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spill_colors_follow_liveness_order_and_prefer_peers() {
        let interval = |val, start, end, ty| Interval {
            val,
            start,
            end,
            seg_off: 0,
            seg_len: 0,
            ty,
            clob_gp: 0,
            clob_xmm: 0,
            score: 0,
            remat: None,
            remat_addr: None,
            remat_hoisted: false,
        };
        // v1 was evicted after v2 spilled, but expires before v0 starts.
        // v2 fits v0's hole. v3 conflicts with both occupants of that color.
        // v6 picks its peer v0 even though v3's color expired first.
        let mut intervals = [
            interval(0, 10, 50, Ty::I64),
            interval(2, 22, 39, Ty::I32),
            interval(1, 0, 10, Ty::F64),
            interval(3, 30, 41, Ty::F32),
            interval(4, 20, 48, Ty::V128),
            interval(5, 22, 40, Ty::V128),
            interval(6, 50, 54, Ty::I64),
        ];
        intervals[0].seg_len = 2;
        intervals[4].seg_off = 2;
        intervals[4].seg_len = 2;
        let pool = [(10, 22), (40, 50), (20, 22), (40, 48)];
        let mut peers = [[u32::MAX; 4]; 7];
        peers[2][0] = 0;
        peers[3][0] = 0;
        peers[6][0] = 0;

        let mut locs = [Loc::Spill(PENDING_SPILL); 7];
        let mut spills = intervals.each_ref();
        let bytes = color_spills(&mut spills, &pool, &peers, &mut locs, None).unwrap();
        assert_eq!(bytes, 32); // Two 8-byte colors and one 16-byte color.
        assert_eq!(locs[0], locs[1]);
        assert_eq!(locs[0], locs[2]);
        assert_ne!(locs[0], locs[3]);
        assert_eq!(locs[0], locs[6]);
        assert_eq!(locs[4], locs[5]);
        assert_ne!(locs[0], locs[4]);

        let weights = [10, 10, 10, 1, 10, 10, 10];
        let packed = pack_spill_slots(&spills, &mut locs, &weights, bytes, None).unwrap();
        assert_eq!(packed, bytes);
        assert_eq!(locs[0], Loc::Spill(0));
        assert_eq!(locs[4], Loc::Spill(16));
        assert_eq!(locs[3], Loc::Spill(8)); // Fill the alignment gap before v4.
    }
}
