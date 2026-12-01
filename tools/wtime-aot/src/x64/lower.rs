//! SSA IR -> x86-64 machine code lowering.
//!
//! Register conventions:
//! - Pinned: `R15 = Ctx*`, `R14 = mem_base`, `R13 = mem_len`, `R12 = pinned_global` (optional).
//! - Scratch (never allocated by regalloc):
//!   - `R11` / `Xmm15`: primary scratch, trap return code (`R11d`), and parallel-move cycle break.
//!   - `R10` / `Xmm14`: secondary scratch and parallel-move memory-to-memory copy temporary.
//! - Unified typed internal Wasm call ABI (`regalloc::layout_args` / `layout_rets`):
//!   - GP args: `Rdi, Rsi, Rdx, Rcx, R8, R9`, overflow on caller stack (8-byte aligned scalars, 16-byte aligned V128).
//!   - FP/V128 args: `Xmm0..Xmm7`, overflow on caller stack.
//!   - Trap return: `R11d` (`0` = ok, `1..22` = trap code).
//!   - GP results: `Rax, Rdx, Rcx, Rsi, Rdi, R8, R9`; FP/V128 results: `Xmm0..Xmm7`;
//!     overflow multi-value results stored into caller-owned stack buffer via `[r15 + OFF_RET_SPILL_PTR]`.

use std::collections::HashMap;

use super::asm::{Asm, Cond, Gp, Label, Mem, RelocTarget, Xmm};
use super::gc_rt;
use super::ir::{
    AtomicRmwOp, AtomicWidth, ByteMaskCombine, CmpBranchKind, CmpOp, FloatBinOp, FloatUnOp,
    GcFieldLoadKind, GcHeapTarget, IntBinOp, IrFunc, LoadKind, Op, StoreKind, Term, Ty, Val,
    ValRange, VecElemKind, VecReduceKind,
};
use super::module::{
    CompileBudget, GC_DISPLAY_LEN, GC_EXT_I31_TAG_HI, GC_HDR_KIND_ARRAY,
    GC_HDR_KIND_INTERNAL_EXTERN, GC_HDR_KIND_STRUCT, GcCompositeInfo, GcStorageKind,
    MAX_BLOCKS_PER_FN, MAX_FN_CODE_BYTES, MAX_FN_LOCAL_RODATA_BYTES, X64Module,
};
use super::regalloc::{
    AbiSlot, AllocResult, CALL_GP_ARGS, Loc, RematConst, layout_args, layout_rets,
};
use super::{
    CtxLayout, HELPER_ATOMIC_NOTIFY, HELPER_ATOMIC_WAIT, HELPER_EXTRA_MEM_COPY,
    HELPER_EXTRA_MEM_FILL, HELPER_EXTRA_MEM_GROW, HELPER_GC_ARRAY_COPY, HELPER_GC_ARRAY_FILL,
    HELPER_GC_ARRAY_FILL_RAW, HELPER_GC_ARRAY_INIT_DATA, HELPER_GC_ARRAY_INIT_ELEM,
    HELPER_GC_COLLECT, HELPER_MEM_COPY, HELPER_MEM_FILL, HELPER_MEM_GROW, HELPER_MEM_INIT,
    HELPER_STORE_EXN_ALLOC, HELPER_TABLE_COPY, HELPER_TABLE_FILL, HELPER_TABLE_GROW,
    HELPER_TABLE_INIT, HELPER_TRUNC_BASE, OFF_MEM_BASE, OFF_MEM_LEN, OFF_MEM_RESERVE_BYTES,
    OFF_RET_SPILL_PTR, OFF_SCRATCH_TMP, OFF_STACK_FLOOR, OFF_STORE_CANON_MAP, OFF_STORE_FUNC_REFS,
    OFF_STORE_MEM_DESCS, OFF_STORE_PTR, OFF_STORE_TABLE_DESCS, OFF_STORE_TAG_IDS, RodataConsts,
    STORE_OFF_EXN_ACTIVE, STORE_OFF_RET_SPILL_PTR, STORE_OFF_TYPE_DESCS_PTR, TRAP_ALLOC_FAILED,
    TRAP_CALL_STACK, TRAP_DIV_ZERO, TRAP_INDIRECT_CALL, TRAP_INT_OVERFLOW, TRAP_OOB,
    TRAP_TABLE_OOB, TRAP_UNALIGNED_ATOMIC, TRAP_UNREACHABLE,
};

const SCRATCH_GP1: Gp = Gp::R11;
const SCRATCH_GP2: Gp = Gp::R10;
const SCRATCH_FP1: Xmm = Xmm::Xmm15;
const SCRATCH_FP2: Xmm = Xmm::Xmm14;

/// Generalized location used by the parallel-move resolver.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MoveLoc {
    Gp(Gp),
    Xmm(Xmm),
    /// `[rsp + disp]`
    Stack(i32),
    /// Pure constant source (never a destination; emitted after all reg/stack moves).
    Remat(RematConst),
    /// Rematerialized `base_reg + disp` address source (never a destination; reads `Gp(base_reg)`).
    RematAddr {
        base_reg: Gp,
        disp: i32,
        is64: bool,
    },
}

impl From<Loc> for MoveLoc {
    fn from(l: Loc) -> Self {
        match l {
            Loc::Gp(g) => MoveLoc::Gp(g),
            Loc::Xmm(x) => MoveLoc::Xmm(x),
            Loc::Spill(off) => MoveLoc::Stack(off),
            Loc::Remat(rc) => MoveLoc::Remat(rc),
            Loc::RematAddr {
                base_reg,
                disp,
                is64,
                ..
            } => MoveLoc::RematAddr {
                base_reg,
                disp,
                is64,
            },
        }
    }
}

#[inline]
fn move_src_read_loc(src: MoveLoc) -> MoveLoc {
    match src {
        MoveLoc::RematAddr { base_reg, .. } => MoveLoc::Gp(base_reg),
        other => other,
    }
}

/// Emits a single move `dst <- src`.
/// Memory-to-memory copies use `SCRATCH_GP2` (`R10`) / `SCRATCH_FP2` (`Xmm14`) exclusively,
/// keeping `SCRATCH_GP1` (`R11`) / `SCRATCH_FP1` (`Xmm15`) completely disjoint for cycle breaking!
fn emit_single_move(asm: &mut Asm, dst: MoveLoc, src: MoveLoc, ty: Ty) {
    if dst == src {
        return;
    }
    let is64 = ty == Ty::I64;
    match (dst, src) {
        (MoveLoc::Gp(d), MoveLoc::Gp(s)) => asm.mov_rr(is64, d, s),
        (MoveLoc::Gp(d), MoveLoc::Stack(off)) => asm.mov_rm(is64, d, Mem::base_disp(Gp::Rsp, off)),
        (MoveLoc::Stack(off), MoveLoc::Gp(s)) => asm.mov_mr(is64, Mem::base_disp(Gp::Rsp, off), s),
        (MoveLoc::Xmm(d), MoveLoc::Xmm(s)) => asm.movaps_rr(d, s),
        (MoveLoc::Xmm(d), MoveLoc::Stack(off)) => {
            emit_fp_load(asm, d, Mem::base_disp(Gp::Rsp, off), ty)
        }
        (MoveLoc::Stack(off), MoveLoc::Xmm(s)) => {
            emit_fp_store(asm, Mem::base_disp(Gp::Rsp, off), s, ty)
        }
        (MoveLoc::Gp(d), MoveLoc::Remat(RematConst::I32(c))) => asm.mov_ri32(d, c as u32),
        (MoveLoc::Gp(d), MoveLoc::Remat(RematConst::I64(c))) => asm.mov_ri64(d, c as u64),
        (MoveLoc::Stack(off), MoveLoc::Remat(RematConst::I32(c))) => {
            asm.mov_mi32(false, Mem::base_disp(Gp::Rsp, off), c);
        }
        (MoveLoc::Stack(off), MoveLoc::Remat(RematConst::I64(c))) => {
            if let Ok(imm32) = i32::try_from(c) {
                asm.mov_mi32(true, Mem::base_disp(Gp::Rsp, off), imm32);
            } else {
                asm.mov_ri64(SCRATCH_GP2, c as u64);
                asm.mov_mr(true, Mem::base_disp(Gp::Rsp, off), SCRATCH_GP2);
            }
        }
        (MoveLoc::Xmm(d), MoveLoc::Remat(RematConst::F32(bits))) => {
            if bits == 0 {
                asm.xorps(d, d);
            } else {
                let loff = asm.intern_f32(bits);
                asm.movss_rip(d, RelocTarget::LocalRodata(loff));
            }
        }
        (MoveLoc::Xmm(d), MoveLoc::Remat(RematConst::F64(bits))) => {
            if bits == 0 {
                asm.xorps(d, d);
            } else {
                let loff = asm.intern_f64(bits);
                asm.movsd_rip(d, RelocTarget::LocalRodata(loff));
            }
        }
        (MoveLoc::Stack(off), MoveLoc::Remat(RematConst::F32(bits))) => {
            asm.mov_mi32(false, Mem::base_disp(Gp::Rsp, off), bits as i32);
        }
        (MoveLoc::Stack(off), MoveLoc::Remat(RematConst::F64(bits))) => {
            if let Ok(imm32) = i32::try_from(bits as i64) {
                asm.mov_mi32(true, Mem::base_disp(Gp::Rsp, off), imm32);
            } else {
                asm.mov_ri64(SCRATCH_GP2, bits);
                asm.mov_mr(true, Mem::base_disp(Gp::Rsp, off), SCRATCH_GP2);
            }
        }
        (
            MoveLoc::Gp(d),
            MoveLoc::RematAddr {
                base_reg,
                disp,
                is64,
            },
        ) => {
            asm.lea(is64, d, Mem::base_disp(base_reg, disp));
        }
        (
            MoveLoc::Stack(off),
            MoveLoc::RematAddr {
                base_reg,
                disp,
                is64,
            },
        ) => {
            asm.lea(is64, SCRATCH_GP2, Mem::base_disp(base_reg, disp));
            asm.mov_mr(is64, Mem::base_disp(Gp::Rsp, off), SCRATCH_GP2);
        }
        // Memory-to-memory through scratch2 (`R10` / `Xmm14`) so cycle-breaking scratch1 (`R11` / `Xmm15`) is never clobbered:
        (MoveLoc::Stack(doff), MoveLoc::Stack(soff)) => {
            if ty.is_fp() {
                emit_fp_load(asm, SCRATCH_FP2, Mem::base_disp(Gp::Rsp, soff), ty);
                emit_fp_store(asm, Mem::base_disp(Gp::Rsp, doff), SCRATCH_FP2, ty);
            } else {
                asm.mov_rm(is64, SCRATCH_GP2, Mem::base_disp(Gp::Rsp, soff));
                asm.mov_mr(is64, Mem::base_disp(Gp::Rsp, doff), SCRATCH_GP2);
            }
        }
        _ => unreachable!("mismatched move kinds: {dst:?} <- {src:?} ({ty:?})"),
    }
}

fn emit_fp_load(asm: &mut Asm, dst: Xmm, mem: Mem, ty: Ty) {
    match ty {
        Ty::F32 => asm.movss_xm(dst, mem),
        Ty::F64 => asm.movsd_xm(dst, mem),
        Ty::V128 => asm.movdqu_xm(dst, mem),
        _ => unreachable!(),
    }
}

fn emit_fp_store(asm: &mut Asm, mem: Mem, src: Xmm, ty: Ty) {
    match ty {
        Ty::F32 => asm.movss_mx(mem, src),
        Ty::F64 => asm.movsd_mx(mem, src),
        Ty::V128 => asm.movdqu_mx(mem, src),
        _ => unreachable!(),
    }
}

/// Verified O(M) parallel-move resolver (handles arbitrary disjoint cycles, stack swaps, and
/// duplicate sources) using source-use counts.
/// Uses `SCRATCH_GP1`/`SCRATCH_FP1` (`R11`/`Xmm15`) for cycle breaking and
/// `SCRATCH_GP2`/`SCRATCH_FP2` (`R10`/`Xmm14`) for memory-to-memory copies.
pub fn emit_parallel_moves(asm: &mut Asm, raw_moves: &[(MoveLoc, MoveLoc, Ty)]) {
    if raw_moves.is_empty() {
        return;
    }
    if raw_moves.len() == 1 {
        let (d, s, ty) = raw_moves[0];
        assert!(
            !matches!(d, MoveLoc::Remat(_) | MoveLoc::RematAddr { .. }),
            "parallel move destination cannot be Remat"
        );
        if d != s {
            emit_single_move(asm, d, s, ty);
        }
        return;
    }
    // Assert distinct destinations across ALL raw moves BEFORE filtering self-moves (`d == s`),
    // using zero-allocation O(M^2) check for small move sets (<= 16, 99.9% of call/edge sites).
    if raw_moves.len() <= 16 {
        for (i, &(dst, _, _)) in raw_moves.iter().enumerate() {
            assert!(
                !matches!(dst, MoveLoc::Remat(_) | MoveLoc::RematAddr { .. }),
                "parallel move destination cannot be Remat"
            );
            for &(prev_dst, _, _) in &raw_moves[..i] {
                assert!(
                    dst != prev_dst,
                    "parallel moves must have distinct destinations"
                );
            }
        }
    } else {
        let mut seen_dst: HashMap<MoveLoc, ()> = HashMap::with_capacity(raw_moves.len());
        for &(dst, _, _) in raw_moves {
            assert!(
                !matches!(dst, MoveLoc::Remat(_) | MoveLoc::RematAddr { .. }),
                "parallel move destination cannot be Remat"
            );
            assert!(
                seen_dst.insert(dst, ()).is_none(),
                "parallel moves must have distinct destinations"
            );
        }
    }
    // Zero-allocation fast path for <= 16 moves (covers virtually every call site & CFG edge).
    if raw_moves.len() <= 16 {
        let mut moves = [(MoveLoc::Gp(Gp::Rax), MoveLoc::Gp(Gp::Rax), Ty::I32); 16];
        let mut remats = [(MoveLoc::Gp(Gp::Rax), MoveLoc::Gp(Gp::Rax), Ty::I32); 16];
        let mut n = 0usize;
        let mut n_remat = 0usize;
        for &(d, s, ty) in raw_moves {
            if d == s {
                continue;
            }
            if matches!(s, MoveLoc::Remat(_)) {
                remats[n_remat] = (d, s, ty);
                n_remat += 1;
            } else {
                moves[n] = (d, s, ty);
                n += 1;
            }
        }
        if n == 1 {
            emit_single_move(asm, moves[0].0, moves[0].1, moves[0].2);
        } else if n > 1 {
            let mut active = [false; 16];
            let mut remaining = n;
            for a in active.iter_mut().take(n) {
                *a = true;
            }
            while remaining > 0 {
                // Drain any active move whose `dst` is not read as `src` by any OTHER active move.
                let mut progressed = true;
                while progressed {
                    progressed = false;
                    for i in 0..n {
                        if !active[i] {
                            continue;
                        }
                        let dst = moves[i].0;
                        let mut blocked = false;
                        for j in 0..n {
                            if j != i && active[j] && move_src_read_loc(moves[j].1) == dst {
                                blocked = true;
                                break;
                            }
                        }
                        if !blocked {
                            active[i] = false;
                            remaining -= 1;
                            emit_single_move(asm, moves[i].0, moves[i].1, moves[i].2);
                            progressed = true;
                        }
                    }
                }
                if remaining == 0 {
                    break;
                }
                // Break one cycle using scratch register.
                let k = (0..n).find(|&i| active[i]).unwrap();
                let (_, src0, ty0) = moves[k];
                let tmp = if ty0.is_fp() {
                    MoveLoc::Xmm(SCRATCH_FP1)
                } else {
                    MoveLoc::Gp(SCRATCH_GP1)
                };
                debug_assert!(src0 != tmp, "parallel move cycle already in scratch");
                emit_single_move(asm, tmp, src0, ty0);
                moves[k].1 = tmp;
            }
        }
        for &(d, s, ty) in &remats[..n_remat] {
            emit_single_move(asm, d, s, ty);
        }
        return;
    }
    let mut moves: Vec<(MoveLoc, MoveLoc, Ty)> = Vec::with_capacity(raw_moves.len());
    let mut remat_moves: Vec<(MoveLoc, MoveLoc, Ty)> = Vec::new();
    for &(d, s, ty) in raw_moves {
        if d == s {
            continue;
        }
        if matches!(s, MoveLoc::Remat(_)) {
            remat_moves.push((d, s, ty));
        } else {
            moves.push((d, s, ty));
        }
    }
    let n = moves.len();
    if n > 0 {
        let mut active = vec![true; n];
        let mut remaining = n;
        let mut src_uses: HashMap<MoveLoc, usize> = HashMap::with_capacity(n);
        let mut dst_to_idx: HashMap<MoveLoc, usize> = HashMap::with_capacity(n);
        for (i, &(dst, src, _)) in moves.iter().enumerate() {
            let sr = move_src_read_loc(src);
            if sr != dst {
                *src_uses.entry(sr).or_insert(0) += 1;
            }
            let prev = dst_to_idx.insert(dst, i);
            assert!(
                prev.is_none(),
                "parallel moves must have distinct destinations"
            );
        }
        let mut ready: Vec<usize> = Vec::with_capacity(n);
        for (i, &(dst, _, _)) in moves.iter().enumerate() {
            if src_uses.get(&dst).copied().unwrap_or(0) == 0 {
                ready.push(i);
            }
        }
        let mut scan_cursor = 0usize;
        while remaining > 0 {
            while let Some(i) = ready.pop() {
                if !active[i] {
                    continue;
                }
                active[i] = false;
                remaining -= 1;
                let (dst, src, ty) = moves[i];
                emit_single_move(asm, dst, src, ty);
                let sr = move_src_read_loc(src);
                if sr != dst
                    && let Some(cnt) = src_uses.get_mut(&sr)
                {
                    *cnt -= 1;
                    if *cnt == 0
                        && let Some(&producer) = dst_to_idx.get(&sr)
                        && active[producer]
                    {
                        ready.push(producer);
                    }
                }
            }
            if remaining == 0 {
                break;
            }
            // All non-cycle trees have drained, so every remaining active node has `src_uses[dst] >= 1`
            // and forms cycles.
            while scan_cursor < n && !active[scan_cursor] {
                scan_cursor += 1;
            }
            let k = scan_cursor;
            let (dst0, src0, ty0) = moves[k];
            let tmp = if ty0.is_fp() {
                MoveLoc::Xmm(SCRATCH_FP1)
            } else {
                MoveLoc::Gp(SCRATCH_GP1)
            };
            debug_assert!(src0 != tmp, "parallel move cycle already in scratch");
            emit_single_move(asm, tmp, src0, ty0);
            moves[k].1 = tmp;
            *src_uses.entry(tmp).or_insert(0) += 1;
            let sr0 = move_src_read_loc(src0);
            if sr0 != dst0
                && let Some(cnt) = src_uses.get_mut(&sr0)
            {
                *cnt -= 1;
                if *cnt == 0
                    && let Some(&producer) = dst_to_idx.get(&sr0)
                    && active[producer]
                {
                    ready.push(producer);
                }
            }
        }
    }
    // Emit constant-source moves strictly AFTER all reg/stack moves so they never overwrite a live source.
    for (dst, src, ty) in remat_moves {
        emit_single_move(asm, dst, src, ty);
    }
}

/// Exact Granlund–Montgomery unsigned division constants (Hacker's Delight Fig. 10-2)
/// for `w`-bit (`32` or `64`) unsigned `n / d` (`d >= 2`, non-power-of-two).
/// Returns `(magic, shift, add)`:
/// - `!add`: `q = mulhi_u(n, magic) >> shift`
/// - `add`:  `t = mulhi_u(n, magic); q = (((n - t) >> 1) + t) >> (shift - 1)`
pub(crate) fn magic_u(w: u32, d: u64) -> (u64, u32, bool) {
    let two_w_1: u128 = 1u128 << (w - 1);
    let max_u: u128 = (two_w_1 << 1) - 1;
    let d128 = d as u128;
    let nc = max_u - ((max_u + 1) % d128);
    let mut p = w - 1;
    let mut q1 = two_w_1 / nc;
    let mut r1 = two_w_1 - q1 * nc;
    let mut q2 = (two_w_1 - 1) / d128;
    let mut r2 = (two_w_1 - 1) - q2 * d128;
    let mut add = false;
    loop {
        p += 1;
        if r1 >= nc - r1 {
            q1 = 2 * q1 + 1;
            r1 = 2 * r1 - nc;
        } else {
            q1 *= 2;
            r1 *= 2;
        }
        if r2 + 1 >= d128 - r2 {
            if q2 >= two_w_1 - 1 {
                add = true;
            }
            q2 = 2 * q2 + 1;
            r2 = 2 * r2 + 1 - d128;
        } else {
            if q2 >= two_w_1 {
                add = true;
            }
            q2 *= 2;
            r2 = 2 * r2 + 1;
        }
        let delta = d128 - 1 - r2;
        if !(p < 2 * w && (q1 < delta || (q1 == delta && r1 == 0))) {
            break;
        }
    }
    let magic = ((q2 + 1) & max_u) as u64;
    (magic, p - w, add)
}

/// Exact Granlund–Montgomery signed division constants (Hacker's Delight Fig. 10-1)
/// for `w`-bit (`32` or `64`) signed `n / d` (`|d| >= 2`, `d != MIN`).
/// Returns `(magic_sign_ext_i64, shift, add_sub)` where `add_sub` is `+1`, `-1`, or `0`.
pub(super) fn magic_s(w: u32, d: i64) -> (i64, u32, i8) {
    let two_w_1: u128 = 1u128 << (w - 1);
    let ad = d.unsigned_abs() as u128;
    let t = two_w_1 + u128::from(d < 0);
    let anc = t - 1 - (t % ad);
    let mut p = w - 1;
    let mut q1 = two_w_1 / anc;
    let mut r1 = two_w_1 - q1 * anc;
    let mut q2 = two_w_1 / ad;
    let mut r2 = two_w_1 - q2 * ad;
    loop {
        p += 1;
        q1 *= 2;
        r1 *= 2;
        if r1 >= anc {
            q1 += 1;
            r1 -= anc;
        }
        q2 *= 2;
        r2 *= 2;
        if r2 >= ad {
            q2 += 1;
            r2 -= ad;
        }
        let delta = ad - r2;
        if !(q1 < delta || (q1 == delta && r1 == 0)) {
            break;
        }
    }
    let mut mag = (q2 + 1) as u64;
    if d < 0 {
        mag = mag.wrapping_neg();
    }
    let m_signed = if w == 32 {
        i64::from(mag as u32 as i32)
    } else {
        mag as i64
    };
    let add_sub = if d > 0 && m_signed < 0 {
        1
    } else if d < 0 && m_signed > 0 {
        -1
    } else {
        0
    };
    (m_signed, p - w, add_sub)
}

fn cmp_to_cond(op: CmpOp) -> Cond {
    match op {
        CmpOp::Eq => Cond::E,
        CmpOp::Ne => Cond::Ne,
        CmpOp::LtS => Cond::L,
        CmpOp::LtU => Cond::B,
        CmpOp::GtS => Cond::G,
        CmpOp::GtU => Cond::A,
        CmpOp::LeS => Cond::Le,
        CmpOp::LeU => Cond::Be,
        CmpOp::GeS => Cond::Ge,
        CmpOp::GeU => Cond::Ae,
    }
}

/// Resolved CPU ISA feature flags enforced by both lowering and `blot_aot_new`'s CPUID gate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TargetIsa {
    /// Emit `lzcnt`/`tzcnt` when true; emit branchless portable `bsr`/`bsf` + `cmovz` when false.
    pub has_abm_bmi1: bool,
    /// Emit BMI2 `shlx`/`shrx`/`sarx`/`rorx` when true (eliminating `RCX` shift clobbers on `x64-v3`).
    pub has_bmi2: bool,
    /// Emit AVX2 256-bit VEX sequences (`vmovdqu ymm`, `vpbroadcastb ymm`, `vpsadbw ymm`) + `vzeroupper`
    /// when true, gated by CPUID leaf 1 OSXSAVE/AVX, leaf 7 AVX2, and `xgetbv(0) & 6 == 6`.
    pub has_avx2: bool,
    /// Emit AVX-512F/DQ/BW/VL 512-bit ZMM + 128-bit EVEX (`vpternlogd`) sequences + `vzeroupper`
    /// when true, gated by CPUID leaf 7 AVX512{F,DQ,BW,VL} and `xgetbv(0) & 0xe6 == 0xe6`.
    pub has_avx512: bool,
}

/// Intra-block live integer `RFLAGS` state preserved across flag-clean instructions (`mov`, `cmovcc`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiveFlags {
    IntRR {
        is64: bool,
        a: Val,
        b: Val,
    },
    IntRI {
        is64: bool,
        a: Val,
        imm: i32,
    },
    /// `ZF` is exact for `(val == 0)` from an immediately preceding `add`/`sub`/`and`/`or`/`xor`.
    /// Only valid for equality/inequality checks against zero (`BranchIf`, `Eq 0`, `Ne 0`).
    IntZero {
        is64: bool,
        val: Val,
    },
}

fn paired_root_inputs(first: super::ir::Inst, second: super::ir::Inst) -> Option<(Val, Val)> {
    match (first.op, second.op) {
        (Op::V128Un { op: 0xfdef, a }, Op::V128Un { op: 0xfdef, a: b }) if first.res != Some(b) => {
            Some((a, b))
        }
        _ => None,
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct SharedGcKey {
    spill_gc_regs: Vec<Gp>,
    spill_ext_regs: Vec<Gp>,
    gc_slots: Vec<i32>,
    ext_slots: Vec<i32>,
    live_callee_mask: u8,
}

fn store_gc_key(plan: &super::regalloc::SafepointPlan) -> SharedGcKey {
    let mut spill_gc_regs = Vec::new();
    let mut spill_ext_regs = Vec::new();
    let mut live_callee_mask = 0u8;
    for &g in &plan.gc_regs {
        if let Some(bit) = Lower::callee_gp_bit(g) {
            live_callee_mask |= bit;
        } else {
            spill_gc_regs.push(g);
        }
    }
    for &g in &plan.ext_regs {
        if let Some(bit) = Lower::callee_gp_bit(g) {
            live_callee_mask |= bit;
        } else {
            spill_ext_regs.push(g);
        }
    }
    SharedGcKey {
        spill_gc_regs,
        spill_ext_regs,
        gc_slots: plan.gc_slots.clone(),
        ext_slots: plan.ext_slots.clone(),
        live_callee_mask,
    }
}

struct Lower<'a> {
    ir: &'a IrFunc,
    alloc: &'a AllocResult,
    module: &'a X64Module,
    layout: &'a CtxLayout,
    ro: &'a RodataConsts,
    isa: TargetIsa,
    /// Optional per-function transitive trap-capability table (Step 8b, indexed by Wasm `func_index`).
    fn_can_trap: Option<&'a [bool]>,
    asm: Asm,
    bb_labels: Vec<Label>,
    trap_oob: Option<Label>,
    trap_table_oob: Option<Label>,
    trap_ci: Option<Label>,
    trap_div0: Option<Label>,
    trap_int_ovf: Option<Label>,
    trap_unreach: Option<Label>,
    trap_alloc: Option<Label>,
    trap_unaligned: Option<Label>,
    extra_traps: Vec<(Label, u8)>,
    aliased_trap: Vec<bool>,
    trap_interrupt: Option<Label>,
    trap_prop: Option<Label>,
    restore_ctx: Option<Label>,
    epilogue_ok: Option<Label>,
    epilogue_trap: Option<Label>,
    /// Current basic block ID and instruction index (`u32::MAX` for terminator) for GC safepoint lookup.
    cur_bb: u32,
    cur_inst: u32,
    /// Deferred cold edge-copy trampolines `(trampoline_label, target_bb, args)` emitted after blocks.
    edge_tramps: Vec<(Label, u32, ValRange)>,
    /// Interns repeated `(target_bb, args.start, args.len)` edge trampolines (e.g. dense `br_table`).
    edge_tramp_cache: HashMap<(u32, u32, u32), Label>,
    /// Cold out-of-line 128-bit overlap fallback stubs for `Op::SlpWideChain` (`(slow_lbl, resume_lbl, desc_idx, args)`).
    wide_slow_tramps: Vec<(Label, Label, u32, ValRange)>,
    /// Cold out-of-line `HELPER_GC_COLLECT` slow-path stubs for inline GC bump allocation.
    gc_alloc_stubs: Vec<ColdGcAllocStub>,
    bump_helpers: HashMap<SharedGcKey, Label>,
    outline_fixed_alloc: bool,
    /// Precomputed bump-pointer folding action for the current fixed GC allocation instruction.
    cur_gc_alloc_action: GcAllocBatchAction,
    /// Globally non-null SSA `Val`s (from Wasm non-nullable ref types & non-null defs).
    global_nonnull: Vec<bool>,
    /// Flow-sensitive non-null tracking for GC ref `Val`s in the current basic block.
    known_nonnull: Vec<bool>,
    /// Trail of indices set in `known_nonnull` for O(1)-amortized block-entry reset.
    nonnull_trail: Vec<u32>,
    /// Intra-block tracking of GC objects allocated since the last GC safepoint
    /// (provably still in the Young Nursery, allowing write barriers to be elided).
    known_young: Vec<bool>,
    /// Trail of indices set in `known_young` for O(1)-amortized reset.
    young_trail: Vec<u32>,
    /// SSA `Val`s statically known to be `i31ref` (tagged non-pointer, never needs a write barrier).
    val_is_i31: Vec<bool>,
    /// Intra-block zero-gap cache of the spilled 64-bit GC pointer currently held in `SCRATCH_GP2`.
    sgp2_val: Option<(Val, usize)>,
    /// Lazily populated map of `Val`s defined by non-zero, non-NaN `ConstF32`/`ConstF64` ops
    /// (enables bit-exact SSE2 `min`/`max` lowering for non-strict `<=`/`>=` clamps like `clamp(x, -100.0, 100.0)`).
    fp_nz_consts: Option<Vec<bool>>,
    /// Lazily populated map of SSA `Val`s whose defining x86-64 emission guarantees bits `32..63 == 0`,
    /// allowing redundant `movl %r, %r` zero-extensions on `I32WrapI64`/`I64ExtendI32U` to be elided.
    val_upper32_zero: Option<Vec<bool>>,
    /// Intra-block live integer `RFLAGS` state for redundant `cmp` elision across adjacent
    /// `Op::CmpSelect` / `Term::CmpBranch` instructions.
    live_flags: Option<LiveFlags>,
    /// Intra-block spill-slot register cache (zero-gap non-scratch commits + audited
    /// multi-instruction `SCRATCH_GP1`/`SCRATCH_GP2` value caching).
    spill_cache: SpillRegCache,
    /// Incoming integer arguments still in their ABI registers after the
    /// prologue moves. These aliases expire as soon as body code is emitted.
    entry_call_args: Option<(usize, [Option<Val>; CALL_GP_ARGS.len()])>,
}

#[derive(Clone, Copy, Default)]
struct SpillRegCache {
    /// `(val, any_gp, asm_len_after_store)` valid iff `asm.code.len() == saved_len`.
    zero_gap: Option<(Val, Gp, usize)>,
    /// `[SCRATCH_GP1 (R11), SCRATCH_GP2 (R10)]` currently holding spilled `Val`s with valid width.
    scratch: [Option<Val>; 2],
    /// Whether `gp_read` / `gp_read_preserve_flags` is allowed to record a freshly loaded spill
    /// value into `scratch[0]` / `scratch[1]` during the current instruction (only true for
    /// audited scratch-preserving instructions!).
    populate_scratch: [bool; 2],
    /// Set by `gp_commit` when the current instruction freshly committed a spilled result into a
    /// scratch register (`Some(0)` or `Some(1)`).
    committed_scratch: Option<usize>,
}

impl SpillRegCache {
    #[inline]
    fn scratch_idx(g: Gp) -> Option<usize> {
        if g == SCRATCH_GP1 {
            Some(0)
        } else if g == SCRATCH_GP2 {
            Some(1)
        } else {
            None
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.zero_gap = None;
        self.scratch = [None, None];
        self.populate_scratch = [false, false];
        self.committed_scratch = None;
    }

    #[inline]
    fn clobber_scratch(&mut self, g: Gp) {
        if let Some(si) = Self::scratch_idx(g) {
            self.scratch[si] = None;
        }
    }

    #[inline]
    fn lookup(&self, v: Val, asm_len: usize) -> Option<Gp> {
        if self.scratch[0] == Some(v) {
            return Some(SCRATCH_GP1);
        }
        if self.scratch[1] == Some(v) {
            return Some(SCRATCH_GP2);
        }
        if let Some((sv, reg, saved_len)) = self.zero_gap
            && sv == v
            && saved_len == asm_len
        {
            return Some(reg);
        }
        None
    }
}

const MIN_NON_LOOP_FIXED_SITES: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum GcAllocBatchAction {
    /// Standard individual bump-pointer check + cold GC stub.
    Normal,
    /// First allocation in a folded batch: reserve and commit `total_bytes` in one
    /// check/stub/store, returning `batch_base` for this first object.
    ReserveAndAlloc(u32),
    /// Subsequent allocation in a folded batch whose space was already committed by the
    /// leading `ReserveAndAlloc`. When `anchor` is `Some((reg, delta))`, `reg` holds an
    /// earlier live object from the same batch so `new_obj = lea [reg + delta]` with zero
    /// memory traffic; otherwise `new_obj = gc_alloc_ptr - tail_offset` with zero stores.
    PreReserved {
        tail_offset: u32,
        anchor: Option<(Gp, u32)>,
    },
}

#[derive(Clone, Copy)]
enum ColdGcAllocKind {
    FixedStore(i32),
    FixedStandalone(u32),
    DynStore,
    DynStandalone,
}

#[derive(Clone, Copy)]
struct ColdGcAllocStub {
    slow_lbl: Label,
    ret_lbl: Label,
    bb: u32,
    inst: u32,
    kind: ColdGcAllocKind,
}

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
    fn is_upper32_zero(&mut self, v: Val) -> bool {
        if matches!(self.loc(v), Loc::Remat(RematConst::I32(_))) {
            return true;
        }
        if let Loc::Remat(RematConst::I64(c)) = self.loc(v) {
            return (c as u64) <= u32::MAX as u64;
        }
        let table =
            self.val_upper32_zero.get_or_insert_with(|| {
                let mut flags = vec![false; self.ir.val_tys.len()];
                for bb in &self.ir.blocks {
                    for inst in &bb.insts {
                        let Some(res) = inst.res else {
                            continue;
                        };
                        let z = match inst.op {
                            Op::ConstI32(_)
                            | Op::I32Eqz(_)
                            | Op::I64Eqz(_)
                            | Op::I32Clz(_)
                            | Op::I32Ctz(_)
                            | Op::I32Popcnt(_)
                            | Op::I64Clz(_)
                            | Op::I64Ctz(_)
                            | Op::I64Popcnt(_)
                            | Op::I32WrapI64(_)
                            | Op::I64ExtendI32U(_)
                            | Op::I32Extend8S(_)
                            | Op::I32Extend16S(_)
                            | Op::I32Bin(..)
                            | Op::I32BinImm(..)
                            | Op::AddScaled { is64: false, .. }
                            | Op::I32Cmp(..)
                            | Op::I32CmpImm(..)
                            | Op::I64Cmp(..)
                            | Op::I64CmpImm(..)
                            | Op::F32Cmp(..)
                            | Op::F64Cmp(..)
                            | Op::I32ReinterpretF32(_)
                            | Op::MemByteSum { .. }
                            | Op::VecReduceLoop {
                                kind:
                                    VecReduceKind::I32Sum
                                    | VecReduceKind::I32Xor
                                    | VecReduceKind::I32Dot,
                                ..
                            }
                            | Op::SimdOuterLoop { .. }
                            | Op::V128ToI32 { .. }
                            | Op::Avx2ByteMask32 { .. }
                            | Op::ArrayLen(_)
                            | Op::I31GetS(_)
                            | Op::I31GetU(_)
                            | Op::RefEq(..)
                            | Op::RefTest { .. } => true,
                            Op::StructGet { kind, .. } | Op::ArrayGet { kind, .. } => matches!(
                                kind,
                                GcFieldLoadKind::I8S
                                    | GcFieldLoadKind::I8U
                                    | GcFieldLoadKind::I16S
                                    | GcFieldLoadKind::I16U
                                    | GcFieldLoadKind::Val(Ty::I32)
                            ),
                            Op::ConstI64(c) => (c as u64) <= u32::MAX as u64,
                            Op::I64BinImm(IntBinOp::ShrU, _, imm) => (imm & 63) >= 32,
                            Op::I64BinImm(IntBinOp::And, _, imm) => imm >= 0,
                            Op::Load { kind, .. } | Op::LoadScaled { kind, .. } => matches!(
                                kind,
                                LoadKind::I32
                                    | LoadKind::I32Load8S
                                    | LoadKind::I32Load8U
                                    | LoadKind::I32Load16S
                                    | LoadKind::I32Load16U
                                    | LoadKind::I64Load8U
                                    | LoadKind::I64Load16U
                                    | LoadKind::I64Load32U
                            ),
                            Op::V128ExtractLane { kind, .. } => matches!(
                                kind,
                                super::ir::SimdLaneKind::I8x16S
                                    | super::ir::SimdLaneKind::I8x16U
                                    | super::ir::SimdLaneKind::I16x8S
                                    | super::ir::SimdLaneKind::I16x8U
                                    | super::ir::SimdLaneKind::I32x4
                            ),
                            _ => false,
                        };
                        if z {
                            flags[res.0 as usize] = true;
                        }
                    }
                }
                flags
            });
        table.get(v.0 as usize).copied().unwrap_or(false)
    }
    fn is_nonzero_non_nan_fp_const(&mut self, v: Val) -> bool {
        match self.loc(v) {
            Loc::Remat(RematConst::F32(bits)) => {
                return (bits & 0x7fff_ffff) != 0 && !f32::from_bits(bits).is_nan();
            }
            Loc::Remat(RematConst::F64(bits)) => {
                return (bits & 0x7fff_ffff_ffff_ffff) != 0 && !f64::from_bits(bits).is_nan();
            }
            _ => {}
        }
        let table = self.fp_nz_consts.get_or_insert_with(|| {
            let mut flags = vec![false; self.ir.val_tys.len()];
            for bb in &self.ir.blocks {
                for inst in &bb.insts {
                    if let Some(res) = inst.res {
                        match inst.op {
                            Op::ConstF32(bits)
                                if (bits & 0x7fff_ffff) != 0 && !f32::from_bits(bits).is_nan() =>
                            {
                                flags[res.0 as usize] = true;
                            }
                            Op::ConstF64(bits)
                                if (bits & 0x7fff_ffff_ffff_ffff) != 0
                                    && !f64::from_bits(bits).is_nan() =>
                            {
                                flags[res.0 as usize] = true;
                            }
                            _ => {}
                        }
                    }
                }
            }
            flags
        });
        table.get(v.0 as usize).copied().unwrap_or(false)
    }

    #[inline]
    fn loc(&self, v: Val) -> Loc {
        self.alloc.locs[v.0 as usize]
    }

    #[inline]
    fn ty(&self, v: Val) -> Ty {
        self.ir.val_tys[v.0 as usize]
    }

    #[inline]
    fn is_known_nonnull(&self, v: Val) -> bool {
        let idx = v.0 as usize;
        self.global_nonnull.get(idx).copied().unwrap_or(false)
            || self.known_nonnull.get(idx).copied().unwrap_or(false)
    }

    #[inline]
    fn mark_known_nonnull(&mut self, v: Val) {
        let idx = v.0 as usize;
        if self.global_nonnull.get(idx).copied().unwrap_or(false) {
            return;
        }
        if let Some(slot) = self.known_nonnull.get_mut(idx)
            && !*slot
        {
            *slot = true;
            self.nonnull_trail.push(v.0);
        }
    }

    #[inline]
    fn clear_known_nonnull(&mut self) {
        for idx in self.nonnull_trail.drain(..) {
            self.known_nonnull[idx as usize] = false;
        }
    }

    #[inline]
    fn is_known_young(&self, v: Val) -> bool {
        self.known_young.get(v.0 as usize).copied().unwrap_or(false)
    }

    #[inline]
    fn mark_known_young(&mut self, v: Val) {
        if let Some(slot) = self.known_young.get_mut(v.0 as usize)
            && !*slot
        {
            *slot = true;
            self.young_trail.push(v.0);
        }
    }

    #[inline]
    fn clear_known_young(&mut self) {
        for idx in self.young_trail.drain(..) {
            self.known_young[idx as usize] = false;
        }
    }

    #[inline]
    fn val_needs_write_barrier(&self, v: Val) -> bool {
        if matches!(
            self.loc(v),
            Loc::Remat(RematConst::I32(0) | RematConst::I64(0))
        ) {
            return false;
        }
        !self.val_is_i31.get(v.0 as usize).copied().unwrap_or(false)
    }

    fn gp_read(&mut self, v: Val, scratch: Gp) -> Gp {
        match self.loc(v) {
            Loc::Gp(g) => g,
            Loc::Spill(off) => {
                let is64 = self.ty(v) == Ty::I64;
                if is64
                    && scratch == SCRATCH_GP2
                    && let Some((cv, saved_len)) = self.sgp2_val
                    && cv == v
                    && self.asm.code.len() == saved_len
                {
                    return SCRATCH_GP2;
                }
                if let Some(reg) = self.spill_cache.lookup(v, self.asm.code.len()) {
                    if reg != scratch {
                        self.asm.mov_rr(is64, scratch, reg);
                        self.spill_cache.zero_gap = None;
                        if let Some(si) = SpillRegCache::scratch_idx(scratch) {
                            self.spill_cache.scratch[si] = if self.spill_cache.populate_scratch[si]
                                && (is64 || self.is_upper32_zero(v))
                            {
                                Some(v)
                            } else {
                                None
                            };
                        }
                    }
                    return scratch;
                }
                self.asm.mov_rm(is64, scratch, Mem::base_disp(Gp::Rsp, off));
                self.spill_cache.zero_gap = None;
                if let Some(si) = SpillRegCache::scratch_idx(scratch) {
                    self.spill_cache.scratch[si] = if self.spill_cache.populate_scratch[si]
                        && (is64 || self.is_upper32_zero(v))
                    {
                        Some(v)
                    } else {
                        None
                    };
                }
                scratch
            }
            Loc::Remat(RematConst::I32(c)) => {
                self.asm.mov_ri32(scratch, c as u32);
                self.spill_cache.zero_gap = None;
                self.spill_cache.clobber_scratch(scratch);
                scratch
            }
            Loc::Remat(RematConst::I64(c)) => {
                self.asm.mov_ri64(scratch, c as u64);
                self.spill_cache.zero_gap = None;
                self.spill_cache.clobber_scratch(scratch);
                scratch
            }
            Loc::RematAddr {
                base_reg,
                disp,
                is64,
                ..
            } => {
                self.asm.lea(is64, scratch, Mem::base_disp(base_reg, disp));
                self.spill_cache.zero_gap = None;
                self.spill_cache.clobber_scratch(scratch);
                scratch
            }
            Loc::Xmm(_) | Loc::Remat(_) => unreachable!("expected gp val"),
        }
    }

    /// Reads GP value `v` into a register without modifying `RFLAGS` (safe between `cmp` and `cmovcc`).
    fn gp_read_preserve_flags(&mut self, v: Val, scratch: Gp) -> Gp {
        match self.loc(v) {
            Loc::Gp(g) => g,
            Loc::Spill(off) => {
                let is64 = self.ty(v) == Ty::I64;
                if let Some(reg) = self.spill_cache.lookup(v, self.asm.code.len()) {
                    if reg != scratch {
                        self.asm.mov_rr(is64, scratch, reg);
                        self.spill_cache.zero_gap = None;
                        if let Some(si) = SpillRegCache::scratch_idx(scratch) {
                            self.spill_cache.scratch[si] = if self.spill_cache.populate_scratch[si]
                                && (is64 || self.is_upper32_zero(v))
                            {
                                Some(v)
                            } else {
                                None
                            };
                        }
                    }
                    return scratch;
                }
                self.asm.mov_rm(is64, scratch, Mem::base_disp(Gp::Rsp, off));
                self.spill_cache.zero_gap = None;
                if let Some(si) = SpillRegCache::scratch_idx(scratch) {
                    self.spill_cache.scratch[si] = if self.spill_cache.populate_scratch[si]
                        && (is64 || self.is_upper32_zero(v))
                    {
                        Some(v)
                    } else {
                        None
                    };
                }
                scratch
            }
            Loc::Remat(RematConst::I32(c)) => {
                self.asm.mov_ri32_preserve_flags(scratch, c as u32);
                self.spill_cache.zero_gap = None;
                self.spill_cache.clobber_scratch(scratch);
                scratch
            }
            Loc::Remat(RematConst::I64(c)) => {
                self.asm.mov_ri64_preserve_flags(scratch, c as u64);
                self.spill_cache.zero_gap = None;
                self.spill_cache.clobber_scratch(scratch);
                scratch
            }
            Loc::RematAddr {
                base_reg,
                disp,
                is64,
                ..
            } => {
                self.asm.lea(is64, scratch, Mem::base_disp(base_reg, disp));
                self.spill_cache.zero_gap = None;
                self.spill_cache.clobber_scratch(scratch);
                scratch
            }
            Loc::Xmm(_) | Loc::Remat(_) => unreachable!("expected gp val"),
        }
    }

    fn fp_read(&mut self, v: Val, scratch: Xmm) -> Xmm {
        let ty = self.ty(v);
        match self.loc(v) {
            Loc::Xmm(x) => x,
            Loc::Spill(off) => {
                emit_fp_load(&mut self.asm, scratch, Mem::base_disp(Gp::Rsp, off), ty);
                scratch
            }
            Loc::Remat(RematConst::F32(bits)) => {
                if bits == 0 {
                    self.asm.xorps(scratch, scratch);
                } else {
                    let loff = self.asm.intern_f32(bits);
                    self.asm.movss_rip(scratch, RelocTarget::LocalRodata(loff));
                }
                scratch
            }
            Loc::Remat(RematConst::F64(bits)) => {
                if bits == 0 {
                    self.asm.xorps(scratch, scratch);
                } else {
                    let loff = self.asm.intern_f64(bits);
                    self.asm.movsd_rip(scratch, RelocTarget::LocalRodata(loff));
                }
                scratch
            }
            Loc::Gp(_) | Loc::Remat(_) | Loc::RematAddr { .. } => unreachable!("expected fp val"),
        }
    }

    /// Emits `ucomiss`/`ucomisd lhs_reg, rhs_val`, folding spilled stack slots and RIP-relative
    /// non-zero FP constants directly into the memory operand.
    fn emit_ucomi_rhs(&mut self, is64: bool, lhs_reg: Xmm, rhs_val: Val) {
        match self.loc(rhs_val) {
            Loc::Xmm(rx) => {
                if is64 {
                    self.asm.ucomisd(lhs_reg, rx);
                } else {
                    self.asm.ucomiss(lhs_reg, rx);
                }
            }
            Loc::Spill(off) => {
                let m = Mem::base_disp(Gp::Rsp, off);
                if is64 {
                    self.asm.ucomisd_xm(lhs_reg, m);
                } else {
                    self.asm.ucomiss_xm(lhs_reg, m);
                }
            }
            Loc::Remat(RematConst::F32(bits)) if !is64 && bits != 0 => {
                let loff = self.asm.intern_f32(bits);
                self.asm
                    .xmm_rip_op(None, 0x2e, lhs_reg, RelocTarget::LocalRodata(loff));
            }
            Loc::Remat(RematConst::F64(bits)) if is64 && bits != 0 => {
                let loff = self.asm.intern_f64(bits);
                self.asm
                    .xmm_rip_op(Some(0x66), 0x2e, lhs_reg, RelocTarget::LocalRodata(loff));
            }
            _ => {
                let rx = self.fp_read(rhs_val, SCRATCH_FP2);
                if is64 {
                    self.asm.ucomisd(lhs_reg, rx);
                } else {
                    self.asm.ucomiss(lhs_reg, rx);
                }
            }
        }
    }

    fn gp_write_reg(&self, v: Val) -> Gp {
        match self.loc(v) {
            Loc::Gp(g) => g,
            Loc::Spill(_) => SCRATCH_GP1,
            Loc::Xmm(_) | Loc::Remat(_) | Loc::RematAddr { .. } => unreachable!(),
        }
    }

    fn gp_commit(&mut self, v: Val, reg: Gp) {
        match self.loc(v) {
            Loc::Gp(d) => {
                let is64 = self.ty(v) == Ty::I64;
                if d != reg {
                    self.asm.mov_rr(is64, d, reg);
                    self.spill_cache.zero_gap = None;
                }
            }
            Loc::Spill(off) => {
                let is64 = self.ty(v) == Ty::I64;
                self.asm.mov_mr(is64, Mem::base_disp(Gp::Rsp, off), reg);
                if is64 || self.is_upper32_zero(v) {
                    self.spill_cache.zero_gap = Some((v, reg, self.asm.code.len()));
                    if let Some(si) = SpillRegCache::scratch_idx(reg) {
                        self.spill_cache.scratch[si] = Some(v);
                        self.spill_cache.committed_scratch = Some(si);
                    }
                } else {
                    self.spill_cache.clobber_scratch(reg);
                    self.spill_cache.zero_gap = None;
                }
            }
            Loc::Xmm(_) | Loc::Remat(_) | Loc::RematAddr { .. } => unreachable!(),
        }
    }

    /// Strictly audited whitelist returning `(preserves_sgp1, preserves_sgp2)` for `emit_inst`.
    /// A slot is `true` ONLY if the lowering of `op` NEVER writes that scratch GP register except
    /// through `gp_read` / `gp_read_preserve_flags` (which already maintain `self.spill_cache`).
    fn op_preserves_scratch_gp(
        &self,
        res: Option<Val>,
        op: Op,
        bc_guard_covered: bool,
    ) -> (bool, bool) {
        let res_is_gp = res.is_some_and(|r| matches!(self.loc(r), Loc::Gp(_)));
        let res_is_xmm = res.is_some_and(|r| matches!(self.loc(r), Loc::Xmm(_)));
        let res_is_remat = res.is_some_and(|r| matches!(self.loc(r), Loc::Remat(_)));
        let res_is_remat_addr = res.is_some_and(|r| matches!(self.loc(r), Loc::RematAddr { .. }));
        match op {
            Op::BoundsCheck { .. } if bc_guard_covered => (true, true),
            Op::ConstI32(_) | Op::ConstI64(_) if res_is_gp || res_is_remat => (true, true),
            Op::ConstF32(_) | Op::ConstF64(_) | Op::ConstV128(_) if res_is_xmm || res_is_remat => {
                (true, true)
            }
            Op::Copy(_) if res_is_gp || res_is_xmm => (true, true),
            Op::I32WrapI64(_)
            | Op::I64ExtendI32U(_)
            | Op::I64ExtendI32S(_)
            | Op::I64Extend32S(_)
            | Op::I32Extend8S(_)
            | Op::I32Extend16S(_)
            | Op::I64Extend8S(_)
            | Op::I64Extend16S(_)
            | Op::I32Eqz(_)
            | Op::I64Eqz(_)
            | Op::I32Popcnt(_)
            | Op::I64Popcnt(_)
                if res_is_gp =>
            {
                (true, true)
            }
            Op::I32BinImm(bop, _, imm) | Op::I64BinImm(bop, _, imm) => {
                if res_is_remat_addr {
                    (true, true)
                } else if !res_is_gp {
                    (false, false)
                } else {
                    match bop {
                        IntBinOp::Add
                        | IntBinOp::Sub
                        | IntBinOp::And
                        | IntBinOp::Or
                        | IntBinOp::Xor
                        | IntBinOp::Shl
                        | IntBinOp::ShrS
                        | IntBinOp::ShrU
                        | IntBinOp::Rotl
                        | IntBinOp::Rotr => (true, true),
                        IntBinOp::Mul => {
                            // `emit_mul_imm` uses `SCRATCH_GP2` for `7|31|63|17|33|65` when `d == ar`.
                            (true, !matches!(imm, 7 | 31 | 63 | 17 | 33 | 65))
                        }
                        _ => (false, false),
                    }
                }
            }
            Op::I32Bin(bop, _, _) | Op::I64Bin(bop, _, _) if res_is_gp => match bop {
                IntBinOp::Add | IntBinOp::Mul | IntBinOp::And | IntBinOp::Or | IntBinOp::Xor => {
                    (true, true)
                }
                IntBinOp::Sub => (true, false),
                IntBinOp::Shl | IntBinOp::ShrS | IntBinOp::ShrU if self.isa.has_bmi2 => {
                    (true, true)
                }
                _ => (false, false),
            },
            Op::AddScaled { .. }
            | Op::I32Cmp(..)
            | Op::I32CmpImm(..)
            | Op::I64Cmp(..)
            | Op::I64CmpImm(..)
                if res_is_gp =>
            {
                (true, true)
            }
            Op::CmpSelect { kind, .. }
                if res_is_gp
                    && matches!(
                        kind,
                        CmpBranchKind::I32(_)
                            | CmpBranchKind::I32Imm(..)
                            | CmpBranchKind::I64(_)
                            | CmpBranchKind::I64Imm(..)
                    ) =>
            {
                (true, true)
            }
            Op::Load {
                kind,
                offset,
                checked,
                ..
            } => {
                let guard_ok = self.layout.use_guard_pages
                    && !self.layout.memory64
                    && offset <= u32::MAX as u64;
                let no_bc = !self.layout.spectre_mitigations && (checked || guard_ok);
                let small_off = i32::try_from(offset).is_ok();
                let clean_dst = if kind.ty().is_fp() {
                    res_is_xmm
                        && !matches!(kind, LoadKind::V128Load8Splat | LoadKind::V128Load16Splat)
                } else {
                    res_is_gp
                };
                if no_bc && small_off && clean_dst {
                    (true, true)
                } else {
                    (false, false)
                }
            }
            Op::LoadScaled { kind, .. } => {
                let clean_dst = if kind.ty().is_fp() {
                    res_is_xmm
                        && !matches!(kind, LoadKind::V128Load8Splat | LoadKind::V128Load16Splat)
                } else {
                    res_is_gp
                };
                if clean_dst {
                    (true, true)
                } else {
                    (false, false)
                }
            }
            Op::Store {
                offset, checked, ..
            } => {
                let guard_ok = self.layout.use_guard_pages
                    && !self.layout.memory64
                    && offset <= u32::MAX as u64;
                let no_bc = !self.layout.spectre_mitigations && (checked || guard_ok);
                if no_bc && i32::try_from(offset).is_ok() {
                    (true, true)
                } else {
                    (false, false)
                }
            }
            Op::StoreScaled { .. } => (true, true),
            Op::F32Un(..) | Op::F64Un(..) | Op::F32Bin(..) | Op::F64Bin(..) => (true, true),
            _ => (false, false),
        }
    }

    fn fp_read_low16(&mut self, v: Val, scratch: Xmm) -> Xmm {
        let r = self.fp_read(v, scratch);
        if r.id() >= 16 {
            self.asm.movaps_rr(scratch, r);
            scratch
        } else {
            r
        }
    }

    fn fp_write_low16(&self, v: Val) -> Xmm {
        match self.loc(v) {
            Loc::Xmm(x) if x.id() < 16 => x,
            Loc::Xmm(_) | Loc::Spill(_) => SCRATCH_FP1,
            Loc::Gp(_) | Loc::Remat(_) | Loc::RematAddr { .. } => unreachable!(),
        }
    }

    fn fp_write_reg(&self, v: Val) -> Xmm {
        match self.loc(v) {
            Loc::Xmm(x) => x,
            Loc::Spill(_) => SCRATCH_FP1,
            Loc::Gp(_) | Loc::Remat(_) | Loc::RematAddr { .. } => unreachable!(),
        }
    }

    fn fp_commit(&mut self, v: Val, reg: Xmm) {
        let ty = self.ty(v);
        match self.loc(v) {
            Loc::Xmm(d) => self.asm.movaps_rr(d, reg),
            Loc::Spill(off) => emit_fp_store(&mut self.asm, Mem::base_disp(Gp::Rsp, off), reg, ty),
            Loc::Gp(_) | Loc::Remat(_) | Loc::RematAddr { .. } => unreachable!(),
        }
    }

    fn trap_oob_lbl(&mut self) -> Label {
        *self.trap_oob.get_or_insert_with(|| self.asm.new_label())
    }
    fn trap_table_oob_lbl(&mut self) -> Label {
        *self
            .trap_table_oob
            .get_or_insert_with(|| self.asm.new_label())
    }
    fn trap_ci_lbl(&mut self) -> Label {
        *self.trap_ci.get_or_insert_with(|| self.asm.new_label())
    }
    fn trap_div0_lbl(&mut self) -> Label {
        *self.trap_div0.get_or_insert_with(|| self.asm.new_label())
    }
    fn trap_int_ovf_lbl(&mut self) -> Label {
        *self
            .trap_int_ovf
            .get_or_insert_with(|| self.asm.new_label())
    }
    fn trap_unreach_lbl(&mut self) -> Label {
        *self
            .trap_unreach
            .get_or_insert_with(|| self.asm.new_label())
    }
    fn trap_label(&mut self, code: u8) -> Label {
        match code {
            TRAP_OOB => self.trap_oob_lbl(),
            TRAP_TABLE_OOB => self.trap_table_oob_lbl(),
            TRAP_INDIRECT_CALL => self.trap_ci_lbl(),
            TRAP_DIV_ZERO => self.trap_div0_lbl(),
            TRAP_INT_OVERFLOW => self.trap_int_ovf_lbl(),
            TRAP_UNREACHABLE => self.trap_unreach_lbl(),
            TRAP_ALLOC_FAILED => self.trap_alloc_lbl(),
            TRAP_UNALIGNED_ATOMIC => self.trap_unaligned_lbl(),
            _ => {
                if let Some(&(label, _)) = self.extra_traps.iter().find(|&&(_, c)| c == code) {
                    return label;
                }
                let label = self.asm.new_label();
                self.extra_traps.push((label, code));
                label
            }
        }
    }

    fn trap_prop_lbl(&mut self) -> Label {
        *self.trap_prop.get_or_insert_with(|| self.asm.new_label())
    }
    fn epilogue_trap_lbl(&mut self) -> Label {
        *self
            .epilogue_trap
            .get_or_insert_with(|| self.asm.new_label())
    }

    fn emit_epilogue_teardown(&mut self) {
        for (i, &x) in self.alloc.used_callee_xmm.iter().enumerate() {
            self.asm.movdqu_xm(
                x,
                Mem::base_disp(Gp::Rsp, self.alloc.saved_xmm_base + (i as i32) * 16),
            );
        }
        if self.alloc.frame_size > 0 {
            self.asm.add_ri(true, Gp::Rsp, self.alloc.frame_size);
        }
        for &g in self.alloc.used_callee_gp.iter().rev() {
            self.asm.pop(g);
        }
    }

    fn emit_epilogue_body(&mut self) {
        self.emit_epilogue_teardown();
        self.asm.ret();
    }

    fn emit_speculation_barrier(&mut self) {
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
    fn emit_bounds_check_for_access(
        &mut self,
        addr: Gp,
        offset: u64,
        access_bytes: u64,
    ) -> (Gp, u64) {
        if !self.layout.spectre_mitigations {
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

    /// Checks bounds for an extra-memory (`mem >= 1`) access and computes the effective host pointer
    /// into `SCRATCH_GP1`, using branchless SLH clamping when `spectre_mitigations` is enabled and
    /// `mem_min_bytes >= access_bytes`.
    fn emit_extra_mem_ptr(&mut self, mem: u32, addr: Val, offset: u64, access_bytes: u64) {
        let is64 = self.layout.mem_is64(mem);
        let ar = self.gp_read(addr, SCRATCH_GP2);
        if is64 {
            if ar != SCRATCH_GP2 {
                self.asm.mov_rr(true, SCRATCH_GP2, ar);
            }
        } else {
            self.asm.mov_rr(false, SCRATCH_GP2, ar);
        }
        let oob = self.trap_oob_lbl();
        if self.layout.is_store {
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
            self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
            return;
        }
        let desc_off = self.layout.mem_desc_off(mem);
        if self.layout.spectre_mitigations
            && access_bytes >= 1
            && self.layout.mem_min_bytes_idx(mem) >= access_bytes
        {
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
            self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
            return;
        }
        let end_off = offset.saturating_add(access_bytes);
        self.asm.mov_rr(true, SCRATCH_GP1, SCRATCH_GP2);
        if let Ok(imm) = i32::try_from(end_off) {
            self.asm.add_ri(true, SCRATCH_GP1, imm);
        } else {
            self.asm.mov_ri64(SCRATCH_GP1, end_off);
            self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
        }
        if is64 || end_off > u32::MAX as u64 {
            self.asm.jcc(Cond::B, oob);
        }
        self.asm
            .cmp_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, desc_off + 8));
        self.asm.jcc(Cond::A, oob);
        self.emit_speculation_barrier();
        self.asm
            .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, desc_off));
        self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
        if offset != 0 {
            if let Ok(imm) = i32::try_from(offset) {
                self.asm.add_ri(true, SCRATCH_GP1, imm);
            } else {
                self.asm.mov_ri64(SCRATCH_GP2, offset);
                self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
            }
        }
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

    fn mem_addr(&mut self, addr: Gp, offset: u64) -> Mem {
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

    fn emit_edge_moves(&mut self, target_bb: u32, args: ValRange) {
        self.spill_cache.clear();
        if self.aliased_trap[target_bb as usize] {
            return;
        }
        let params = &self.ir.blocks[target_bb as usize].params;
        let arg_vals = self.ir.pool_slice(args);
        debug_assert_eq!(params.len(), arg_vals.len());
        if params.is_empty() {
            return;
        }
        let mut moves = Vec::with_capacity(params.len());
        for (&p, &a) in params.iter().zip(arg_vals) {
            moves.push((
                MoveLoc::from(self.loc(p)),
                MoveLoc::from(self.loc(a)),
                self.ty(p),
            ));
        }
        emit_parallel_moves(&mut self.asm, &moves);
    }

    fn edge_has_moves(&self, target_bb: u32, args: ValRange) -> bool {
        if args.len == 0 || self.aliased_trap[target_bb as usize] {
            return false;
        }
        let params = &self.ir.blocks[target_bb as usize].params;
        let arg_vals = self.ir.pool_slice(args);
        params
            .iter()
            .zip(arg_vals)
            .any(|(&p, &a)| self.loc(p) != self.loc(a))
    }

    /// Returns `true` if the parallel moves on edge `then_bb(then_args)` can safely execute
    /// BETWEEN `cmp`/`test` and `jcc then_bb` without clobbering `RFLAGS` or any register
    /// read along the fallthrough `else_bb(else_args)` path.
    ///
    /// Eliminates the unconditional backedge `jmp` in rotated loops whose induction variable
    /// overlaps its incremented value (`cmp; mov; jb hdr` instead of `cmp; jae exit; mov; jmp hdr`).
    fn can_hoist_flag_preserving_moves(
        &self,
        then_bb: u32,
        then_args: ValRange,
        else_bb: u32,
        else_args: ValRange,
    ) -> bool {
        if then_bb == else_bb || then_args.len == 0 {
            return false;
        }
        let params = &self.ir.blocks[then_bb as usize].params;
        let arg_vals = self.ir.pool_slice(then_args);
        let mut dst_gp = 0u16;
        let mut dst_xmm = 0u32;
        let mut any_move = false;
        for (&p, &a) in params.iter().zip(arg_vals) {
            let dl = self.loc(p);
            let sl = self.loc(a);
            if dl == sl {
                continue;
            }
            any_move = true;
            // Disallow Remat sources (`mov_ri32(_, 0)` emits flag-clobbering `xor`) and Stack dests
            // (we track register-only live-in masks on `else_bb`). Pure GP/XMM moves & loads
            // (`mov`, `movaps`, `movss`, `movsd`, `movdqu`) never touch `RFLAGS`.
            if matches!(sl, Loc::Remat(_) | Loc::RematAddr { .. }) {
                return false;
            }
            match dl {
                Loc::Gp(g) => dst_gp |= 1u16 << g.id(),
                Loc::Xmm(x) => dst_xmm |= 1u32 << x.id(),
                Loc::Spill(_) | Loc::Remat(_) | Loc::RematAddr { .. } => return false,
            }
        }
        if !any_move {
            return false;
        }
        let mut else_live_gp = self.alloc.block_live_in_gp[else_bb as usize];
        let mut else_live_xmm = self.alloc.block_live_in_xmm[else_bb as usize];
        for &ea in self.ir.pool_slice(else_args) {
            match self.loc(ea) {
                Loc::Gp(g) => else_live_gp |= 1u16 << g.id(),
                Loc::Xmm(x) => else_live_xmm |= 1u32 << x.id(),
                Loc::RematAddr { base_reg, .. } => else_live_gp |= 1u16 << base_reg.id(),
                Loc::Spill(_) | Loc::Remat(_) => {}
            }
        }
        (dst_gp & else_live_gp) == 0 && (dst_xmm & else_live_xmm) == 0
    }

    /// Returns `true` when `then_args` moves (already verified safe by `can_hoist_flag_preserving_moves`)
    /// do not overwrite any GP register read by `cmp_vals`, so we can emit the edge moves *before*
    /// `cmp`/`test` and keep `cmp/test + jcc` immediately adjacent for x86 macro-fusion.
    fn can_hoist_moves_before_cmp(
        &self,
        then_bb: u32,
        then_args: ValRange,
        cmp_vals: &[Val],
    ) -> bool {
        let params = &self.ir.blocks[then_bb as usize].params;
        let arg_vals = self.ir.pool_slice(then_args);
        let mut dst_gp = 0u16;
        for (&p, &a) in params.iter().zip(arg_vals) {
            let dl = self.loc(p);
            if dl == self.loc(a) {
                continue;
            }
            if let Loc::Gp(g) = dl {
                dst_gp |= 1u16 << g.id();
            }
        }
        if dst_gp == 0 {
            return true;
        }
        for &v in cmp_vals {
            match self.loc(v) {
                Loc::Gp(g) if (dst_gp & (1u16 << g.id())) != 0 => return false,
                Loc::RematAddr { base_reg, .. } if (dst_gp & (1u16 << base_reg.id())) != 0 => {
                    return false;
                }
                _ => {}
            }
        }
        true
    }

    fn edge_target_label(&mut self, target_bb: u32, args: ValRange) -> Label {
        if !self.edge_has_moves(target_bb, args) {
            self.bb_labels[target_bb as usize]
        } else {
            let key = (target_bb, args.start, args.len);
            if let Some(&lbl) = self.edge_tramp_cache.get(&key) {
                return lbl;
            }
            let lbl = self.asm.new_label();
            self.edge_tramps.push((lbl, target_bb, args));
            self.edge_tramp_cache.insert(key, lbl);
            lbl
        }
    }

    fn trap_alloc_lbl(&mut self) -> Label {
        *self.trap_alloc.get_or_insert_with(|| self.asm.new_label())
    }

    fn trap_unaligned_lbl(&mut self) -> Label {
        *self
            .trap_unaligned
            .get_or_insert_with(|| self.asm.new_label())
    }

    fn trap_interrupt_lbl(&mut self) -> Label {
        *self
            .trap_interrupt
            .get_or_insert_with(|| self.asm.new_label())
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

    #[inline]
    fn frame_caller_ret_off(&self) -> u32 {
        (self.alloc.frame_size as u32) + (self.alloc.used_callee_gp.len() as u32) * 8
    }

    #[inline]
    const fn callee_gp_bit(g: Gp) -> Option<u8> {
        match g {
            Gp::Rbx => Some(1 << 0),
            Gp::Rbp => Some(1 << 1),
            Gp::R12 => Some(1 << 2),
            Gp::R13 => Some(1 << 3),
            Gp::R14 => Some(1 << 4),
            _ => None,
        }
    }

    #[inline]
    fn pushed_callee_mask(&self) -> u8 {
        if !self.layout.is_store {
            return 0;
        }
        let mut mask = 0u8;
        for &g in &self.alloc.used_callee_gp {
            if let Some(bit) = Self::callee_gp_bit(g) {
                mask |= bit;
            }
        }
        mask
    }

    /// Records a machine-code GC safepoint at the current `asm.pos()` (the return address
    /// immediately following a `call` instruction) for `(self.cur_bb, inst_idx)`.
    fn record_gc_safepoint(&mut self, inst_idx: u32) -> Result<(), String> {
        if !self.ir.uses_gc {
            return Ok(());
        }
        let plan = self
            .alloc
            .safepoint_for(self.cur_bb, inst_idx)
            .ok_or_else(|| {
                format!(
                    "x64: missing SafepointPlan for fn {} bb{} inst {inst_idx}",
                    self.ir.func_index, self.cur_bb
                )
            })?;
        let mut live_callee_mask = 0u8;
        if self.layout.is_store {
            for &g in plan.gc_regs.iter().chain(plan.ext_regs.iter()) {
                let bit = Self::callee_gp_bit(g).ok_or_else(|| {
                    format!(
                        "x64: non-callee-saved GC reg {g:?} at call safepoint fn {} bb{} inst {inst_idx}",
                        self.ir.func_index, self.cur_bb
                    )
                })?;
                live_callee_mask |= bit;
            }
        } else if !plan.gc_regs.is_empty() || !plan.ext_regs.is_empty() {
            return Err(format!(
                "x64: unexpected live GC regs at call safepoint fn {} bb{} inst {inst_idx}",
                self.ir.func_index, self.cur_bb
            ));
        }
        let pushed_callee_mask = self.pushed_callee_mask();
        self.asm.record_safepoint_with_callee_masks(
            self.frame_caller_ret_off(),
            plan.gc_slots.clone(),
            plan.ext_slots.clone(),
            live_callee_mask,
            pushed_callee_mask,
        );
        Ok(())
    }

    /// Emits the generational GC card-marking write barrier for `StoreCdylib` when storing a
    /// traced reference (`GcRef`/`ExternRef`) into a GC struct or array.
    ///
    /// Fast path (Young target `obj >= nursery_base`): 3 instructions, zero memory writes.
    /// Slow path (Old target `< nursery_base` receiving a Young/extern ref): marks 512-byte card
    /// `card_table[(obj - arena_base) >> 9] = 1` through a leaf helper. Only `SCRATCH_GP1` is clobbered.
    fn emit_store_gc_write_barrier(&mut self, obj_reg: Gp, val_reg: Option<Gp>, check_null: bool) {
        if !self.layout.is_store {
            return;
        }
        debug_assert_ne!(obj_reg, SCRATCH_GP1);
        let lbl_done = self.asm.new_label();
        if check_null {
            self.asm.test_rr(true, obj_reg, obj_reg);
            self.asm.jcc(Cond::E, lbl_done);
        }
        self.asm
            .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
        self.asm.cmp_rm(
            true,
            obj_reg,
            Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_TO_CAP),
        );
        self.asm.jcc(Cond::Ae, lbl_done);
        if let Some(vr) = val_reg
            && vr != SCRATCH_GP1
        {
            self.asm
                .cmp_rm(true, vr, Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_TO_CAP));
            self.asm.jcc(Cond::B, lbl_done);
        }
        self.asm.mov_rr(true, SCRATCH_GP1, obj_reg);
        self.asm
            .call_reloc(RelocTarget::Helper(super::store_rt::HELPER_MARK_CARD));
        self.asm.bind(lbl_done);
    }

    /// Writes the 32-bit (or zero-extended 64-bit for structs) GC object header word to `[obj_reg + 0]`.
    /// Clobbers ONLY `SCRATCH_GP1 (R11)`.
    fn emit_write_gc_header(
        &mut self,
        obj_reg: Gp,
        gt: &super::module::GcCanonType,
        is_struct_64: bool,
    ) {
        if self.layout.is_store {
            let hdr_off = ((self.module.gc_canon_types.len() + gt.canon_id as usize) as i32) * 4;
            self.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(Gp::R15, OFF_STORE_CANON_MAP),
            );
            self.asm
                .mov_rm(false, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP1, hdr_off));
            self.asm
                .mov_mr(is_struct_64, Mem::base_disp(obj_reg, 0), SCRATCH_GP1);
        } else if is_struct_64 {
            self.asm.mov_ri64(SCRATCH_GP1, u64::from(gt.header_word()));
            self.asm
                .mov_mr(true, Mem::base_disp(obj_reg, 0), SCRATCH_GP1);
        } else {
            self.asm
                .mov_mi32(false, Mem::base_disp(obj_reg, 0), gt.header_word() as i32);
        }
    }

    /// Bump-pointer allocation of a fixed `size_bytes` (multiple of 8, `>= 8`) GC object
    /// with a cold out-of-line preserve-all `HELPER_GC_COLLECT` safepoint.
    /// Returns the new object pointer in `SCRATCH_GP2 (R10)` while preserving all allocatable GP/XMM regs.
    fn emit_gc_alloc_fixed(&mut self, size_bytes: u32) -> Result<(), String> {
        let action = std::mem::replace(&mut self.cur_gc_alloc_action, GcAllocBatchAction::Normal);
        let gc_off = self
            .layout
            .gc
            .as_ref()
            .ok_or("x64: GC alloc without GcCtxLayout")?
            .gc_state_off;
        if let GcAllocBatchAction::PreReserved {
            tail_offset,
            anchor,
        } = action
        {
            // Guaranteed sufficient contiguous nursery space already committed by the
            // leading folded `ReserveAndAlloc`; no GC can trigger here, so `known_young`
            // remains valid and zero bump-pointer stores are needed.
            if let Some((anchor_reg, delta)) = anchor {
                let delta_i32 = i32::try_from(delta)
                    .map_err(|_| "x64: folded GC alloc anchor delta exceeds i32")?;
                self.asm
                    .lea(true, SCRATCH_GP2, Mem::base_disp(anchor_reg, delta_i32));
                return Ok(());
            }
            let tail_i32 = i32::try_from(tail_offset)
                .map_err(|_| "x64: folded GC alloc tail offset exceeds i32")?;
            if self.layout.is_store {
                self.asm
                    .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                self.asm.mov_rm(
                    true,
                    SCRATCH_GP2,
                    Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_PTR),
                );
            } else {
                self.asm.mov_rm(
                    true,
                    SCRATCH_GP2,
                    Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_ALLOC_PTR),
                );
            }
            self.asm.sub_ri(true, SCRATCH_GP2, tail_i32);
            return Ok(());
        }
        let reserve_bytes = match action {
            GcAllocBatchAction::ReserveAndAlloc(total) if total > size_bytes => total,
            _ => size_bytes,
        };
        self.clear_known_young();
        if self.outline_fixed_alloc && action == GcAllocBatchAction::Normal {
            let plan = self
                .alloc
                .safepoint_for(self.cur_bb, self.cur_inst)
                .ok_or("x64: missing safepoint for outlined fixed allocation")?;
            let label = *self
                .bump_helpers
                .entry(store_gc_key(plan))
                .or_insert_with(|| self.asm.new_label());
            self.asm.mov_ri32(SCRATCH_GP2, size_bytes);
            self.asm.call_label(label);
            return Ok(());
        }
        let slow_lbl = self.asm.new_label();
        let ret_lbl = self.asm.new_label();
        let _ = self.trap_alloc_lbl();
        if self.layout.is_store {
            let res_i32 = i32::try_from(reserve_bytes)
                .map_err(|_| "x64: StoreCdylib fixed GC alloc size exceeds i32")?;
            self.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
            self.asm.mov_rm(
                true,
                SCRATCH_GP2,
                Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_PTR),
            );
            self.asm.add_ri(true, SCRATCH_GP2, res_i32);
            self.asm.cmp_rm(
                true,
                SCRATCH_GP2,
                Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_LIMIT),
            );
            self.asm.jcc(Cond::A, slow_lbl);
            self.asm.bind(ret_lbl);
            self.asm.mov_mr(
                true,
                Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_PTR),
                SCRATCH_GP2,
            );
            self.asm.sub_ri(true, SCRATCH_GP2, res_i32);
            self.gc_alloc_stubs.push(ColdGcAllocStub {
                slow_lbl,
                ret_lbl,
                bb: self.cur_bb,
                inst: self.cur_inst,
                kind: ColdGcAllocKind::FixedStore(res_i32),
            });
            return Ok(());
        }
        self.asm.mov_rm(
            true,
            SCRATCH_GP2,
            Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_ALLOC_PTR),
        );
        if let Ok(res_i32) = i32::try_from(reserve_bytes) {
            self.asm
                .lea(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP2, res_i32));
        } else {
            self.asm.mov_ri64(SCRATCH_GP1, u64::from(reserve_bytes));
            self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
        }
        self.asm.cmp_rm(
            true,
            SCRATCH_GP1,
            Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_ALLOC_LIMIT),
        );
        self.asm.jcc(Cond::A, slow_lbl);
        self.asm.bind(ret_lbl);
        self.asm.mov_mr(
            true,
            Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_ALLOC_PTR),
            SCRATCH_GP1,
        );
        self.gc_alloc_stubs.push(ColdGcAllocStub {
            slow_lbl,
            ret_lbl,
            bb: self.cur_bb,
            inst: self.cur_inst,
            kind: ColdGcAllocKind::FixedStandalone(reserve_bytes),
        });
        Ok(())
    }

    /// Inline bump-pointer allocation of a dynamic-length GC array (`align8(8 + len * elem_sz)`)
    /// with a cold preserve-all collection safepoint. Returns the old bump pointer
    /// in reserved Xmm14 after collection. This keeps it out of the GP argument
    /// shuffle (including cycles) and leaves all allocatable registers intact.
    fn emit_gc_alloc_array_dyn(&mut self, len_val: Val, elem_sz: u32) -> Result<(), String> {
        if self.outline_fixed_alloc
            && let Some(size) = constant_array_bytes(self.loc(len_val), elem_sz)
        {
            // The outlined bump helper also leaves the object pointer in Xmm14,
            // as required across the array fill argument shuffle.
            return self.emit_gc_alloc_fixed(size);
        }
        self.clear_known_young();
        let gc_off = self
            .layout
            .gc
            .as_ref()
            .ok_or("x64: GC array alloc without GcCtxLayout")?
            .gc_state_off;
        let slow_lbl = self.asm.new_label();
        let ret_lbl = self.asm.new_label();
        let trap_alloc = self.trap_alloc_lbl();
        let lr = self.gp_read(len_val, SCRATCH_GP1);
        // R10 = align8(8 + (len as u64) * elem_sz)
        self.asm.mov_rr(false, SCRATCH_GP2, lr); // zero-ext u32 -> u64
        if elem_sz > 1 {
            if elem_sz.is_power_of_two() {
                self.asm
                    .shl_imm(true, SCRATCH_GP2, elem_sz.trailing_zeros() as u8);
            } else {
                self.asm.mov_ri64(SCRATCH_GP1, u64::from(elem_sz));
                self.asm.imul_rr(true, SCRATCH_GP2, SCRATCH_GP1);
            }
        }
        self.asm.add_ri(true, SCRATCH_GP2, 15);
        self.asm.and_ri(true, SCRATCH_GP2, -8);

        if self.layout.is_store {
            self.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
            let cursor = Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_PTR);
            self.asm.add_rm(true, SCRATCH_GP2, cursor);
            self.asm.jcc(Cond::B, trap_alloc);
            self.asm.cmp_rm(
                true,
                SCRATCH_GP2,
                Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_LIMIT),
            );
            self.asm.jcc(Cond::A, slow_lbl);
            self.asm.bind(ret_lbl);
            self.asm.movsd_xm(SCRATCH_FP2, cursor);
            self.asm.mov_mr(true, cursor, SCRATCH_GP2);
            self.gc_alloc_stubs.push(ColdGcAllocStub {
                slow_lbl,
                ret_lbl,
                bb: self.cur_bb,
                inst: self.cur_inst,
                kind: ColdGcAllocKind::DynStore,
            });
            return Ok(());
        }

        self.asm.mov_rm(
            true,
            SCRATCH_GP1,
            Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_ALLOC_PTR),
        );
        self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
        self.asm.jcc(Cond::B, trap_alloc); // u64 wrap guard
        self.asm.cmp_rm(
            true,
            SCRATCH_GP1,
            Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_ALLOC_LIMIT),
        );
        self.asm.jcc(Cond::A, slow_lbl);
        self.asm.bind(ret_lbl);
        self.gc_alloc_stubs.push(ColdGcAllocStub {
            slow_lbl,
            ret_lbl,
            bb: self.cur_bb,
            inst: self.cur_inst,
            kind: ColdGcAllocKind::DynStandalone,
        });
        let cursor = Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_ALLOC_PTR);
        self.asm.movsd_xm(SCRATCH_FP2, cursor);
        self.asm.mov_mr(true, cursor, SCRATCH_GP1);
        Ok(())
    }

    /// Emits O(1) type-check logic testing whether the non-null value in `val_reg` (which may be
    /// `SCRATCH_GP2` or an allocatable GP register) matches `target`, jumping to `lbl_false` on
    /// mismatch and falling through on match. Uses ONLY `SCRATCH_GP1` and `SCRATCH_GP2` (clobbers
    /// `val_reg` only if `val_reg == SCRATCH_GP2`).
    fn emit_gc_nonnull_matches_target(
        &mut self,
        val_reg: Gp,
        target: GcHeapTarget,
        lbl_false: Label,
    ) -> Result<(), String> {
        let gc = self
            .layout
            .gc
            .as_ref()
            .ok_or("x64: GC type test without GcCtxLayout")?;
        match target {
            GcHeapTarget::Any | GcHeapTarget::Extern | GcHeapTarget::Func | GcHeapTarget::Exn => {
                // Non-null values in the same hierarchy always match the top type.
            }
            GcHeapTarget::None
            | GcHeapTarget::NoFunc
            | GcHeapTarget::NoExtern
            | GcHeapTarget::NoExn => {
                self.asm.jmp(lbl_false);
            }
            GcHeapTarget::I31 => {
                self.asm.test_ri(false, val_reg, 1);
                self.asm.jcc(Cond::E, lbl_false);
            }
            GcHeapTarget::Eq => {
                // Match iff i31 (`bit0 == 1`) OR heap object with `kind != InternalExternBox (4)`.
                let lbl_match = self.asm.new_label();
                self.asm.test_ri(false, val_reg, 1);
                self.asm.jcc(Cond::Ne, lbl_match);
                self.asm.mov_rm(false, SCRATCH_GP1, Mem::base(val_reg));
                self.asm.and_ri(false, SCRATCH_GP1, 6);
                self.asm
                    .cmp_ri(false, SCRATCH_GP1, GC_HDR_KIND_INTERNAL_EXTERN as i32);
                self.asm.jcc(Cond::E, lbl_false);
                self.asm.bind(lbl_match);
            }
            GcHeapTarget::Struct => {
                self.asm.test_ri(false, val_reg, 1);
                self.asm.jcc(Cond::Ne, lbl_false);
                self.asm.mov_rm(false, SCRATCH_GP1, Mem::base(val_reg));
                self.asm.and_ri(false, SCRATCH_GP1, 6);
                self.asm
                    .cmp_ri(false, SCRATCH_GP1, GC_HDR_KIND_STRUCT as i32);
                self.asm.jcc(Cond::Ne, lbl_false);
            }
            GcHeapTarget::Array => {
                self.asm.test_ri(false, val_reg, 1);
                self.asm.jcc(Cond::Ne, lbl_false);
                self.asm.mov_rm(false, SCRATCH_GP1, Mem::base(val_reg));
                self.asm.and_ri(false, SCRATCH_GP1, 6);
                self.asm
                    .cmp_ri(false, SCRATCH_GP1, GC_HDR_KIND_ARRAY as i32);
                self.asm.jcc(Cond::Ne, lbl_false);
            }
            GcHeapTarget::Concrete { canon_id, is_func } => {
                let gt = &self.module.gc_canon_types[canon_id as usize];
                if is_func {
                    if self.layout.is_store {
                        // Non-null `funcref` is `*const StoreFuncRef`; `+16` is global `canon_type_id: u32`.
                        self.asm
                            .mov_rm(false, SCRATCH_GP2, Mem::base_disp(val_reg, 16));
                        if gt.is_final {
                            self.asm.mov_rm(
                                true,
                                SCRATCH_GP1,
                                Mem::base_disp(Gp::R15, OFF_STORE_CANON_MAP),
                            );
                            self.asm.cmp_rm(
                                false,
                                SCRATCH_GP2,
                                Mem::base_disp(SCRATCH_GP1, (gt.canon_id as i32) * 4),
                            );
                            self.asm.jcc(Cond::Ne, lbl_false);
                        } else {
                            self.emit_gc_canon_subtype_check(
                                gc.type_desc_ro_off,
                                gt.canon_id,
                                gt.depth,
                                lbl_false,
                            );
                        }
                    } else {
                        // Non-null `funcref` = `func_idx + 1`.
                        if val_reg != SCRATCH_GP2 {
                            self.asm.mov_rr(true, SCRATCH_GP2, val_reg);
                        }
                        self.asm.sub_ri(true, SCRATCH_GP2, 1);
                        self.asm
                            .lea_rip(SCRATCH_GP1, RelocTarget::Rodata(gc.func_canon_ro_off));
                        self.asm.mov_rm(
                            false,
                            SCRATCH_GP2,
                            Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 4, 0),
                        );
                        if gt.is_final {
                            self.asm.cmp_ri(false, SCRATCH_GP2, gt.canon_id as i32);
                            self.asm.jcc(Cond::Ne, lbl_false);
                        } else {
                            self.emit_gc_canon_subtype_check(
                                gc.type_desc_ro_off,
                                gt.canon_id,
                                gt.depth,
                                lbl_false,
                            );
                        }
                    }
                } else {
                    let expected_kind = match gt.composite {
                        GcCompositeInfo::Struct { .. } => GC_HDR_KIND_STRUCT,
                        GcCompositeInfo::Array { .. } => GC_HDR_KIND_ARRAY,
                        GcCompositeInfo::Func => unreachable!(),
                    };
                    self.asm.test_ri(false, val_reg, 1);
                    self.asm.jcc(Cond::Ne, lbl_false);
                    self.asm.mov_rm(false, SCRATCH_GP2, Mem::base(val_reg));
                    if gt.is_final {
                        if self.layout.is_store {
                            let hdr_off = ((self.module.gc_canon_types.len() + gt.canon_id as usize)
                                as i32)
                                * 4;
                            self.asm.mov_rm(
                                true,
                                SCRATCH_GP1,
                                Mem::base_disp(Gp::R15, OFF_STORE_CANON_MAP),
                            );
                            self.asm.cmp_rm(
                                false,
                                SCRATCH_GP2,
                                Mem::base_disp(SCRATCH_GP1, hdr_off),
                            );
                            self.asm.jcc(Cond::Ne, lbl_false);
                        } else {
                            self.asm.cmp_ri(false, SCRATCH_GP2, gt.header_word() as i32);
                            self.asm.jcc(Cond::Ne, lbl_false);
                        }
                    } else {
                        // Verify kind bits match (rejects `InternalExternBox` whose `canon_id` is 0!).
                        self.asm.mov_rr(false, SCRATCH_GP1, SCRATCH_GP2);
                        self.asm.and_ri(false, SCRATCH_GP1, 6);
                        self.asm.cmp_ri(false, SCRATCH_GP1, expected_kind as i32);
                        self.asm.jcc(Cond::Ne, lbl_false);
                        self.asm.shr_imm(false, SCRATCH_GP2, 3);
                        self.emit_gc_canon_subtype_check(
                            gc.type_desc_ro_off,
                            gt.canon_id,
                            gt.depth,
                            lbl_false,
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// Checks whether `actual_cid` (in `SCRATCH_GP2`, zero-extended) is a subtype of
    /// `(target_canon_id, target_depth)` using O(1) Cohen display / overflow table lookup.
    /// Clobbers `SCRATCH_GP1` and `SCRATCH_GP2`; jumps to `lbl_false` on mismatch.
    fn emit_gc_canon_subtype_check(
        &mut self,
        type_desc_ro_off: u32,
        target_canon_id: u32,
        target_depth: u32,
        lbl_false: Label,
    ) {
        self.asm.shl_imm(true, SCRATCH_GP2, 6); // actual_cid * 64
        if self.layout.is_store {
            self.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
            self.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(SCRATCH_GP1, STORE_OFF_TYPE_DESCS_PTR),
            );
            if (target_depth as usize) < GC_DISPLAY_LEN {
                let disp_off = 16 + (target_depth as i32) * 4;
                self.asm.mov_rm(
                    false,
                    SCRATCH_GP2,
                    Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 1, disp_off),
                );
            } else {
                self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1); // &StoreTypeDesc[actual_cid]
                self.asm
                    .mov_rm(false, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP2, 8)); // actual_depth
                self.asm.cmp_ri(false, SCRATCH_GP1, target_depth as i32);
                self.asm.jcc(Cond::B, lbl_false);
                self.asm
                    .mov_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP2, 56)); // supertypes_all_ptr
                self.asm.mov_rm(
                    false,
                    SCRATCH_GP2,
                    Mem::base_disp(SCRATCH_GP2, (target_depth as i32) * 4),
                );
            }
            self.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(Gp::R15, OFF_STORE_CANON_MAP),
            );
            self.asm.cmp_rm(
                false,
                SCRATCH_GP2,
                Mem::base_disp(SCRATCH_GP1, (target_canon_id as i32) * 4),
            );
            self.asm.jcc(Cond::Ne, lbl_false);
            return;
        }
        self.asm
            .lea_rip(SCRATCH_GP1, RelocTarget::Rodata(type_desc_ro_off));
        if (target_depth as usize) < GC_DISPLAY_LEN {
            let disp_off = 24 + (target_depth as i32) * 4;
            self.asm.mov_rm(
                false,
                SCRATCH_GP2,
                Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 1, disp_off),
            );
            self.asm.cmp_ri(false, SCRATCH_GP2, target_canon_id as i32);
            self.asm.jcc(Cond::Ne, lbl_false);
        } else {
            self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1); // &TypeDesc[actual_cid]
            self.asm
                .mov_rm(false, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP2, 20)); // actual_depth
            self.asm.cmp_ri(false, SCRATCH_GP1, target_depth as i32);
            self.asm.jcc(Cond::B, lbl_false);
            self.asm
                .movsxd_rm(SCRATCH_GP2, Mem::base_disp(SCRATCH_GP2, 16)); // super_overflow_rel
            self.asm
                .lea_rip(SCRATCH_GP1, RelocTarget::Rodata(type_desc_ro_off));
            self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1); // &supertypes_all[0]
            self.asm.mov_rm(
                false,
                SCRATCH_GP1,
                Mem::base_disp(SCRATCH_GP2, (target_depth as i32) * 4),
            );
            self.asm.cmp_ri(false, SCRATCH_GP1, target_canon_id as i32);
            self.asm.jcc(Cond::Ne, lbl_false);
        }
    }

    /// Publishes caller's overflow return buffer pointer (`reg`, must be `SCRATCH_GP1`).
    /// Clobbers `SCRATCH_GP2` when `self.layout.is_store`.
    fn emit_publish_ret_spill(&mut self, reg: Gp) {
        if self.layout.is_store {
            self.asm
                .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
            self.asm.mov_mr(
                true,
                Mem::base_disp(SCRATCH_GP2, STORE_OFF_RET_SPILL_PTR),
                reg,
            );
        } else {
            self.asm
                .mov_mr(true, Mem::base_disp(Gp::R15, OFF_RET_SPILL_PTR), reg);
        }
    }

    /// Normal callees read overflow arguments from their caller's native frame.
    /// Tail callees consume a Store-owned buffer before the next safepoint or call.
    fn emit_store_overflow_args(&mut self, bytes: i32, tail: bool) {
        if !self.layout.is_store || bytes == 0 {
            return;
        }
        self.asm
            .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
        if tail {
            self.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(SCRATCH_GP2, crate::x64::STORE_OFF_TAIL_ARG_BUF),
            );
            self.asm.mov_mr(
                true,
                Mem::base_disp(SCRATCH_GP2, crate::x64::STORE_OFF_ARG_SPILL_PTR),
                SCRATCH_GP1,
            );
            for off in (0..bytes).step_by(8) {
                self.asm
                    .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::Rsp, off));
                self.asm
                    .mov_mr(true, Mem::base_disp(SCRATCH_GP1, off), SCRATCH_GP2);
            }
        } else {
            self.asm.mov_mr(
                true,
                Mem::base_disp(SCRATCH_GP2, crate::x64::STORE_OFF_ARG_SPILL_PTR),
                Gp::Rsp,
            );
        }
    }

    fn emit_store_call_import(&mut self, f: u32, tail: bool) {
        if !tail {
            self.emit_store_save_ctx();
            self.asm.call_reloc(RelocTarget::Func(f));
            return;
        }
        self.asm.mov_rm(
            true,
            SCRATCH_GP2,
            Mem::base_disp(Gp::R15, OFF_STORE_FUNC_REFS),
        );
        self.asm.mov_rm(
            true,
            SCRATCH_GP2,
            Mem::base_disp(SCRATCH_GP2, (f as i32) * 8),
        );
        self.emit_store_funcref_call(tail);
    }

    /// Dispatch the resolved StoreFuncRef in R10, preserving Wasm argument registers.
    /// Fast path skips reloading `R15`/`R14`/`R13` when targeting the current instance.
    fn emit_store_funcref_call(&mut self, tail: bool) {
        if !tail {
            self.emit_store_save_ctx();
        }
        self.asm.mov_rm(true, Gp::Rax, Mem::base(SCRATCH_GP2));
        let lbl_same = self.asm.new_label();
        self.asm
            .mov_rm(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP2, 8));
        self.asm.cmp_rr(true, SCRATCH_GP1, Gp::R15);
        self.asm.jcc(Cond::E, lbl_same);
        self.asm.mov_rr(true, Gp::R15, SCRATCH_GP1);
        self.asm
            .mov_rm(true, Gp::R14, Mem::base_disp(Gp::R15, OFF_MEM_BASE));
        self.asm.mov_rm(
            true,
            SCRATCH_GP2,
            Mem::base_disp(Gp::R15, OFF_MEM_RESERVE_BYTES),
        );
        self.asm
            .mov_rm(true, Gp::R13, Mem::base_disp(SCRATCH_GP2, 8));
        self.asm.bind(lbl_same);
        if !tail {
            self.asm.call_reg(Gp::Rax);
        }
    }

    fn emit_store_save_ctx(&mut self) {
        if self.layout.store_context_restore == super::StoreContextRestore::Shared {
            return; // Saved in the function prologue.
        }
        let slot = self
            .alloc
            .store_saved_r15_off
            .expect("Store call context slot");
        self.asm
            .mov_mr(true, Mem::base_disp(Gp::Rsp, slot), Gp::R15);
    }

    /// Restores caller's `R15`, `R14`, and `R13` immediately after a cross-module or indirect call.
    /// Uses ONLY `R15, R14, R13, R10` — preserves `R11d` (trap code) and all return registers!
    fn emit_store_restore_ctx(&mut self) {
        let slot = self
            .alloc
            .store_saved_r15_off
            .expect("store_saved_r15_off missing");
        if self.layout.store_context_restore == super::StoreContextRestore::Shared {
            let label = *self.restore_ctx.get_or_insert_with(|| self.asm.new_label());
            self.asm.call_label(label);
        } else {
            self.emit_store_restore_ctx_from_slot(slot);
        }
    }

    fn emit_store_restore_ctx_from_slot(&mut self, slot: i32) {
        self.asm
            .mov_rm(true, Gp::R15, Mem::base_disp(Gp::Rsp, slot));
        if self.module.memory.is_some() {
            self.asm
                .mov_rm(true, Gp::R14, Mem::base_disp(Gp::R15, OFF_MEM_BASE));
            self.asm.mov_rm(
                true,
                SCRATCH_GP2,
                Mem::base_disp(Gp::R15, OFF_MEM_RESERVE_BYTES),
            );
            self.asm
                .mov_rm(true, Gp::R13, Mem::base_disp(SCRATCH_GP2, 8));
        }
    }

    fn emit_store_restore_ctx_stub(&mut self) {
        if let Some(label) = self.restore_ctx {
            // The helper reuses the return-address word vacated by the guest call.
            let slot = self
                .alloc
                .store_saved_r15_off
                .expect("Store restore context slot");
            self.asm.bind(label);
            self.emit_store_restore_ctx_from_slot(slot + 8);
            self.asm.ret();
        }
    }

    /// Resolves and dispatches `call_indirect` (static `.rodata`, dynamic `Ctx` table, 32-bit or
    /// `table64`) or typed `call_ref` for `ci_id`.
    /// Returns `false` if a statically empty table jumped unconditionally to `TRAP_INDIRECT_CALL`.
    fn emit_ci_dispatch(&mut self, ci_id: u32, is_tail_jump: bool) -> bool {
        let ci = self.layout.ci_tables[ci_id as usize];
        let toob = self.trap_table_oob_lbl();
        let bad = self.trap_ci_lbl();
        if self.layout.is_store {
            if ci.is_call_ref {
                self.asm
                    .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP));
                self.asm.test_rr(true, SCRATCH_GP2, SCRATCH_GP2);
                self.asm.jcc(Cond::E, bad);
                self.emit_speculation_barrier();
                self.emit_store_funcref_call(is_tail_jump);
                return true;
            }
            // `call_indirect` through `OFF_STORE_TABLE_DESCS[table_idx]`.
            let tbl = ci.dyn_table_desc_off;
            self.asm.mov_rm(
                ci.table_is64,
                SCRATCH_GP2,
                Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP),
            );
            self.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(Gp::R15, OFF_STORE_TABLE_DESCS),
            );
            self.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP1, tbl * 8));
            if ci.table_is64 {
                self.asm
                    .mov_rm(false, Gp::Rax, Mem::base_disp(SCRATCH_GP1, 8));
                self.asm.cmp_rr(true, SCRATCH_GP2, Gp::Rax);
            } else {
                self.asm
                    .cmp_rm(false, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 8));
            }
            self.asm.jcc(Cond::Ae, toob);
            self.emit_speculation_barrier();
            self.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP1, 0));
            self.asm.mov_rm(
                true,
                SCRATCH_GP2,
                Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 8, 0),
            );
            self.asm.test_rr(true, SCRATCH_GP2, SCRATCH_GP2);
            self.asm.jcc(Cond::E, bad);
            self.emit_speculation_barrier();
            // `SCRATCH_GP2` = `*const StoreFuncRef`; verify `canon_type_id <: exp_gt` using `Rax` & `R11`.
            let exp_ty = self.module.ci_sigs[ci_id as usize].type_idx;
            let exp_gt = self.module.gc_type(exp_ty);
            self.asm
                .mov_rm(false, Gp::Rax, Mem::base_disp(SCRATCH_GP2, 16));
            if exp_gt.is_final {
                self.asm.mov_rm(
                    true,
                    SCRATCH_GP1,
                    Mem::base_disp(Gp::R15, OFF_STORE_CANON_MAP),
                );
                self.asm.cmp_rm(
                    false,
                    Gp::Rax,
                    Mem::base_disp(SCRATCH_GP1, (exp_gt.canon_id as i32) * 4),
                );
                self.asm.jcc(Cond::Ne, bad);
            } else {
                self.asm.shl_imm(true, Gp::Rax, 6);
                self.asm
                    .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                self.asm.mov_rm(
                    true,
                    SCRATCH_GP1,
                    Mem::base_disp(SCRATCH_GP1, STORE_OFF_TYPE_DESCS_PTR),
                );
                if (exp_gt.depth as usize) < GC_DISPLAY_LEN {
                    let disp_off = 16 + (exp_gt.depth as i32) * 4;
                    self.asm.mov_rm(
                        false,
                        Gp::Rax,
                        Mem::indexed(SCRATCH_GP1, Gp::Rax, 1, disp_off),
                    );
                } else {
                    self.asm.add_rr(true, Gp::Rax, SCRATCH_GP1);
                    self.asm
                        .mov_rm(false, SCRATCH_GP1, Mem::base_disp(Gp::Rax, 8));
                    self.asm.cmp_ri(false, SCRATCH_GP1, exp_gt.depth as i32);
                    self.asm.jcc(Cond::B, bad);
                    self.asm.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::Rax, 56));
                    self.asm.mov_rm(
                        false,
                        Gp::Rax,
                        Mem::base_disp(Gp::Rax, (exp_gt.depth as i32) * 4),
                    );
                }
                self.asm.mov_rm(
                    true,
                    SCRATCH_GP1,
                    Mem::base_disp(Gp::R15, OFF_STORE_CANON_MAP),
                );
                self.asm.cmp_rm(
                    false,
                    Gp::Rax,
                    Mem::base_disp(SCRATCH_GP1, (exp_gt.canon_id as i32) * 4),
                );
                self.asm.jcc(Cond::Ne, bad);
            }
            self.emit_speculation_barrier();
            self.emit_store_funcref_call(is_tail_jump);
            return true;
        }
        if ci.is_call_ref {
            self.asm
                .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP));
            self.asm.test_rr(true, SCRATCH_GP2, SCRATCH_GP2);
            self.asm.jcc(Cond::E, bad);
            self.emit_speculation_barrier();
            self.asm.sub_ri(true, SCRATCH_GP2, 1);
            self.asm.lea_rip(
                SCRATCH_GP1,
                RelocTarget::Rodata(self.layout.func_addr_ro_off),
            );
            self.asm
                .movsxd_rm(SCRATCH_GP2, Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 4, 0));
            self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
            if is_tail_jump {
                self.asm.mov_rr(true, Gp::Rax, SCRATCH_GP1);
            } else {
                self.asm.call_reg(SCRATCH_GP1);
            }
            return true;
        }
        self.asm.mov_rm(
            ci.table_is64,
            SCRATCH_GP2,
            Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP),
        );
        if ci.dyn_table_desc_off >= 0 {
            if ci.table_is64 {
                self.asm.mov_rm(
                    false,
                    SCRATCH_GP1,
                    Mem::base_disp(Gp::R15, ci.dyn_table_desc_off + 8),
                );
                self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
            } else {
                self.asm.cmp_rm(
                    false,
                    SCRATCH_GP2,
                    Mem::base_disp(Gp::R15, ci.dyn_table_desc_off + 8),
                );
            }
            self.asm.jcc(Cond::Ae, toob);
            self.emit_speculation_barrier();
            self.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(Gp::R15, ci.dyn_table_desc_off),
            );
            self.asm.mov_rm(
                true,
                SCRATCH_GP2,
                Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 8, 0),
            );
            self.asm.test_rr(true, SCRATCH_GP2, SCRATCH_GP2);
            self.asm.jcc(Cond::E, bad);
            self.emit_speculation_barrier();
            self.asm.sub_ri(true, SCRATCH_GP2, 1);
            if let Some(ref gc) = self.layout.gc {
                // Wasm GC dynamic `call_indirect`: accept any function whose canonical type is a
                // subtype of the declared `call_indirect` type (`actual <: expected`).
                let exp_ty = self.module.ci_sigs[ci_id as usize].type_idx;
                let exp_gt = self.module.gc_type(exp_ty);
                self.asm
                    .lea_rip(SCRATCH_GP1, RelocTarget::Rodata(gc.func_canon_ro_off));
                self.asm
                    .mov_rm(false, Gp::Rax, Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 4, 0));
                if exp_gt.is_final {
                    self.asm.cmp_ri(false, Gp::Rax, exp_gt.canon_id as i32);
                    self.asm.jcc(Cond::Ne, bad);
                } else {
                    self.asm
                        .lea_rip(SCRATCH_GP1, RelocTarget::Rodata(gc.type_desc_ro_off));
                    self.asm.shl_imm(true, Gp::Rax, 6);
                    if (exp_gt.depth as usize) < GC_DISPLAY_LEN {
                        let disp_off = 24 + (exp_gt.depth as i32) * 4;
                        self.asm.mov_rm(
                            false,
                            Gp::Rax,
                            Mem::indexed(SCRATCH_GP1, Gp::Rax, 1, disp_off),
                        );
                        self.asm.cmp_ri(false, Gp::Rax, exp_gt.canon_id as i32);
                        self.asm.jcc(Cond::Ne, bad);
                    } else {
                        self.asm.add_rr(true, Gp::Rax, SCRATCH_GP1);
                        self.asm
                            .mov_rm(false, SCRATCH_GP1, Mem::base_disp(Gp::Rax, 20));
                        self.asm.cmp_ri(false, SCRATCH_GP1, exp_gt.depth as i32);
                        self.asm.jcc(Cond::B, bad);
                        self.asm.movsxd_rm(Gp::Rax, Mem::base_disp(Gp::Rax, 16));
                        self.asm
                            .lea_rip(SCRATCH_GP1, RelocTarget::Rodata(gc.type_desc_ro_off));
                        self.asm.add_rr(true, Gp::Rax, SCRATCH_GP1);
                        self.asm.mov_rm(
                            false,
                            Gp::Rax,
                            Mem::base_disp(Gp::Rax, (exp_gt.depth as i32) * 4),
                        );
                        self.asm.cmp_ri(false, Gp::Rax, exp_gt.canon_id as i32);
                        self.asm.jcc(Cond::Ne, bad);
                    }
                }
            } else {
                self.asm.lea_rip(
                    SCRATCH_GP1,
                    RelocTarget::Rodata(self.layout.func_sig_ro_off),
                );
                self.asm
                    .mov_rm(false, Gp::Rax, Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 4, 0));
                self.asm.cmp_ri(false, Gp::Rax, ci.canon_sig as i32);
                self.asm.jcc(Cond::Ne, bad);
            }
            self.emit_speculation_barrier();
            self.asm.lea_rip(
                SCRATCH_GP1,
                RelocTarget::Rodata(self.layout.func_addr_ro_off),
            );
            self.asm
                .movsxd_rm(SCRATCH_GP2, Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 4, 0));
            self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
            if is_tail_jump {
                self.asm.mov_rr(true, Gp::Rax, SCRATCH_GP1);
            } else {
                self.asm.call_reg(SCRATCH_GP1);
            }
            return true;
        }
        if ci.table_is64 {
            self.asm.mov_ri32(SCRATCH_GP1, ci.table_len);
            self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
        } else {
            // Unsigned 32-bit comparisons avoid sign-extending lengths >= 2^31 in 64-bit `cmp_ri`.
            self.asm.cmp_ri(false, SCRATCH_GP2, ci.table_len as i32);
        }
        self.asm.jcc(Cond::Ae, toob);
        self.emit_speculation_barrier();
        if ci.span == 0 {
            self.asm.jmp(bad);
            return false;
        }
        if ci.min_slot > 0 {
            self.asm.sub_ri(false, SCRATCH_GP2, ci.min_slot as i32);
        }
        self.asm.cmp_ri(false, SCRATCH_GP2, ci.span as i32);
        self.asm.jcc(Cond::Ae, bad);
        self.emit_speculation_barrier();
        self.asm
            .lea_rip(SCRATCH_GP1, RelocTarget::Rodata(ci.rodata_off));
        self.asm
            .movsxd_rm(SCRATCH_GP2, Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 4, 0));
        self.asm.test_rr(true, SCRATCH_GP2, SCRATCH_GP2);
        self.asm.jcc(Cond::E, bad);
        self.emit_speculation_barrier();
        self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
        if is_tail_jump {
            self.asm.mov_rr(true, Gp::Rax, SCRATCH_GP1);
        } else {
            self.asm.call_reg(SCRATCH_GP1);
        }
        true
    }

    fn emit_call_abi(
        &mut self,
        args: ValRange,
        rets: ValRange,
        ci_idx: Option<(u32, Val)>,
        direct_func: Option<u32>,
    ) -> Result<(), String> {
        self.clear_known_young();
        // For indirect call / call_ref, stash `idx` in `[r15 + OFF_SCRATCH_TMP]` so `emit_parallel_moves` can freely use R10 & R11.
        if let Some((ci_id, idx_val)) = ci_idx {
            let ci = self.layout.ci_tables[ci_id as usize];
            let is64 = ci.is_call_ref || ci.table_is64;
            let ir = self.gp_read(idx_val, SCRATCH_GP2);
            self.asm
                .mov_mr(is64, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP), ir);
        }
        // Marshal arguments using the unified typed ABI layout shared with `regalloc`.
        let arg_vals = self.ir.pool_slice(args);
        if !arg_vals.is_empty() {
            let entry_args = self.entry_call_args.as_ref().filter(|(end, _)| {
                direct_func.is_some() && self.cur_bb == 0 && *end == self.asm.code.len()
            });
            let arg_tys: Vec<Ty> = arg_vals.iter().map(|&v| self.ty(v)).collect();
            let arg_layout = layout_args(&arg_tys)?;
            let mut moves = Vec::with_capacity(arg_vals.len());
            for ((&av, &ty), slot) in arg_vals.iter().zip(&arg_tys).zip(arg_layout.slots) {
                let dst = match slot {
                    AbiSlot::Gp(r) => MoveLoc::Gp(r),
                    AbiSlot::Xmm(x) => MoveLoc::Xmm(x),
                    AbiSlot::Stack(off) => MoveLoc::Stack(off),
                };
                let forwarded = matches!(dst, MoveLoc::Gp(reg) if entry_args.is_some_and(|(_, params)| {
                    CALL_GP_ARGS.iter().zip(params).any(|(&incoming, &param)| {
                        incoming == reg && param == Some(av)
                    })
                }));
                if !forwarded {
                    moves.push((dst, MoveLoc::from(self.loc(av)), ty));
                }
            }
            emit_parallel_moves(&mut self.asm, &moves);
            self.emit_store_overflow_args(arg_layout.stack_bytes, false);
        }

        // If the callee has overflow return values, publish our caller-owned stack return buffer pointer.
        let ret_vals = self.ir.pool_slice(rets);
        let ret_tys: Vec<Ty> = ret_vals.iter().map(|&v| self.ty(v)).collect();
        let ret_layout = layout_rets(&ret_tys)?;
        if ret_layout.stack_bytes > 0 {
            self.asm.lea(
                true,
                SCRATCH_GP1,
                Mem::base_disp(Gp::Rsp, self.alloc.ret_buf_off),
            );
            self.emit_publish_ret_spill(SCRATCH_GP1);
        }

        let mut did_store_swap = false;
        if let Some(f) = direct_func {
            if self.layout.is_store && (f as usize) < self.module.imports.len() {
                self.emit_store_call_import(f, false);
                did_store_swap = true;
            } else {
                if self.layout.is_store && self.ir.callee_may_switch_context(f) {
                    self.emit_store_save_ctx();
                    did_store_swap = true;
                }
                self.asm.call_reloc(RelocTarget::Func(f));
            }
        } else if let Some((ci_id, _)) = ci_idx {
            if !self.emit_ci_dispatch(ci_id, false) {
                return Ok(());
            }
            did_store_swap = self.layout.is_store;
        }
        self.record_gc_safepoint(self.cur_inst)?;
        if did_store_swap {
            self.emit_store_restore_ctx();
        }

        // Check trap in `R11d` unless Step 8b proved a direct callee cannot trap (including no stack check!).
        let need_trap_check = match direct_func {
            Some(f) => self
                .fn_can_trap
                .is_none_or(|t| t.get(f as usize).copied().unwrap_or(true)),
            None => true,
        };
        if need_trap_check {
            let prop = self.trap_prop_lbl();
            self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
            self.asm.jcc(Cond::Ne, prop);
        }

        // Unpack return values from registers and caller-owned stack return buffer.
        if !ret_vals.is_empty() {
            let mut moves = Vec::with_capacity(ret_vals.len());
            for ((&rv, &ty), slot) in ret_vals.iter().zip(&ret_tys).zip(ret_layout.slots) {
                let src = match slot {
                    AbiSlot::Gp(r) => MoveLoc::Gp(r),
                    AbiSlot::Xmm(x) => MoveLoc::Xmm(x),
                    AbiSlot::Stack(off) => MoveLoc::Stack(self.alloc.ret_buf_off + off),
                };
                moves.push((MoveLoc::from(self.loc(rv)), src, ty));
            }
            emit_parallel_moves(&mut self.asm, &moves);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_call_catch_abi(
        &mut self,
        args: ValRange,
        ok_bb: super::ir::BlockId,
        catch_bb: super::ir::BlockId,
        catch_args: ValRange,
        ci_idx: Option<(u32, Val)>,
        direct_func: Option<u32>,
        next_bb: Option<u32>,
    ) -> Result<(), String> {
        self.clear_known_young();
        if let Some((ci_id, idx_val)) = ci_idx {
            let ci = self.layout.ci_tables[ci_id as usize];
            let is64 = ci.is_call_ref || ci.table_is64;
            let ir = self.gp_read(idx_val, SCRATCH_GP2);
            self.asm
                .mov_mr(is64, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP), ir);
        }
        let arg_vals = self.ir.pool_slice(args);
        if !arg_vals.is_empty() {
            let arg_tys: Vec<Ty> = arg_vals.iter().map(|&v| self.ty(v)).collect();
            let arg_layout = layout_args(&arg_tys)?;
            let mut moves = Vec::with_capacity(arg_vals.len());
            for ((&av, &ty), slot) in arg_vals.iter().zip(&arg_tys).zip(arg_layout.slots) {
                let dst = match slot {
                    AbiSlot::Gp(r) => MoveLoc::Gp(r),
                    AbiSlot::Xmm(x) => MoveLoc::Xmm(x),
                    AbiSlot::Stack(off) => MoveLoc::Stack(off),
                };
                moves.push((dst, MoveLoc::from(self.loc(av)), ty));
            }
            emit_parallel_moves(&mut self.asm, &moves);
            self.emit_store_overflow_args(arg_layout.stack_bytes, false);
        }

        let ret_vals = self.ir.blocks[ok_bb.0 as usize].params.clone();
        let ret_tys: Vec<Ty> = ret_vals.iter().map(|&v| self.ty(v)).collect();
        let ret_layout = layout_rets(&ret_tys)?;
        if ret_layout.stack_bytes > 0 {
            self.asm.lea(
                true,
                SCRATCH_GP1,
                Mem::base_disp(Gp::Rsp, self.alloc.ret_buf_off),
            );
            self.emit_publish_ret_spill(SCRATCH_GP1);
        }

        let mut did_store_swap = false;
        if let Some(f) = direct_func {
            if self.layout.is_store && (f as usize) < self.module.imports.len() {
                self.emit_store_call_import(f, false);
                did_store_swap = true;
            } else {
                if self.layout.is_store && self.ir.callee_may_switch_context(f) {
                    self.emit_store_save_ctx();
                    did_store_swap = true;
                }
                self.asm.call_reloc(RelocTarget::Func(f));
            }
        } else if let Some((ci_id, _)) = ci_idx {
            if !self.emit_ci_dispatch(ci_id, false) {
                return Ok(());
            }
            did_store_swap = self.layout.is_store;
        }
        self.record_gc_safepoint(self.cur_inst)?;
        if did_store_swap {
            self.emit_store_restore_ctx();
        }

        let lbl_ok = self.asm.new_label();
        let prop = self.trap_prop_lbl();
        let catch_lbl = self.edge_target_label(catch_bb.0, catch_args);
        self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
        self.asm.jcc(Cond::E, lbl_ok);
        self.asm
            .cmp_ri(false, SCRATCH_GP1, i32::from(super::INTERNAL_EXN_SIGNAL));
        self.asm.jcc(Cond::E, catch_lbl);
        self.asm.jmp(prop);
        self.asm.bind(lbl_ok);

        if !ret_vals.is_empty() {
            let mut moves = Vec::with_capacity(ret_vals.len());
            for ((&rv, &ty), slot) in ret_vals.iter().zip(&ret_tys).zip(ret_layout.slots) {
                let src = match slot {
                    AbiSlot::Gp(r) => MoveLoc::Gp(r),
                    AbiSlot::Xmm(x) => MoveLoc::Xmm(x),
                    AbiSlot::Stack(off) => MoveLoc::Stack(self.alloc.ret_buf_off + off),
                };
                moves.push((MoveLoc::from(self.loc(rv)), src, ty));
            }
            emit_parallel_moves(&mut self.asm, &moves);
        }
        if next_bb != Some(ok_bb.0) {
            self.asm.jmp(self.bb_labels[ok_bb.0 as usize]);
        }
        Ok(())
    }

    fn emit_tail_call(
        &mut self,
        args: ValRange,
        ci_idx: Option<(u32, Val)>,
        direct_func: Option<u32>,
        epilogue_follows: bool,
    ) -> Result<(), String> {
        let param_tys: Vec<Ty> = self.ir.params.iter().map(|&pv| self.ty(pv)).collect();
        let self_param_stack = layout_args(&param_tys)?.stack_bytes;
        let arg_vals = self.ir.pool_slice(args);
        let arg_tys: Vec<Ty> = arg_vals.iter().map(|&v| self.ty(v)).collect();
        let arg_layout = layout_args(&arg_tys)?;
        let can_tail_jump = self.layout.is_store || arg_layout.stack_bytes <= self_param_stack;

        if let Some((ci_id, idx_val)) = ci_idx {
            let ci = self.layout.ci_tables[ci_id as usize];
            let is64 = ci.is_call_ref || ci.table_is64;
            let ir = self.gp_read(idx_val, SCRATCH_GP2);
            self.asm
                .mov_mr(is64, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP), ir);
        }

        if can_tail_jump {
            // True O(1)-stack tail call: overwrite caller's incoming stack-arg slots (above our
            // frame + saved callee-saved GP regs + return address), tear down our frame, and jump!
            if !arg_vals.is_empty() {
                let incoming_stack_base = self
                    .alloc
                    .frame_size
                    .checked_add((self.alloc.used_callee_gp.len() as i32 + 1) * 8)
                    .ok_or("x64: tail call incoming stack base overflow")?;
                let mut moves = Vec::with_capacity(arg_vals.len());
                for ((&av, &ty), slot) in arg_vals.iter().zip(&arg_tys).zip(arg_layout.slots) {
                    let dst = match slot {
                        AbiSlot::Gp(r) => MoveLoc::Gp(r),
                        AbiSlot::Xmm(x) => MoveLoc::Xmm(x),
                        AbiSlot::Stack(off) if self.layout.is_store => MoveLoc::Stack(off),
                        AbiSlot::Stack(off) => {
                            let s = incoming_stack_base
                                .checked_add(off)
                                .ok_or("x64: tail call stack arg overflow")?;
                            MoveLoc::Stack(s)
                        }
                    };
                    moves.push((dst, MoveLoc::from(self.loc(av)), ty));
                }
                emit_parallel_moves(&mut self.asm, &moves);
                self.emit_store_overflow_args(arg_layout.stack_bytes, true);
            }
            let direct_local = direct_func
                .filter(|&f| !self.layout.is_store || f as usize >= self.module.imports.len());
            if let Some(f) = direct_func.filter(|_| direct_local.is_none()) {
                self.emit_store_call_import(f, true);
            }
            if let Some((ci_id, _)) = ci_idx
                && !self.emit_ci_dispatch(ci_id, true)
            {
                return Ok(());
            }
            // Restore original caller's overflow return buffer pointer before frame teardown.
            if let Some(ptr_slot) = self.alloc.saved_ret_ptr_off {
                self.asm
                    .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::Rsp, ptr_slot));
                self.emit_publish_ret_spill(SCRATCH_GP1);
            }
            self.emit_epilogue_teardown();
            if let Some(f) = direct_local {
                self.asm.jmp_reloc(RelocTarget::Func(f));
            } else {
                if self.asm.guard_legacy_sse_vzeroupper {
                    self.asm.vzeroupper();
                }
                self.asm.jmp_reg(Gp::Rax);
            }
            return Ok(());
        }

        // Growing-arity / cross-module fallback: emit normal `call` forwarding caller's overflow
        // return buffer pointer, then restore ctx (if StoreCdylib) and return callee's regs + trap directly.
        if !arg_vals.is_empty() {
            let mut moves = Vec::with_capacity(arg_vals.len());
            for ((&av, &ty), slot) in arg_vals.iter().zip(&arg_tys).zip(arg_layout.slots) {
                let dst = match slot {
                    AbiSlot::Gp(r) => MoveLoc::Gp(r),
                    AbiSlot::Xmm(x) => MoveLoc::Xmm(x),
                    AbiSlot::Stack(off) => MoveLoc::Stack(off),
                };
                moves.push((dst, MoveLoc::from(self.loc(av)), ty));
            }
            emit_parallel_moves(&mut self.asm, &moves);
        }
        if let Some(ptr_slot) = self.alloc.saved_ret_ptr_off {
            self.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::Rsp, ptr_slot));
            self.emit_publish_ret_spill(SCRATCH_GP1);
        }
        let mut did_store_swap = false;
        if let Some(f) = direct_func {
            if self.layout.is_store && (f as usize) < self.module.imports.len() {
                self.emit_store_call_import(f, false);
                did_store_swap = true;
            } else {
                if self.layout.is_store && self.ir.callee_may_switch_context(f) {
                    self.emit_store_save_ctx();
                    did_store_swap = true;
                }
                self.asm.call_reloc(RelocTarget::Func(f));
            }
        } else if let Some((ci_id, _)) = ci_idx {
            if !self.emit_ci_dispatch(ci_id, false) {
                return Ok(());
            }
            did_store_swap = self.layout.is_store;
        }
        self.record_gc_safepoint(self.cur_inst)?;
        if did_store_swap {
            self.emit_store_restore_ctx();
        }
        // Return values & R11d trap status are already in exact ABI registers; tear down and return.
        let ep = *self.epilogue_ok.get_or_insert_with(|| self.asm.new_label());
        if !epilogue_follows {
            self.asm.jmp(ep);
        }
        Ok(())
    }

    fn emit_int_bin(&mut self, is64: bool, op: IntBinOp, dst_val: Val, a: Val, b: Val) {
        match op {
            IntBinOp::MulHiS | IntBinOp::MulHiU => {
                // `regalloc` guarantees RAX & RDX are not live across this op.
                // Stage `b` into R10 first, then `a` into RAX (handles `a == RDX` or `b == RAX`).
                let br = self.gp_read(b, SCRATCH_GP2);
                if br != SCRATCH_GP2 {
                    self.asm.mov_rr(true, SCRATCH_GP2, br);
                }
                let ar = self.gp_read(a, Gp::Rax);
                if ar != Gp::Rax {
                    self.asm.mov_rr(true, Gp::Rax, ar);
                }
                if op == IntBinOp::MulHiS {
                    self.asm.imul1_r(true, SCRATCH_GP2);
                } else {
                    self.asm.mul_r(true, SCRATCH_GP2);
                }
                self.gp_commit(dst_val, Gp::Rdx);
            }
            IntBinOp::DivS
            | IntBinOp::DivU
            | IntBinOp::DivUNz
            | IntBinOp::RemS
            | IntBinOp::RemU
            | IntBinOp::RemUNz => {
                // `regalloc` guarantees RAX & RDX are not live across this op.
                // Load `b` into R10 first, then `a` into RAX (handles `a == RDX` or `b == RAX` cleanly).
                let br = self.gp_read(b, SCRATCH_GP2);
                if br != SCRATCH_GP2 {
                    self.asm.mov_rr(is64, SCRATCH_GP2, br);
                }
                let ar = self.gp_read(a, Gp::Rax);
                if ar != Gp::Rax {
                    self.asm.mov_rr(is64, Gp::Rax, ar);
                }
                if !matches!(op, IntBinOp::DivUNz | IntBinOp::RemUNz) {
                    let div0 = self.trap_div0_lbl();
                    self.asm.test_rr(is64, SCRATCH_GP2, SCRATCH_GP2);
                    self.asm.jcc(Cond::E, div0);
                }
                match op {
                    IntBinOp::DivS | IntBinOp::RemS => {
                        let normal = self.asm.new_label();
                        let done = self.asm.new_label();
                        self.asm.cmp_ri(is64, SCRATCH_GP2, -1);
                        self.asm.jcc(Cond::Ne, normal);
                        if is64 {
                            self.asm.mov_ri64(SCRATCH_GP1, i64::MIN as u64);
                            self.asm.cmp_rr(true, Gp::Rax, SCRATCH_GP1);
                        } else {
                            self.asm.cmp_ri(false, Gp::Rax, i32::MIN);
                        }
                        if op == IntBinOp::DivS {
                            let ovf = self.trap_int_ovf_lbl();
                            self.asm.jcc(Cond::E, ovf);
                        } else {
                            self.asm.jcc(Cond::Ne, normal);
                            self.asm.xor_rr(false, Gp::Rdx, Gp::Rdx);
                            self.asm.jmp(done);
                        }
                        self.asm.bind(normal);
                        if is64 {
                            self.asm.cqo();
                        } else {
                            self.asm.cdq();
                        }
                        self.asm.idiv_r(is64, SCRATCH_GP2);
                        self.asm.bind(done);
                        let res_reg = if op == IntBinOp::DivS {
                            Gp::Rax
                        } else {
                            Gp::Rdx
                        };
                        self.gp_commit(dst_val, res_reg);
                    }
                    IntBinOp::DivU | IntBinOp::DivUNz | IntBinOp::RemU | IntBinOp::RemUNz => {
                        self.asm.xor_rr(false, Gp::Rdx, Gp::Rdx);
                        self.asm.div_r(is64, SCRATCH_GP2);
                        let res_reg = if matches!(op, IntBinOp::DivU | IntBinOp::DivUNz) {
                            Gp::Rax
                        } else {
                            Gp::Rdx
                        };
                        self.gp_commit(dst_val, res_reg);
                    }
                    _ => unreachable!(),
                }
            }
            IntBinOp::Shl | IntBinOp::ShrS | IntBinOp::ShrU | IntBinOp::Rotl | IntBinOp::Rotr => {
                if self.isa.has_bmi2
                    && matches!(op, IntBinOp::Shl | IntBinOp::ShrS | IntBinOp::ShrU)
                {
                    let ar = self.gp_read(a, SCRATCH_GP1);
                    let br = self.gp_read(b, SCRATCH_GP2);
                    let d = self.gp_write_reg(dst_val);
                    match op {
                        IntBinOp::Shl => self.asm.shlx(is64, d, ar, br),
                        IntBinOp::ShrS => self.asm.sarx(is64, d, ar, br),
                        IntBinOp::ShrU => self.asm.shrx(is64, d, ar, br),
                        _ => unreachable!(),
                    }
                    self.gp_commit(dst_val, d);
                } else {
                    // `regalloc` guarantees RCX is not live across CL shifts, though `a` or `b`
                    // dying at this instruction may reside in RCX. Stage `b -> R10`, then `a -> d`
                    // (choosing `d != RCX`), then `R10 -> RCX` so neither operand can clobber the other.
                    let br = self.gp_read(b, SCRATCH_GP2);
                    if br != SCRATCH_GP2 {
                        self.asm.mov_rr(false, SCRATCH_GP2, br);
                    }
                    let mut d = self.gp_write_reg(dst_val);
                    if d == Gp::Rcx {
                        d = SCRATCH_GP1;
                    }
                    let ar = self.gp_read(a, d);
                    if d != ar {
                        self.asm.mov_rr(is64, d, ar);
                    }
                    self.asm.mov_rr(false, Gp::Rcx, SCRATCH_GP2);
                    match op {
                        IntBinOp::Shl => self.asm.shl_cl(is64, d),
                        IntBinOp::ShrS => self.asm.sar_cl(is64, d),
                        IntBinOp::ShrU => self.asm.shr_cl(is64, d),
                        IntBinOp::Rotl => self.asm.rol_cl(is64, d),
                        IntBinOp::Rotr => self.asm.ror_cl(is64, d),
                        _ => unreachable!(),
                    }
                    self.gp_commit(dst_val, d);
                }
            }
            _ => {
                let d = self.gp_write_reg(dst_val);
                // Memory-operand ALU fast path when rhs (or commutative lhs) is a spill slot and `d` is a real reg.
                let is_comm = matches!(
                    op,
                    IntBinOp::Add | IntBinOp::Mul | IntBinOp::And | IntBinOp::Or | IntBinOp::Xor
                );
                let mem_alu = |asm: &mut Asm, op: IntBinOp, is64: bool, dst: Gp, mem: Mem| match op
                {
                    IntBinOp::Add => asm.add_rm(is64, dst, mem),
                    IntBinOp::Sub => asm.sub_rm(is64, dst, mem),
                    IntBinOp::Mul => asm.imul_rm(is64, dst, mem),
                    IntBinOp::And => asm.and_rm(is64, dst, mem),
                    IntBinOp::Or => asm.or_rm(is64, dst, mem),
                    IntBinOp::Xor => asm.xor_rm(is64, dst, mem),
                    _ => unreachable!(),
                };
                let reg_alu = |asm: &mut Asm, op: IntBinOp, is64: bool, dst: Gp, src: Gp| match op {
                    IntBinOp::Add => asm.add_rr(is64, dst, src),
                    IntBinOp::Sub => asm.sub_rr(is64, dst, src),
                    IntBinOp::Mul => asm.imul_rr(is64, dst, src),
                    IntBinOp::And => asm.and_rr(is64, dst, src),
                    IntBinOp::Or => asm.or_rr(is64, dst, src),
                    IntBinOp::Xor => asm.xor_rr(is64, dst, src),
                    _ => unreachable!(),
                };
                match (self.loc(a), self.loc(b)) {
                    (Loc::Gp(ag), Loc::Spill(boff)) => {
                        let cached_b = self
                            .spill_cache
                            .lookup(b, self.asm.code.len())
                            .filter(|&r| r != d);
                        if d != ag {
                            self.asm.mov_rr(is64, d, ag);
                        }
                        if let Some(br) = cached_b {
                            reg_alu(&mut self.asm, op, is64, d, br);
                        } else {
                            mem_alu(&mut self.asm, op, is64, d, Mem::base_disp(Gp::Rsp, boff));
                        }
                        self.gp_commit(dst_val, d);
                        if op != IntBinOp::Mul {
                            self.live_flags = Some(LiveFlags::IntZero { is64, val: dst_val });
                        }
                        return;
                    }
                    (Loc::Spill(aoff), Loc::Gp(bg)) if is_comm => {
                        let cached_a = self
                            .spill_cache
                            .lookup(a, self.asm.code.len())
                            .filter(|&r| r != d);
                        if d != bg {
                            self.asm.mov_rr(is64, d, bg);
                        }
                        if let Some(ar) = cached_a {
                            reg_alu(&mut self.asm, op, is64, d, ar);
                        } else {
                            mem_alu(&mut self.asm, op, is64, d, Mem::base_disp(Gp::Rsp, aoff));
                        }
                        self.gp_commit(dst_val, d);
                        if op != IntBinOp::Mul {
                            self.live_flags = Some(LiveFlags::IntZero { is64, val: dst_val });
                        }
                        return;
                    }
                    _ => {}
                }
                let ar = self.gp_read(a, SCRATCH_GP1);
                let br = self.gp_read(b, SCRATCH_GP2);
                // 3-operand `lea d, [ar + br]` avoids a `mov` whenever `Add` is non-two-address!
                if op == IntBinOp::Add && d != ar && d != br && br != Gp::Rsp {
                    self.asm.lea(is64, d, Mem::indexed(ar, br, 1, 0));
                    self.gp_commit(dst_val, d);
                    return;
                }
                // Careful if `d == br` and `d != ar`!
                let (dest, rhs) = if d == br && d != ar {
                    if is_comm {
                        // Commutative: keep `br` in `d`, op with `ar`!
                        (d, ar)
                    } else {
                        // Non-commutative (`Sub`): move `br` to `SCRATCH_GP2`, then `ar -> d`.
                        self.asm.mov_rr(is64, SCRATCH_GP2, br);
                        self.asm.mov_rr(is64, d, ar);
                        (d, SCRATCH_GP2)
                    }
                } else {
                    if d != ar {
                        self.asm.mov_rr(is64, d, ar);
                    }
                    (d, br)
                };
                match op {
                    IntBinOp::Add => self.asm.add_rr(is64, dest, rhs),
                    IntBinOp::Sub => self.asm.sub_rr(is64, dest, rhs),
                    IntBinOp::Mul => self.asm.imul_rr(is64, dest, rhs),
                    IntBinOp::And => self.asm.and_rr(is64, dest, rhs),
                    IntBinOp::Or => self.asm.or_rr(is64, dest, rhs),
                    IntBinOp::Xor => self.asm.xor_rr(is64, dest, rhs),
                    _ => unreachable!(),
                }
                self.gp_commit(dst_val, dest);
                if op != IntBinOp::Mul {
                    self.live_flags = Some(LiveFlags::IntZero { is64, val: dst_val });
                }
            }
        }
    }

    fn emit_magic_div_rem_i32(&mut self, op: IntBinOp, dst_val: Val, a: Val, imm: i32) {
        // Load `a` into `SCRATCH_GP1` (leaving original `a` untouched if in a real register!).
        let ar = self.gp_read(a, SCRATCH_GP1);
        if ar != SCRATCH_GP1 {
            self.asm.mov_rr(false, SCRATCH_GP1, ar);
        }
        let is_rem = matches!(op, IntBinOp::RemS | IntBinOp::RemU);
        match op {
            IntBinOp::DivU | IntBinOp::RemU => {
                let du = imm as u32;
                if du.is_power_of_two() {
                    if is_rem {
                        self.asm.and_ri(false, SCRATCH_GP1, (du - 1) as i32);
                        let d = self.gp_write_reg(dst_val);
                        if d != SCRATCH_GP1 {
                            self.asm.mov_rr(false, d, SCRATCH_GP1);
                        }
                        self.gp_commit(dst_val, d);
                        return;
                    } else {
                        self.asm
                            .shr_imm(false, SCRATCH_GP1, du.trailing_zeros() as u8);
                    }
                } else {
                    let (magic, shift, add) = magic_u(32, u64::from(du));
                    self.asm.mov_ri32(SCRATCH_GP2, magic as u32);
                    if !add {
                        self.asm.imul_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                        self.asm.shr_imm(true, SCRATCH_GP1, (32 + shift) as u8);
                    } else {
                        self.asm.imul_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                        self.asm.shr_imm(true, SCRATCH_GP2, 32);
                        self.asm.sub_rr(false, SCRATCH_GP1, SCRATCH_GP2);
                        self.asm.shr_imm(false, SCRATCH_GP1, 1);
                        self.asm.add_rr(false, SCRATCH_GP1, SCRATCH_GP2);
                        if shift > 1 {
                            self.asm.shr_imm(false, SCRATCH_GP1, (shift - 1) as u8);
                        }
                    }
                }
            }
            IntBinOp::DivS | IntBinOp::RemS => {
                if imm == i32::MIN {
                    if is_rem {
                        self.asm.mov_rr(false, SCRATCH_GP2, SCRATCH_GP1);
                        self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                        self.asm.cmp_ri(false, SCRATCH_GP2, i32::MIN);
                        self.asm.cmovcc(Cond::Ne, false, SCRATCH_GP1, SCRATCH_GP2);
                        let d = self.gp_write_reg(dst_val);
                        if d != SCRATCH_GP1 {
                            self.asm.mov_rr(false, d, SCRATCH_GP1);
                        }
                        self.gp_commit(dst_val, d);
                        return;
                    } else {
                        self.asm.cmp_ri(false, SCRATCH_GP1, i32::MIN);
                        self.asm.setcc(Cond::E, SCRATCH_GP1);
                        self.asm.movzx_rr8(SCRATCH_GP1, SCRATCH_GP1);
                    }
                } else if imm.unsigned_abs().is_power_of_two() {
                    let k = imm.unsigned_abs().trailing_zeros() as u8;
                    self.asm.mov_rr(false, SCRATCH_GP2, SCRATCH_GP1);
                    if k > 1 {
                        self.asm.sar_imm(false, SCRATCH_GP2, k - 1);
                    }
                    self.asm.shr_imm(false, SCRATCH_GP2, 32 - k);
                    if is_rem {
                        self.asm.add_rr(false, SCRATCH_GP2, SCRATCH_GP1);
                        self.asm
                            .and_ri(false, SCRATCH_GP2, 0u32.wrapping_sub(1u32 << k) as i32);
                        let d = self.gp_write_reg(dst_val);
                        if d != SCRATCH_GP1 {
                            self.asm.mov_rr(false, d, SCRATCH_GP1);
                        }
                        self.asm.sub_rr(false, d, SCRATCH_GP2);
                        self.gp_commit(dst_val, d);
                        return;
                    }
                    self.asm.add_rr(false, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.sar_imm(false, SCRATCH_GP1, k);
                    if imm < 0 {
                        self.asm.neg(false, SCRATCH_GP1);
                    }
                } else {
                    let (magic, shift, add_sub) = magic_s(32, i64::from(imm));
                    self.asm.movsxd_rr(SCRATCH_GP1, SCRATCH_GP1);
                    self.asm.mov_ri64(SCRATCH_GP2, magic as u64);
                    self.asm.imul_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    self.asm.sar_imm(true, SCRATCH_GP2, 32);
                    if add_sub > 0 {
                        self.asm.add_rr(false, SCRATCH_GP2, SCRATCH_GP1);
                    } else if add_sub < 0 {
                        self.asm.sub_rr(false, SCRATCH_GP2, SCRATCH_GP1);
                    }
                    if shift > 0 {
                        self.asm.sar_imm(false, SCRATCH_GP2, shift as u8);
                    }
                    self.asm.mov_rr(false, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.shr_imm(false, SCRATCH_GP1, 31);
                    self.asm.add_rr(false, SCRATCH_GP1, SCRATCH_GP2);
                }
            }
            _ => unreachable!(),
        }
        if !is_rem {
            let d = self.gp_write_reg(dst_val);
            if d != SCRATCH_GP1 {
                self.asm.mov_rr(false, d, SCRATCH_GP1);
            }
            self.gp_commit(dst_val, d);
        } else {
            // `SCRATCH_GP1` holds `q`: compute `rem = a - q * imm`.
            self.emit_mul_imm(false, SCRATCH_GP1, SCRATCH_GP1, imm);
            let raw_d = self.gp_write_reg(dst_val);
            let out_reg = if raw_d == SCRATCH_GP1 {
                SCRATCH_GP2
            } else {
                raw_d
            };
            let ar = self.gp_read(a, out_reg);
            if out_reg != ar {
                self.asm.mov_rr(false, out_reg, ar);
            }
            self.asm.sub_rr(false, out_reg, SCRATCH_GP1);
            self.gp_commit(dst_val, out_reg);
        }
    }

    fn emit_magic_div_rem_i64(&mut self, op: IntBinOp, dst_val: Val, a: Val, imm: i32) {
        // `regalloc` guarantees RAX & RDX are not live across non-power-of-two 64-bit constant div/rem.
        let is_rem = matches!(op, IntBinOp::RemS | IntBinOp::RemU);
        let d64 = if matches!(op, IntBinOp::DivU | IntBinOp::RemU) {
            u64::from(imm as u32)
        } else {
            i64::from(imm) as u64
        };
        let is_pow2 = if matches!(op, IntBinOp::DivU | IntBinOp::RemU) {
            d64.is_power_of_two()
        } else {
            i64::from(imm).unsigned_abs().is_power_of_two()
        };
        // Load original `a` into `SCRATCH_GP1` (and into `RAX` when needed).
        let ar = self.gp_read(a, SCRATCH_GP1);
        if ar != SCRATCH_GP1 {
            self.asm.mov_rr(true, SCRATCH_GP1, ar);
        }
        // `mul`/`imul1` overwrite BOTH `Rax` and `Rdx`; if `a` dies here in `Rax`/`Rdx`, preserve
        // original `a` in unallocated `SCRATCH_FP1` (`Xmm15`) so `rem = a - q * imm` reads original `a`.
        let saved_a_in_fp = is_rem && !is_pow2 && matches!(self.loc(a), Loc::Gp(Gp::Rax | Gp::Rdx));
        if saved_a_in_fp {
            self.asm.movq_xr(SCRATCH_FP1, SCRATCH_GP1);
        }
        match op {
            IntBinOp::DivU | IntBinOp::RemU => {
                if d64.is_power_of_two() {
                    if is_rem {
                        self.asm.and_ri(true, SCRATCH_GP1, (d64 - 1) as i32);
                        let d = self.gp_write_reg(dst_val);
                        if d != SCRATCH_GP1 {
                            self.asm.mov_rr(true, d, SCRATCH_GP1);
                        }
                        self.gp_commit(dst_val, d);
                        return;
                    } else {
                        self.asm
                            .shr_imm(true, SCRATCH_GP1, d64.trailing_zeros() as u8);
                    }
                } else {
                    let (magic, shift, add) = magic_u(64, d64);
                    self.asm.mov_rr(true, Gp::Rax, SCRATCH_GP1);
                    self.asm.mov_ri64(SCRATCH_GP2, magic);
                    self.asm.mul_r(true, SCRATCH_GP2); // RDX = mulhi_u(n, magic)
                    if !add {
                        self.asm.mov_rr(true, SCRATCH_GP1, Gp::Rdx);
                        if shift > 0 {
                            self.asm.shr_imm(true, SCRATCH_GP1, shift as u8);
                        }
                    } else {
                        // t = RDX, n = SCRATCH_GP1 -> (((n - t) >> 1) + t) >> (shift - 1)
                        self.asm.sub_rr(true, SCRATCH_GP1, Gp::Rdx);
                        self.asm.shr_imm(true, SCRATCH_GP1, 1);
                        self.asm.add_rr(true, SCRATCH_GP1, Gp::Rdx);
                        if shift > 1 {
                            self.asm.shr_imm(true, SCRATCH_GP1, (shift - 1) as u8);
                        }
                    }
                }
            }
            IntBinOp::DivS | IntBinOp::RemS => {
                let ds = i64::from(imm);
                if ds.unsigned_abs().is_power_of_two() {
                    let k = ds.unsigned_abs().trailing_zeros() as u8;
                    self.asm.mov_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    if k > 1 {
                        self.asm.sar_imm(true, SCRATCH_GP2, k - 1);
                    }
                    self.asm.shr_imm(true, SCRATCH_GP2, 64 - k);
                    if is_rem {
                        // `r = a - ((a + bias) & -(2^k))` (valid for all `k in 1..=31`; zero `imul`, zero `RAX`/`RDX` clobber).
                        self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                        self.asm
                            .and_ri(true, SCRATCH_GP2, 0u32.wrapping_sub(1u32 << k) as i32);
                        let d = self.gp_write_reg(dst_val);
                        if d != SCRATCH_GP1 {
                            self.asm.mov_rr(true, d, SCRATCH_GP1);
                        }
                        self.asm.sub_rr(true, d, SCRATCH_GP2);
                        self.gp_commit(dst_val, d);
                        return;
                    }
                    self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.sar_imm(true, SCRATCH_GP1, k);
                    if ds < 0 {
                        self.asm.neg(true, SCRATCH_GP1);
                    }
                } else {
                    let (magic, shift, add_sub) = magic_s(64, ds);
                    self.asm.mov_rr(true, Gp::Rax, SCRATCH_GP1);
                    self.asm.mov_ri64(SCRATCH_GP2, magic as u64);
                    self.asm.imul1_r(true, SCRATCH_GP2); // RDX = mulhi_s(n, magic)
                    if add_sub > 0 {
                        self.asm.add_rr(true, Gp::Rdx, SCRATCH_GP1);
                    } else if add_sub < 0 {
                        self.asm.sub_rr(true, Gp::Rdx, SCRATCH_GP1);
                    }
                    if shift > 0 {
                        self.asm.sar_imm(true, Gp::Rdx, shift as u8);
                    }
                    self.asm.mov_rr(true, SCRATCH_GP1, Gp::Rdx);
                    self.asm.shr_imm(true, SCRATCH_GP1, 63);
                    self.asm.add_rr(true, SCRATCH_GP1, Gp::Rdx);
                }
            }
            _ => unreachable!(),
        }
        if !is_rem {
            let d = self.gp_write_reg(dst_val);
            if d != SCRATCH_GP1 {
                self.asm.mov_rr(true, d, SCRATCH_GP1);
            }
            self.gp_commit(dst_val, d);
        } else {
            self.emit_mul_imm(true, SCRATCH_GP1, SCRATCH_GP1, imm);
            let raw_d = self.gp_write_reg(dst_val);
            let out_reg = if raw_d == SCRATCH_GP1 {
                SCRATCH_GP2
            } else {
                raw_d
            };
            if saved_a_in_fp {
                self.asm.movq_rx(out_reg, SCRATCH_FP1);
            } else {
                let ar = self.gp_read(a, out_reg);
                if out_reg != ar {
                    self.asm.mov_rr(true, out_reg, ar);
                }
            }
            self.asm.sub_rr(true, out_reg, SCRATCH_GP1);
            self.gp_commit(dst_val, out_reg);
        }
    }

    /// Strength-reduces small constant integer multiplies to 1–2 cycle ALU (`lea`/`shl`/`add`/`sub`)
    /// sequences, relieving single-port integer multiplier pressure without ever clobbering live regs.
    /// Precondition: `d != SCRATCH_GP2 && ar != SCRATCH_GP2`.
    fn emit_mul_imm(&mut self, is64: bool, d: Gp, ar: Gp, imm: i32) {
        if ar != Gp::Rsp {
            match imm {
                3 | 5 | 9 => {
                    self.asm
                        .lea(is64, d, Mem::indexed(ar, ar, (imm - 1) as u8, 0));
                    return;
                }
                6 | 10 | 18 => {
                    let base = imm >> 1;
                    self.asm
                        .lea(is64, d, Mem::indexed(ar, ar, (base - 1) as u8, 0));
                    self.asm.add_rr(is64, d, d);
                    return;
                }
                12 | 20 | 24 | 36 | 40 | 48 | 72 => {
                    let shift = imm.trailing_zeros() as u8;
                    let base = imm >> shift;
                    self.asm
                        .lea(is64, d, Mem::indexed(ar, ar, (base - 1) as u8, 0));
                    self.asm.shl_imm(is64, d, shift);
                    return;
                }
                15 | 25 | 27 | 45 | 81 => {
                    let (f1, f2): (u8, u8) = match imm {
                        15 => (3, 5),
                        25 => (5, 5),
                        27 => (3, 9),
                        45 => (5, 9),
                        81 => (9, 9),
                        _ => unreachable!(),
                    };
                    self.asm.lea(is64, d, Mem::indexed(ar, ar, f1 - 1, 0));
                    if d != Gp::Rsp {
                        self.asm.lea(is64, d, Mem::indexed(d, d, f2 - 1, 0));
                        return;
                    }
                }
                7 | 31 | 63 => {
                    debug_assert!(d != SCRATCH_GP2 && ar != SCRATCH_GP2);
                    let k = (imm + 1).trailing_zeros() as u8;
                    if d == ar {
                        self.asm.mov_rr(is64, SCRATCH_GP2, ar);
                        self.asm.shl_imm(is64, d, k);
                        self.asm.sub_rr(is64, d, SCRATCH_GP2);
                    } else {
                        self.asm.mov_rr(is64, d, ar);
                        self.asm.shl_imm(is64, d, k);
                        self.asm.sub_rr(is64, d, ar);
                    }
                    return;
                }
                17 | 33 | 65 => {
                    debug_assert!(d != SCRATCH_GP2 && ar != SCRATCH_GP2);
                    let k = (imm - 1).trailing_zeros() as u8;
                    if d == ar {
                        self.asm.mov_rr(is64, SCRATCH_GP2, ar);
                        self.asm.shl_imm(is64, d, k);
                        self.asm.add_rr(is64, d, SCRATCH_GP2);
                    } else {
                        self.asm.mov_rr(is64, d, ar);
                        self.asm.shl_imm(is64, d, k);
                        self.asm.add_rr(is64, d, ar);
                    }
                    return;
                }
                _ => {}
            }
        }
        self.asm.imul_rri(is64, d, ar, imm);
    }

    fn emit_int_bin_imm(&mut self, is64: bool, op: IntBinOp, dst_val: Val, a: Val, imm: i32) {
        if matches!(
            op,
            IntBinOp::DivS | IntBinOp::DivU | IntBinOp::RemS | IntBinOp::RemU
        ) {
            if is64 {
                self.emit_magic_div_rem_i64(op, dst_val, a, imm);
            } else {
                self.emit_magic_div_rem_i32(op, dst_val, a, imm);
            }
            return;
        }
        let ar = self.gp_read(a, SCRATCH_GP1);
        let d = self.gp_write_reg(dst_val);
        let mut sets_zf = false;
        match op {
            IntBinOp::Add => {
                if d != ar {
                    self.asm.lea(is64, d, Mem::base_disp(ar, imm));
                } else {
                    self.asm.add_ri(is64, d, imm);
                    sets_zf = true;
                }
            }
            IntBinOp::Sub => {
                if d != ar {
                    if let Some(neg) = imm.checked_neg() {
                        self.asm.lea(is64, d, Mem::base_disp(ar, neg));
                    } else {
                        self.asm.mov_rr(is64, d, ar);
                        self.asm.sub_ri(is64, d, imm);
                        sets_zf = true;
                    }
                } else {
                    self.asm.sub_ri(is64, d, imm);
                    sets_zf = true;
                }
            }
            IntBinOp::Mul => {
                self.emit_mul_imm(is64, d, ar, imm);
            }
            IntBinOp::And => {
                if d != ar {
                    self.asm.mov_rr(is64, d, ar);
                }
                self.asm.and_ri(is64, d, imm);
                sets_zf = true;
            }
            IntBinOp::Or => {
                if d != ar {
                    self.asm.mov_rr(is64, d, ar);
                }
                self.asm.or_ri(is64, d, imm);
                sets_zf = true;
            }
            IntBinOp::Xor => {
                if d != ar {
                    self.asm.mov_rr(is64, d, ar);
                }
                self.asm.xor_ri(is64, d, imm);
                sets_zf = true;
            }
            IntBinOp::Shl => {
                if imm == 1 && d != ar && ar != Gp::Rsp {
                    self.asm.lea(is64, d, Mem::indexed(ar, ar, 1, 0));
                } else {
                    if d != ar {
                        self.asm.mov_rr(is64, d, ar);
                    }
                    self.asm.shl_imm(is64, d, imm as u8);
                }
            }
            IntBinOp::ShrS => {
                if d != ar {
                    self.asm.mov_rr(is64, d, ar);
                }
                self.asm.sar_imm(is64, d, imm as u8);
            }
            IntBinOp::ShrU => {
                if d != ar {
                    self.asm.mov_rr(is64, d, ar);
                }
                self.asm.shr_imm(is64, d, imm as u8);
            }
            IntBinOp::Rotl => {
                if self.isa.has_bmi2 && d != ar {
                    let w: u8 = if is64 { 64 } else { 32 };
                    let r = w.wrapping_sub((imm as u8) & (w - 1)) & (w - 1);
                    self.asm.rorx(is64, d, ar, r);
                } else {
                    if d != ar {
                        self.asm.mov_rr(is64, d, ar);
                    }
                    self.asm.rol_imm(is64, d, imm as u8);
                }
            }
            IntBinOp::Rotr => {
                if self.isa.has_bmi2 && d != ar {
                    self.asm.rorx(is64, d, ar, imm as u8);
                } else {
                    if d != ar {
                        self.asm.mov_rr(is64, d, ar);
                    }
                    self.asm.ror_imm(is64, d, imm as u8);
                }
            }
            _ => unreachable!("unexpected imm binop {op:?}"),
        }
        self.gp_commit(dst_val, d);
        if sets_zf {
            self.live_flags = Some(LiveFlags::IntZero { is64, val: dst_val });
        }
    }

    fn emit_float_cmp(&mut self, is64: bool, op: CmpOp, dst_val: Val, a: Val, b: Val) {
        let d = self.gp_write_reg(dst_val);
        match op {
            CmpOp::Eq => {
                let ar = self.fp_read(a, SCRATCH_FP1);
                if a == b {
                    if is64 {
                        self.asm.ucomisd(ar, ar);
                    } else {
                        self.asm.ucomiss(ar, ar);
                    }
                    self.asm.setcc(Cond::Np, d);
                    self.asm.movzx_rr8(d, d);
                } else {
                    self.emit_ucomi_rhs(is64, ar, b);
                    self.asm.setcc(Cond::E, SCRATCH_GP1);
                    self.asm.setcc(Cond::Np, SCRATCH_GP2);
                    self.asm.and_rr(false, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.movzx_rr8(d, SCRATCH_GP1);
                }
            }
            CmpOp::Ne => {
                let ar = self.fp_read(a, SCRATCH_FP1);
                if a == b {
                    if is64 {
                        self.asm.ucomisd(ar, ar);
                    } else {
                        self.asm.ucomiss(ar, ar);
                    }
                    self.asm.setcc(Cond::P, d);
                    self.asm.movzx_rr8(d, d);
                } else {
                    self.emit_ucomi_rhs(is64, ar, b);
                    self.asm.setcc(Cond::Ne, SCRATCH_GP1);
                    self.asm.setcc(Cond::P, SCRATCH_GP2);
                    self.asm.or_rr(false, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.movzx_rr8(d, SCRATCH_GP1);
                }
            }
            CmpOp::GtS => {
                let ar = self.fp_read(a, SCRATCH_FP1);
                self.emit_ucomi_rhs(is64, ar, b);
                self.asm.setcc(Cond::A, d);
                self.asm.movzx_rr8(d, d);
            }
            CmpOp::GeS => {
                let ar = self.fp_read(a, SCRATCH_FP1);
                self.emit_ucomi_rhs(is64, ar, b);
                self.asm.setcc(Cond::Ae, d);
                self.asm.movzx_rr8(d, d);
            }
            CmpOp::LtS => {
                let br = self.fp_read(b, SCRATCH_FP1);
                self.emit_ucomi_rhs(is64, br, a);
                self.asm.setcc(Cond::A, d);
                self.asm.movzx_rr8(d, d);
            }
            CmpOp::LeS => {
                let br = self.fp_read(b, SCRATCH_FP1);
                self.emit_ucomi_rhs(is64, br, a);
                self.asm.setcc(Cond::Ae, d);
                self.asm.movzx_rr8(d, d);
            }
            _ => unreachable!("invalid float cmp {op:?}"),
        }
        self.gp_commit(dst_val, d);
    }

    fn emit_float_minmax(&mut self, is64: bool, is_max: bool, dst_val: Val, a: Val, b: Val) {
        let ar = self.fp_read(a, SCRATCH_FP1);
        let br = self.fp_read(b, SCRATCH_FP2);
        let d = self.fp_write_reg(dst_val);
        let rhs = if d == br && d != ar {
            self.asm.movaps_rr(SCRATCH_FP2, br);
            self.asm.movaps_rr(d, ar);
            SCRATCH_FP2
        } else {
            if d != ar {
                self.asm.movaps_rr(d, ar);
            }
            br
        };
        let lbl_nan = self.asm.new_label();
        let lbl_eq = self.asm.new_label();
        let lbl_done = self.asm.new_label();
        if is64 {
            self.asm.ucomisd(d, rhs);
        } else {
            self.asm.ucomiss(d, rhs);
        }
        self.asm.jcc(Cond::P, lbl_nan);
        self.asm.jcc(Cond::E, lbl_eq);
        match (is64, is_max) {
            (false, false) => self.asm.minss(d, rhs),
            (false, true) => self.asm.maxss(d, rhs),
            (true, false) => self.asm.minsd(d, rhs),
            (true, true) => self.asm.maxsd(d, rhs),
        }
        self.asm.jmp(lbl_done);
        self.asm.bind(lbl_eq);
        // For equal values (notably -0.0 vs +0.0): min uses OR (sign bit 1 wins), max uses AND (sign bit 0 wins).
        if is_max {
            self.asm.andps(d, rhs);
        } else {
            self.asm.orps(d, rhs);
        }
        self.asm.jmp(lbl_done);
        self.asm.bind(lbl_nan);
        if is64 {
            self.asm.movsd_rip(d, RelocTarget::Rodata(self.ro.f64_qnan));
        } else {
            self.asm.movss_rip(d, RelocTarget::Rodata(self.ro.f32_qnan));
        }
        self.asm.bind(lbl_done);
        self.fp_commit(dst_val, d);
    }

    fn emit_inst(
        &mut self,
        res: Option<Val>,
        op: Op,
        bounds_check_guard_covered: bool,
    ) -> Result<(), String> {
        let prev_flags = self.live_flags.take();
        match op {
            Op::Copy(src) => {
                let r = res.unwrap();
                let dl = MoveLoc::from(self.loc(r));
                let sl = MoveLoc::from(self.loc(src));
                let ty = self.ty(r);
                if dl != sl {
                    emit_single_move(&mut self.asm, dl, sl, ty);
                } else {
                    self.live_flags = prev_flags;
                }
            }
            Op::ConstI32(c) => {
                let r = res.unwrap();
                if matches!(self.loc(r), Loc::Remat(_)) {
                    self.live_flags = prev_flags;
                    return Ok(());
                }
                let d = self.gp_write_reg(r);
                self.asm.mov_ri32(d, c as u32);
                self.gp_commit(r, d);
            }
            Op::ConstI64(c) => {
                let r = res.unwrap();
                if matches!(self.loc(r), Loc::Remat(_)) {
                    self.live_flags = prev_flags;
                    return Ok(());
                }
                let d = self.gp_write_reg(r);
                self.asm.mov_ri64(d, c as u64);
                self.gp_commit(r, d);
            }
            Op::ConstF32(bits) => {
                let r = res.unwrap();
                if matches!(self.loc(r), Loc::Remat(_)) {
                    return Ok(());
                }
                let d = self.fp_write_reg(r);
                if bits == 0 {
                    self.asm.xorps(d, d);
                } else {
                    let loff = self.asm.intern_f32(bits);
                    self.asm.movss_rip(d, RelocTarget::LocalRodata(loff));
                }
                self.fp_commit(r, d);
            }
            Op::ConstF64(bits) => {
                let r = res.unwrap();
                if matches!(self.loc(r), Loc::Remat(_)) {
                    return Ok(());
                }
                let d = self.fp_write_reg(r);
                if bits == 0 {
                    self.asm.xorps(d, d);
                } else {
                    let loff = self.asm.intern_f64(bits);
                    self.asm.movsd_rip(d, RelocTarget::LocalRodata(loff));
                }
                self.fp_commit(r, d);
            }
            Op::ConstV128(idx) => {
                let r = res.unwrap();
                let bytes = self.ir.v128_consts[idx as usize];
                let d = self.fp_write_reg(r);
                if bytes == [0u8; 16] {
                    self.asm.xorps(d, d);
                } else {
                    let loff = self.asm.add_local_rodata(16, &bytes);
                    self.asm.movdqu_rip(d, RelocTarget::LocalRodata(loff));
                }
                self.fp_commit(r, d);
            }
            Op::I32Eqz(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.test_rr(false, ar, ar);
                self.asm.setcc(Cond::E, d);
                self.asm.movzx_rr8(d, d);
                self.gp_commit(r, d);
            }
            Op::I64Eqz(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.test_rr(true, ar, ar);
                self.asm.setcc(Cond::E, d);
                self.asm.movzx_rr8(d, d);
                self.gp_commit(r, d);
            }
            Op::I32Clz(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                if self.isa.has_abm_bmi1 {
                    self.asm.lzcnt(false, d, ar);
                } else {
                    // Branchless portable CLZ32: `bsr` sets ZF=1 iff src==0; `63 ^ 31 == 32`.
                    self.asm.mov_ri32(SCRATCH_GP2, 63);
                    self.asm.bsr(false, d, ar);
                    self.asm.cmovcc(Cond::E, false, d, SCRATCH_GP2);
                    self.asm.xor_ri(false, d, 31);
                }
                self.gp_commit(r, d);
            }
            Op::I32Ctz(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                if self.isa.has_abm_bmi1 {
                    self.asm.tzcnt(false, d, ar);
                } else {
                    self.asm.mov_ri32(SCRATCH_GP2, 32);
                    self.asm.bsf(false, d, ar);
                    self.asm.cmovcc(Cond::E, false, d, SCRATCH_GP2);
                }
                self.gp_commit(r, d);
            }
            Op::I32Popcnt(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.popcnt(false, d, ar);
                self.gp_commit(r, d);
            }
            Op::I64Clz(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                if self.isa.has_abm_bmi1 {
                    self.asm.lzcnt(true, d, ar);
                } else {
                    // Branchless portable CLZ64: `127 ^ 63 == 64`.
                    self.asm.mov_ri32(SCRATCH_GP2, 127);
                    self.asm.bsr(true, d, ar);
                    self.asm.cmovcc(Cond::E, true, d, SCRATCH_GP2);
                    self.asm.xor_ri(true, d, 63);
                }
                self.gp_commit(r, d);
            }
            Op::I64Ctz(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                if self.isa.has_abm_bmi1 {
                    self.asm.tzcnt(true, d, ar);
                } else {
                    self.asm.mov_ri32(SCRATCH_GP2, 64);
                    self.asm.bsf(true, d, ar);
                    self.asm.cmovcc(Cond::E, true, d, SCRATCH_GP2);
                }
                self.gp_commit(r, d);
            }
            Op::I64Popcnt(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.popcnt(true, d, ar);
                self.gp_commit(r, d);
            }
            Op::I32WrapI64(a) | Op::I64ExtendI32U(a) => {
                // Both zero-extend the low 32 bits into the 64-bit register.
                // Elide `movl %r, %r` completely when `a` is already proven upper-32-zero in `d`!
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                if !(d == ar && self.is_upper32_zero(a)) {
                    self.asm.mov_rr(false, d, ar);
                }
                self.gp_commit(r, d);
            }
            Op::I64ExtendI32S(a) | Op::I64Extend32S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.movsxd_rr(d, ar);
                self.gp_commit(r, d);
            }
            Op::I32Extend8S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.movsx_rr8(false, d, ar);
                self.gp_commit(r, d);
            }
            Op::I32Extend16S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.movsx_rr16(false, d, ar);
                self.gp_commit(r, d);
            }
            Op::I64Extend8S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.movsx_rr8(true, d, ar);
                self.gp_commit(r, d);
            }
            Op::I64Extend16S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.movsx_rr16(true, d, ar);
                self.gp_commit(r, d);
            }
            Op::I32Bin(bop, a, b) => self.emit_int_bin(false, bop, res.unwrap(), a, b),
            Op::I64Bin(bop, a, b) => self.emit_int_bin(true, bop, res.unwrap(), a, b),
            Op::I32BinImm(bop, a, imm) => {
                let r = res.unwrap();
                if matches!(self.loc(r), Loc::RematAddr { .. }) {
                    self.live_flags = prev_flags;
                    return Ok(());
                }
                self.emit_int_bin_imm(false, bop, r, a, imm);
            }
            Op::I64BinImm(bop, a, imm) => {
                let r = res.unwrap();
                if matches!(self.loc(r), Loc::RematAddr { .. }) {
                    self.live_flags = prev_flags;
                    return Ok(());
                }
                self.emit_int_bin_imm(true, bop, r, a, imm);
            }
            Op::AddScaled {
                is64,
                base,
                idx,
                shift,
                disp,
            } => {
                let r = res.unwrap();
                let br = self.gp_read(base, SCRATCH_GP1);
                let ir = self.gp_read(idx, SCRATCH_GP2);
                let d = self.gp_write_reg(r);
                self.asm
                    .lea(is64, d, Mem::indexed(br, ir, 1u8 << shift, disp));
                self.gp_commit(r, d);
            }
            Op::I32Cmp(cop, a, b) => {
                let r = res.unwrap();
                self.emit_cmp_vals(false, a, b);
                let d = self.gp_write_reg(r);
                self.asm.setcc(cmp_to_cond(cop), d);
                self.asm.movzx_rr8(d, d);
                self.gp_commit(r, d);
            }
            Op::I32CmpImm(cop, a, imm) => {
                let r = res.unwrap();
                self.emit_cmp_imm(false, a, imm);
                let d = self.gp_write_reg(r);
                self.asm.setcc(cmp_to_cond(cop), d);
                self.asm.movzx_rr8(d, d);
                self.gp_commit(r, d);
            }
            Op::I64Cmp(cop, a, b) => {
                let r = res.unwrap();
                self.emit_cmp_vals(true, a, b);
                let d = self.gp_write_reg(r);
                self.asm.setcc(cmp_to_cond(cop), d);
                self.asm.movzx_rr8(d, d);
                self.gp_commit(r, d);
            }
            Op::I64CmpImm(cop, a, imm) => {
                let r = res.unwrap();
                self.emit_cmp_imm(true, a, imm);
                let d = self.gp_write_reg(r);
                self.asm.setcc(cmp_to_cond(cop), d);
                self.asm.movzx_rr8(d, d);
                self.gp_commit(r, d);
            }
            Op::F32Cmp(cop, a, b) => self.emit_float_cmp(false, cop, res.unwrap(), a, b),
            Op::F64Cmp(cop, a, b) => self.emit_float_cmp(true, cop, res.unwrap(), a, b),
            Op::F32Un(uop, a) => {
                let r = res.unwrap();
                let need_low16 = matches!(
                    uop,
                    FloatUnOp::Nearest | FloatUnOp::Floor | FloatUnOp::Ceil | FloatUnOp::Trunc
                );
                let ar = if need_low16 {
                    self.fp_read_low16(a, SCRATCH_FP1)
                } else {
                    self.fp_read(a, SCRATCH_FP1)
                };
                let d = if need_low16 {
                    self.fp_write_low16(r)
                } else {
                    self.fp_write_reg(r)
                };
                match uop {
                    FloatUnOp::Abs => {
                        self.asm.movaps_rr(d, ar);
                        self.asm
                            .xmm_rip_op(None, 0x54, d, RelocTarget::Rodata(self.ro.f32_abs));
                    }
                    FloatUnOp::Neg => {
                        self.asm.movaps_rr(d, ar);
                        self.asm
                            .xmm_rip_op(None, 0x57, d, RelocTarget::Rodata(self.ro.f32_neg));
                    }
                    FloatUnOp::Nearest => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.roundss(d, ar, 0x08);
                    }
                    FloatUnOp::Floor => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.roundss(d, ar, 0x09);
                    }
                    FloatUnOp::Ceil => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.roundss(d, ar, 0x0a);
                    }
                    FloatUnOp::Trunc => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.roundss(d, ar, 0x0b);
                    }
                    FloatUnOp::Sqrt => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.sqrtss(d, ar);
                    }
                }
                self.fp_commit(r, d);
            }
            Op::F64Un(uop, a) => {
                let r = res.unwrap();
                let need_low16 = matches!(
                    uop,
                    FloatUnOp::Nearest | FloatUnOp::Floor | FloatUnOp::Ceil | FloatUnOp::Trunc
                );
                let ar = if need_low16 {
                    self.fp_read_low16(a, SCRATCH_FP1)
                } else {
                    self.fp_read(a, SCRATCH_FP1)
                };
                let d = if need_low16 {
                    self.fp_write_low16(r)
                } else {
                    self.fp_write_reg(r)
                };
                match uop {
                    FloatUnOp::Abs => {
                        self.asm.movaps_rr(d, ar);
                        self.asm.xmm_rip_op(
                            Some(0x66),
                            0x54,
                            d,
                            RelocTarget::Rodata(self.ro.f64_abs),
                        );
                    }
                    FloatUnOp::Neg => {
                        self.asm.movaps_rr(d, ar);
                        self.asm.xmm_rip_op(
                            Some(0x66),
                            0x57,
                            d,
                            RelocTarget::Rodata(self.ro.f64_neg),
                        );
                    }
                    FloatUnOp::Nearest => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.roundsd(d, ar, 0x08);
                    }
                    FloatUnOp::Floor => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.roundsd(d, ar, 0x09);
                    }
                    FloatUnOp::Ceil => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.roundsd(d, ar, 0x0a);
                    }
                    FloatUnOp::Trunc => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.roundsd(d, ar, 0x0b);
                    }
                    FloatUnOp::Sqrt => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.sqrtsd(d, ar);
                    }
                }
                self.fp_commit(r, d);
            }
            Op::F32Bin(bop, a, b) => match bop {
                FloatBinOp::Min => self.emit_float_minmax(false, false, res.unwrap(), a, b),
                FloatBinOp::Max => self.emit_float_minmax(false, true, res.unwrap(), a, b),
                FloatBinOp::Copysign => {
                    let r = res.unwrap();
                    let ar = self.fp_read(a, SCRATCH_FP1);
                    let br = self.fp_read(b, SCRATCH_FP2);
                    let d = self.fp_write_reg(r);
                    // Preserve `br` sign bit in `SCRATCH_FP2`, mag of `ar` in `SCRATCH_FP1`, then OR.
                    self.asm.movaps_rr(SCRATCH_FP2, br);
                    self.asm.xmm_rip_op(
                        None,
                        0x54,
                        SCRATCH_FP2,
                        RelocTarget::Rodata(self.ro.f32_neg),
                    );
                    self.asm.movaps_rr(SCRATCH_FP1, ar);
                    self.asm.xmm_rip_op(
                        None,
                        0x54,
                        SCRATCH_FP1,
                        RelocTarget::Rodata(self.ro.f32_abs),
                    );
                    self.asm.orps(SCRATCH_FP1, SCRATCH_FP2);
                    self.asm.movaps_rr(d, SCRATCH_FP1);
                    self.fp_commit(r, d);
                }
                _ => {
                    let r = res.unwrap();
                    let d = self.fp_write_reg(r);
                    let is_comm = matches!(bop, FloatBinOp::Add | FloatBinOp::Mul);
                    let sse_op = match bop {
                        FloatBinOp::Add => 0x58u8,
                        FloatBinOp::Sub => 0x5cu8,
                        FloatBinOp::Mul => 0x59u8,
                        FloatBinOp::Div => 0x5eu8,
                        _ => unreachable!(),
                    };
                    // Fold spilled stack RHS (or commutative LHS) and RIP-relative non-zero FP constants!
                    match (self.loc(a), self.loc(b)) {
                        (_, Loc::Spill(boff)) => {
                            let m = Mem::base_disp(Gp::Rsp, boff);
                            if self.isa.has_avx2 {
                                let ar = self.fp_read(a, SCRATCH_FP1);
                                match bop {
                                    FloatBinOp::Add => self.asm.vaddss_xxm(d, ar, m),
                                    FloatBinOp::Sub => self.asm.vsubss_xxm(d, ar, m),
                                    FloatBinOp::Mul => self.asm.vmulss_xxm(d, ar, m),
                                    FloatBinOp::Div => self.asm.vdivss_xxm(d, ar, m),
                                    _ => unreachable!(),
                                }
                            } else {
                                let ar = self.fp_read(a, d);
                                self.asm.movaps_rr(d, ar);
                                match bop {
                                    FloatBinOp::Add => self.asm.addss_xm(d, m),
                                    FloatBinOp::Sub => self.asm.subss_xm(d, m),
                                    FloatBinOp::Mul => self.asm.mulss_xm(d, m),
                                    FloatBinOp::Div => self.asm.divss_xm(d, m),
                                    _ => unreachable!(),
                                }
                            }
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                        (Loc::Spill(aoff), Loc::Xmm(bx)) if is_comm => {
                            let m = Mem::base_disp(Gp::Rsp, aoff);
                            if self.isa.has_avx2 {
                                match bop {
                                    FloatBinOp::Add => self.asm.vaddss_xxm(d, bx, m),
                                    FloatBinOp::Mul => self.asm.vmulss_xxm(d, bx, m),
                                    _ => unreachable!(),
                                }
                            } else {
                                self.asm.movaps_rr(d, bx);
                                match bop {
                                    FloatBinOp::Add => self.asm.addss_xm(d, m),
                                    FloatBinOp::Mul => self.asm.mulss_xm(d, m),
                                    _ => unreachable!(),
                                }
                            }
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                        (_, Loc::Remat(RematConst::F32(bits))) if bits != 0 => {
                            let ar = self.fp_read(a, d);
                            self.asm.movaps_rr(d, ar);
                            let loff = self.asm.intern_f32(bits);
                            self.asm.xmm_rip_op(
                                Some(0xf3),
                                sse_op,
                                d,
                                RelocTarget::LocalRodata(loff),
                            );
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                        (Loc::Remat(RematConst::F32(bits)), Loc::Xmm(bx))
                            if is_comm && bits != 0 =>
                        {
                            self.asm.movaps_rr(d, bx);
                            let loff = self.asm.intern_f32(bits);
                            self.asm.xmm_rip_op(
                                Some(0xf3),
                                sse_op,
                                d,
                                RelocTarget::LocalRodata(loff),
                            );
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                        _ => {}
                    }
                    let ar = self.fp_read(a, SCRATCH_FP1);
                    let br = self.fp_read(b, SCRATCH_FP2);
                    if self.isa.has_avx2 {
                        match bop {
                            FloatBinOp::Add => self.asm.vaddss_xxx(d, ar, br),
                            FloatBinOp::Sub => self.asm.vsubss_xxx(d, ar, br),
                            FloatBinOp::Mul => self.asm.vmulss_xxx(d, ar, br),
                            FloatBinOp::Div => self.asm.vdivss_xxx(d, ar, br),
                            _ => unreachable!(),
                        }
                        self.fp_commit(r, d);
                        return Ok(());
                    }
                    let (dest, rhs) = if d == br && d != ar {
                        if is_comm {
                            (d, ar)
                        } else {
                            self.asm.movaps_rr(SCRATCH_FP2, br);
                            self.asm.movaps_rr(d, ar);
                            (d, SCRATCH_FP2)
                        }
                    } else {
                        self.asm.movaps_rr(d, ar);
                        (d, br)
                    };
                    match bop {
                        FloatBinOp::Add => self.asm.addss(dest, rhs),
                        FloatBinOp::Sub => self.asm.subss(dest, rhs),
                        FloatBinOp::Mul => self.asm.mulss(dest, rhs),
                        FloatBinOp::Div => self.asm.divss(dest, rhs),
                        _ => unreachable!(),
                    }
                    self.fp_commit(r, dest);
                }
            },
            Op::F64Bin(bop, a, b) => match bop {
                FloatBinOp::Min => self.emit_float_minmax(true, false, res.unwrap(), a, b),
                FloatBinOp::Max => self.emit_float_minmax(true, true, res.unwrap(), a, b),
                FloatBinOp::Copysign => {
                    let r = res.unwrap();
                    let ar = self.fp_read(a, SCRATCH_FP1);
                    let br = self.fp_read(b, SCRATCH_FP2);
                    let d = self.fp_write_reg(r);
                    self.asm.movaps_rr(SCRATCH_FP2, br);
                    self.asm.xmm_rip_op(
                        Some(0x66),
                        0x54,
                        SCRATCH_FP2,
                        RelocTarget::Rodata(self.ro.f64_neg),
                    );
                    self.asm.movaps_rr(SCRATCH_FP1, ar);
                    self.asm.xmm_rip_op(
                        Some(0x66),
                        0x54,
                        SCRATCH_FP1,
                        RelocTarget::Rodata(self.ro.f64_abs),
                    );
                    self.asm.orps(SCRATCH_FP1, SCRATCH_FP2);
                    self.asm.movaps_rr(d, SCRATCH_FP1);
                    self.fp_commit(r, d);
                }
                _ => {
                    let r = res.unwrap();
                    let d = self.fp_write_reg(r);
                    let is_comm = matches!(bop, FloatBinOp::Add | FloatBinOp::Mul);
                    let sse_op = match bop {
                        FloatBinOp::Add => 0x58u8,
                        FloatBinOp::Sub => 0x5cu8,
                        FloatBinOp::Mul => 0x59u8,
                        FloatBinOp::Div => 0x5eu8,
                        _ => unreachable!(),
                    };
                    match (self.loc(a), self.loc(b)) {
                        (_, Loc::Spill(boff)) => {
                            let m = Mem::base_disp(Gp::Rsp, boff);
                            if self.isa.has_avx2 {
                                let ar = self.fp_read(a, SCRATCH_FP1);
                                match bop {
                                    FloatBinOp::Add => self.asm.vaddsd_xxm(d, ar, m),
                                    FloatBinOp::Sub => self.asm.vsubsd_xxm(d, ar, m),
                                    FloatBinOp::Mul => self.asm.vmulsd_xxm(d, ar, m),
                                    FloatBinOp::Div => self.asm.vdivsd_xxm(d, ar, m),
                                    _ => unreachable!(),
                                }
                            } else {
                                let ar = self.fp_read(a, d);
                                self.asm.movaps_rr(d, ar);
                                match bop {
                                    FloatBinOp::Add => self.asm.addsd_xm(d, m),
                                    FloatBinOp::Sub => self.asm.subsd_xm(d, m),
                                    FloatBinOp::Mul => self.asm.mulsd_xm(d, m),
                                    FloatBinOp::Div => self.asm.divsd_xm(d, m),
                                    _ => unreachable!(),
                                }
                            }
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                        (Loc::Spill(aoff), Loc::Xmm(bx)) if is_comm => {
                            let m = Mem::base_disp(Gp::Rsp, aoff);
                            if self.isa.has_avx2 {
                                match bop {
                                    FloatBinOp::Add => self.asm.vaddsd_xxm(d, bx, m),
                                    FloatBinOp::Mul => self.asm.vmulsd_xxm(d, bx, m),
                                    _ => unreachable!(),
                                }
                            } else {
                                self.asm.movaps_rr(d, bx);
                                match bop {
                                    FloatBinOp::Add => self.asm.addsd_xm(d, m),
                                    FloatBinOp::Mul => self.asm.mulsd_xm(d, m),
                                    _ => unreachable!(),
                                }
                            }
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                        (_, Loc::Remat(RematConst::F64(bits))) if bits != 0 => {
                            let ar = self.fp_read(a, d);
                            self.asm.movaps_rr(d, ar);
                            let loff = self.asm.intern_f64(bits);
                            self.asm.xmm_rip_op(
                                Some(0xf2),
                                sse_op,
                                d,
                                RelocTarget::LocalRodata(loff),
                            );
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                        (Loc::Remat(RematConst::F64(bits)), Loc::Xmm(bx))
                            if is_comm && bits != 0 =>
                        {
                            self.asm.movaps_rr(d, bx);
                            let loff = self.asm.intern_f64(bits);
                            self.asm.xmm_rip_op(
                                Some(0xf2),
                                sse_op,
                                d,
                                RelocTarget::LocalRodata(loff),
                            );
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                        _ => {}
                    }
                    let ar = self.fp_read(a, SCRATCH_FP1);
                    let br = self.fp_read(b, SCRATCH_FP2);
                    if self.isa.has_avx2 {
                        match bop {
                            FloatBinOp::Add => self.asm.vaddsd_xxx(d, ar, br),
                            FloatBinOp::Sub => self.asm.vsubsd_xxx(d, ar, br),
                            FloatBinOp::Mul => self.asm.vmulsd_xxx(d, ar, br),
                            FloatBinOp::Div => self.asm.vdivsd_xxx(d, ar, br),
                            _ => unreachable!(),
                        }
                        self.fp_commit(r, d);
                        return Ok(());
                    }
                    let (dest, rhs) = if d == br && d != ar {
                        if is_comm {
                            (d, ar)
                        } else {
                            self.asm.movaps_rr(SCRATCH_FP2, br);
                            self.asm.movaps_rr(d, ar);
                            (d, SCRATCH_FP2)
                        }
                    } else {
                        self.asm.movaps_rr(d, ar);
                        (d, br)
                    };
                    match bop {
                        FloatBinOp::Add => self.asm.addsd(dest, rhs),
                        FloatBinOp::Sub => self.asm.subsd(dest, rhs),
                        FloatBinOp::Mul => self.asm.mulsd(dest, rhs),
                        FloatBinOp::Div => self.asm.divsd(dest, rhs),
                        _ => unreachable!(),
                    }
                    self.fp_commit(r, dest);
                }
            },
            Op::F32DemoteF64(a) => {
                let r = res.unwrap();
                let ar = self.fp_read(a, SCRATCH_FP1);
                let d = self.fp_write_reg(r);
                if d != ar {
                    self.asm.xorps(d, d);
                }
                self.asm.cvtsd2ss(d, ar);
                self.fp_commit(r, d);
            }
            Op::F64PromoteF32(a) => {
                let r = res.unwrap();
                let ar = self.fp_read(a, SCRATCH_FP1);
                let d = self.fp_write_reg(r);
                if d != ar {
                    self.asm.xorps(d, d);
                }
                self.asm.cvtss2sd(d, ar);
                self.fp_commit(r, d);
            }
            Op::F32ConvertI32S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                self.asm.xorps(d, d);
                self.asm.cvtsi2ss(false, d, ar);
                self.fp_commit(r, d);
            }
            Op::F32ConvertI32U(a) => {
                // `I32` values are zero-extended to 64-bit, so 64-bit signed cvt is exact for u32!
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                self.asm.xorps(d, d);
                self.asm.cvtsi2ss(true, d, ar);
                self.fp_commit(r, d);
            }
            Op::F32ConvertI64S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                self.asm.xorps(d, d);
                self.asm.cvtsi2ss(true, d, ar);
                self.fp_commit(r, d);
            }
            Op::F32ConvertI64U(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                let lbl_hi = self.asm.new_label();
                let lbl_done = self.asm.new_label();
                self.asm.xorps(d, d);
                self.asm.test_rr(true, ar, ar);
                self.asm.jcc(Cond::S, lbl_hi);
                self.asm.cvtsi2ss(true, d, ar);
                self.asm.jmp(lbl_done);
                self.asm.bind(lbl_hi);
                // Capture original bit 0 in `SCRATCH_GP2` BEFORE shifting `SCRATCH_GP1` (which may alias `ar` when spilled!).
                self.asm.mov_rr(true, SCRATCH_GP2, ar);
                self.asm.and_ri(false, SCRATCH_GP2, 1);
                self.asm.mov_rr(true, SCRATCH_GP1, ar);
                self.asm.shr_imm(true, SCRATCH_GP1, 1);
                self.asm.or_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                self.asm.cvtsi2ss(true, d, SCRATCH_GP1);
                self.asm.addss(d, d);
                self.asm.bind(lbl_done);
                self.fp_commit(r, d);
            }
            Op::F64ConvertI32S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                self.asm.xorps(d, d);
                self.asm.cvtsi2sd(false, d, ar);
                self.fp_commit(r, d);
            }
            Op::F64ConvertI32U(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                self.asm.xorps(d, d);
                self.asm.cvtsi2sd(true, d, ar);
                self.fp_commit(r, d);
            }
            Op::F64ConvertI64S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                self.asm.xorps(d, d);
                self.asm.cvtsi2sd(true, d, ar);
                self.fp_commit(r, d);
            }
            Op::F64ConvertI64U(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                let lbl_hi = self.asm.new_label();
                let lbl_done = self.asm.new_label();
                self.asm.xorps(d, d);
                self.asm.test_rr(true, ar, ar);
                self.asm.jcc(Cond::S, lbl_hi);
                self.asm.cvtsi2sd(true, d, ar);
                self.asm.jmp(lbl_done);
                self.asm.bind(lbl_hi);
                // Capture original bit 0 in `SCRATCH_GP2` BEFORE shifting `SCRATCH_GP1` (which may alias `ar` when spilled!).
                self.asm.mov_rr(true, SCRATCH_GP2, ar);
                self.asm.and_ri(false, SCRATCH_GP2, 1);
                self.asm.mov_rr(true, SCRATCH_GP1, ar);
                self.asm.shr_imm(true, SCRATCH_GP1, 1);
                self.asm.or_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                self.asm.cvtsi2sd(true, d, SCRATCH_GP1);
                self.asm.addsd(d, d);
                self.asm.bind(lbl_done);
                self.fp_commit(r, d);
            }
            Op::I32ReinterpretF32(a) => {
                let r = res.unwrap();
                let ar = self.fp_read(a, SCRATCH_FP1);
                let d = self.gp_write_reg(r);
                self.asm.movd_rx(d, ar);
                self.gp_commit(r, d);
            }
            Op::I64ReinterpretF64(a) => {
                let r = res.unwrap();
                let ar = self.fp_read(a, SCRATCH_FP1);
                let d = self.gp_write_reg(r);
                self.asm.movq_rx(d, ar);
                self.gp_commit(r, d);
            }
            Op::F32ReinterpretI32(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                self.asm.movd_xr(d, ar);
                self.fp_commit(r, d);
            }
            Op::F64ReinterpretI64(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                self.asm.movq_xr(d, ar);
                self.fp_commit(r, d);
            }
            Op::Trunc(top, a) => {
                let r = res.unwrap();
                let ar = self.fp_read(a, SCRATCH_FP1);
                self.asm.movaps_rr(SCRATCH_FP1, ar);
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_TRUNC_BASE + top as u32));
                if top.can_trap() {
                    let prop = self.trap_prop_lbl();
                    self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                    self.asm.jcc(Cond::Ne, prop);
                }
                self.gp_commit(r, Gp::Rax);
            }
            Op::Select { cond, a, b } => {
                let r = res.unwrap();
                let ty = self.ty(r);
                let cond_in_gp = matches!(self.loc(cond), Loc::Gp(_));
                let cond_flags_live = cond_in_gp
                    && prev_flags
                        == Some(LiveFlags::IntRI {
                            is64: false,
                            a: cond,
                            imm: 0,
                        });
                let cr = self.gp_read(cond, SCRATCH_GP2);
                if ty.is_fp() {
                    let ar = self.fp_read(a, SCRATCH_FP1);
                    let br = self.fp_read(b, SCRATCH_FP2);
                    let d = self.fp_write_reg(r);
                    let lbl_use_a = self.asm.new_label();
                    let lbl_done = self.asm.new_label();
                    if !cond_flags_live {
                        self.asm.test_rr(false, cr, cr);
                    }
                    self.asm.jcc(Cond::Ne, lbl_use_a);
                    self.asm.movaps_rr(d, br);
                    self.asm.jmp(lbl_done);
                    self.asm.bind(lbl_use_a);
                    self.asm.movaps_rr(d, ar);
                    self.asm.bind(lbl_done);
                    self.fp_commit(r, d);
                    if cond_in_gp {
                        self.live_flags = Some(LiveFlags::IntRI {
                            is64: false,
                            a: cond,
                            imm: 0,
                        });
                    }
                } else {
                    let is64 = ty == Ty::I64;
                    let d = self.gp_write_reg(r);
                    let preserve_cond_flags = cond_in_gp && self.loc(r) != Loc::Gp(cr);
                    // Branchless `cmovcc` for ALL GP `Select`s (register, spill, or rematerialized const).
                    // Avoids emitting a taken branch inside hot inner loops (e.g. `i != 0 ? i - 1 : 0`).
                    if cr != SCRATCH_GP2 {
                        let a_is_zero = matches!(
                            self.loc(a),
                            Loc::Remat(RematConst::I32(0) | RematConst::I64(0))
                        );
                        let b_is_zero = matches!(
                            self.loc(b),
                            Loc::Remat(RematConst::I32(0) | RematConst::I64(0))
                        );
                        if self.loc(a) == Loc::Gp(d) && b_is_zero {
                            if cond_flags_live {
                                self.asm.mov_ri32_preserve_flags(SCRATCH_GP2, 0);
                            } else {
                                self.asm.xor_rr(false, SCRATCH_GP2, SCRATCH_GP2);
                                self.asm.test_rr(false, cr, cr);
                            }
                            self.asm.cmovcc(Cond::E, is64, d, SCRATCH_GP2);
                            self.gp_commit(r, d);
                            if preserve_cond_flags {
                                self.live_flags = Some(LiveFlags::IntRI {
                                    is64: false,
                                    a: cond,
                                    imm: 0,
                                });
                            }
                            return Ok(());
                        }
                        if self.loc(b) == Loc::Gp(d) && a_is_zero {
                            if cond_flags_live {
                                self.asm.mov_ri32_preserve_flags(SCRATCH_GP2, 0);
                            } else {
                                self.asm.xor_rr(false, SCRATCH_GP2, SCRATCH_GP2);
                                self.asm.test_rr(false, cr, cr);
                            }
                            self.asm.cmovcc(Cond::Ne, is64, d, SCRATCH_GP2);
                            self.gp_commit(r, d);
                            if preserve_cond_flags {
                                self.live_flags = Some(LiveFlags::IntRI {
                                    is64: false,
                                    a: cond,
                                    imm: 0,
                                });
                            }
                            return Ok(());
                        }
                    }
                    if !cond_flags_live {
                        self.asm.test_rr(false, cr, cr);
                    }
                    if self.loc(a) == Loc::Gp(d) {
                        let br = self.gp_read_preserve_flags(b, SCRATCH_GP2);
                        self.asm.cmovcc(Cond::E, is64, d, br);
                    } else if self.loc(b) == Loc::Gp(d) {
                        let ar = self.gp_read_preserve_flags(a, SCRATCH_GP2);
                        self.asm.cmovcc(Cond::Ne, is64, d, ar);
                    } else {
                        let ar = self.gp_read_preserve_flags(a, SCRATCH_GP2);
                        let br = self.gp_read_preserve_flags(b, d);
                        if br != d {
                            self.asm.mov_rr(is64, d, br);
                        }
                        self.asm.cmovcc(Cond::Ne, is64, d, ar);
                    }
                    self.gp_commit(r, d);
                    if preserve_cond_flags {
                        self.live_flags = Some(LiveFlags::IntRI {
                            is64: false,
                            a: cond,
                            imm: 0,
                        });
                    }
                }
            }
            Op::CmpSelect { kind, a, b, tv, fv } => {
                let r = res.unwrap();
                let ty = self.ty(r);
                // Emit comparison flags for `kind` (reusing live integer RFLAGS when identical/swapped).
                let emit_cmp_flags = |l: &mut Lower| -> (Cond, Option<CmpOp>, Option<LiveFlags>) {
                    match kind {
                        CmpBranchKind::I32(cop) => {
                            if prev_flags == Some(LiveFlags::IntRR { is64: false, a, b }) {
                                return (cmp_to_cond(cop), None, prev_flags);
                            }
                            if prev_flags
                                == Some(LiveFlags::IntRR {
                                    is64: false,
                                    a: b,
                                    b: a,
                                })
                            {
                                return (cmp_to_cond(cop.swap()), None, prev_flags);
                            }
                            l.emit_cmp_vals(false, a, b);
                            (
                                cmp_to_cond(cop),
                                None,
                                Some(LiveFlags::IntRR { is64: false, a, b }),
                            )
                        }
                        CmpBranchKind::I32Imm(cop, imm) => {
                            if prev_flags
                                == Some(LiveFlags::IntRI {
                                    is64: false,
                                    a,
                                    imm,
                                })
                            {
                                return (cmp_to_cond(cop), None, prev_flags);
                            }
                            l.emit_cmp_imm(false, a, imm);
                            (
                                cmp_to_cond(cop),
                                None,
                                Some(LiveFlags::IntRI {
                                    is64: false,
                                    a,
                                    imm,
                                }),
                            )
                        }
                        CmpBranchKind::I64(cop) => {
                            if prev_flags == Some(LiveFlags::IntRR { is64: true, a, b }) {
                                return (cmp_to_cond(cop), None, prev_flags);
                            }
                            if prev_flags
                                == Some(LiveFlags::IntRR {
                                    is64: true,
                                    a: b,
                                    b: a,
                                })
                            {
                                return (cmp_to_cond(cop.swap()), None, prev_flags);
                            }
                            l.emit_cmp_vals(true, a, b);
                            (
                                cmp_to_cond(cop),
                                None,
                                Some(LiveFlags::IntRR { is64: true, a, b }),
                            )
                        }
                        CmpBranchKind::I64Imm(cop, imm) => {
                            if prev_flags == Some(LiveFlags::IntRI { is64: true, a, imm }) {
                                return (cmp_to_cond(cop), None, prev_flags);
                            }
                            l.emit_cmp_imm(true, a, imm);
                            (
                                cmp_to_cond(cop),
                                None,
                                Some(LiveFlags::IntRI { is64: true, a, imm }),
                            )
                        }
                        CmpBranchKind::F32(cop) | CmpBranchKind::F64(cop) => {
                            let is64 = matches!(kind, CmpBranchKind::F64(_));
                            let (c, eq_ne) = match cop {
                                CmpOp::GtS => {
                                    let ar = l.fp_read(a, SCRATCH_FP1);
                                    l.emit_ucomi_rhs(is64, ar, b);
                                    (Cond::A, None)
                                }
                                CmpOp::GeS => {
                                    let ar = l.fp_read(a, SCRATCH_FP1);
                                    l.emit_ucomi_rhs(is64, ar, b);
                                    (Cond::Ae, None)
                                }
                                CmpOp::LtS => {
                                    let br = l.fp_read(b, SCRATCH_FP1);
                                    l.emit_ucomi_rhs(is64, br, a);
                                    (Cond::A, None)
                                }
                                CmpOp::LeS => {
                                    let br = l.fp_read(b, SCRATCH_FP1);
                                    l.emit_ucomi_rhs(is64, br, a);
                                    (Cond::Ae, None)
                                }
                                CmpOp::Eq => {
                                    let ar = l.fp_read(a, SCRATCH_FP1);
                                    if a == b {
                                        if is64 {
                                            l.asm.ucomisd(ar, ar);
                                        } else {
                                            l.asm.ucomiss(ar, ar);
                                        }
                                        (Cond::Np, None)
                                    } else {
                                        l.emit_ucomi_rhs(is64, ar, b);
                                        (Cond::E, Some(CmpOp::Eq))
                                    }
                                }
                                CmpOp::Ne => {
                                    let ar = l.fp_read(a, SCRATCH_FP1);
                                    if a == b {
                                        if is64 {
                                            l.asm.ucomisd(ar, ar);
                                        } else {
                                            l.asm.ucomiss(ar, ar);
                                        }
                                        (Cond::P, None)
                                    } else {
                                        l.emit_ucomi_rhs(is64, ar, b);
                                        (Cond::Ne, Some(CmpOp::Ne))
                                    }
                                }
                                _ => unreachable!(),
                            };
                            (c, eq_ne, None)
                        }
                    }
                };
                if !ty.is_fp() {
                    let is64 = ty == Ty::I64;
                    let d = self.gp_write_reg(r);
                    let (cond, fp_eq_ne, next_flags) = emit_cmp_flags(self);
                    // Note: `gp_read_preserve_flags` & `mov` NEVER modify EFLAGS on x86-64 (even for 0)!
                    if let Some(fp_op) = fp_eq_ne {
                        // Unordered-safe branchless FP Eq/Ne select:
                        //   Eq: true iff ZF=1 && PF=0 -> start with fv, cmove tv, cmovp fv
                        //   Ne: true iff ZF=0 || PF=1 -> start with fv, cmovne tv, cmovp tv
                        let tv_reg = if self.loc(tv) == Loc::Gp(d) {
                            self.asm.mov_rr(is64, SCRATCH_GP2, d);
                            SCRATCH_GP2
                        } else {
                            self.gp_read_preserve_flags(tv, SCRATCH_GP2)
                        };
                        let fv_reg = if self.loc(fv) == Loc::Gp(d) {
                            d
                        } else {
                            let fr = self.gp_read_preserve_flags(fv, d);
                            if fr != d {
                                self.asm.mov_rr(is64, d, fr);
                            }
                            fr
                        };
                        if fp_op == CmpOp::Eq {
                            // Need a register holding `fv` for `cmovp` that isn't `d`!
                            let fv_hold = if fv_reg != d {
                                fv_reg
                            } else {
                                // `d` originally held `fv`; save `fv` into `SCRATCH_GP1` if `d != SCRATCH_GP1`!
                                if d != SCRATCH_GP1 {
                                    self.asm.mov_rr(is64, SCRATCH_GP1, d);
                                    SCRATCH_GP1
                                } else {
                                    // `dst` is spilled (`d == SCRATCH_GP1`), reload `fv` via stack isn't clobbered by cmov.
                                    let lbl_f = self.asm.new_label();
                                    self.asm.jcc(Cond::P, lbl_f);
                                    self.asm.cmovcc(Cond::E, is64, d, tv_reg);
                                    self.asm.bind(lbl_f);
                                    self.gp_commit(r, d);
                                    return Ok(());
                                }
                            };
                            self.asm.cmovcc(Cond::E, is64, d, tv_reg);
                            self.asm.cmovcc(Cond::P, is64, d, fv_hold);
                        } else {
                            self.asm.cmovcc(Cond::Ne, is64, d, tv_reg);
                            self.asm.cmovcc(Cond::P, is64, d, tv_reg);
                        }
                    } else if matches!(
                        (self.loc(tv), self.loc(fv)),
                        (
                            Loc::Remat(RematConst::I32(1) | RematConst::I64(1)),
                            Loc::Remat(RematConst::I32(0) | RematConst::I64(0))
                        )
                    ) {
                        self.asm.setcc(cond, d);
                        self.asm.movzx_rr8(d, d);
                    } else if matches!(
                        (self.loc(tv), self.loc(fv)),
                        (
                            Loc::Remat(RematConst::I32(0) | RematConst::I64(0)),
                            Loc::Remat(RematConst::I32(1) | RematConst::I64(1))
                        )
                    ) {
                        self.asm.setcc(cond.invert(), d);
                        self.asm.movzx_rr8(d, d);
                    } else if self.loc(tv) == Loc::Gp(d) {
                        let fv_reg = self.gp_read_preserve_flags(fv, SCRATCH_GP2);
                        self.asm.cmovcc(cond.invert(), is64, d, fv_reg);
                    } else if self.loc(fv) == Loc::Gp(d) {
                        let tv_reg = self.gp_read_preserve_flags(tv, SCRATCH_GP2);
                        self.asm.cmovcc(cond, is64, d, tv_reg);
                    } else {
                        let tv_reg = self.gp_read_preserve_flags(tv, SCRATCH_GP2);
                        let fr = self.gp_read_preserve_flags(fv, d);
                        if fr != d {
                            self.asm.mov_rr(is64, d, fr);
                        }
                        self.asm.cmovcc(cond, is64, d, tv_reg);
                    }
                    self.gp_commit(r, d);
                    self.live_flags = next_flags;
                } else {
                    // Bit-exact branchless SSE2 `minss`/`maxss`/`minsd`/`maxsd` fast path:
                    // On x86-64, `MIN(dst, src)` computes `if dst < src { dst } else { src }` and
                    // `MAX(dst, src)` computes `if dst > src { dst } else { src }`, returning `src`
                    // unchanged whenever either operand is NaN or they compare equal (`±0.0`). Thus:
                    //   select(tv, fv, tv < fv) / select(tv, fv, fv > tv) === MIN(tv, fv)
                    //   select(tv, fv, tv > fv) / select(tv, fv, fv < tv) === MAX(tv, fv)
                    // bit-for-bit across all 2^32 / 2^64 bit patterns (including NaN payloads and ±0.0).
                    // For non-strict `<=` / `>=`, equality can only differ in bit pattern for `+0.0 == -0.0`,
                    // so `select(tv, fv, tv <= fv)` === `MIN(tv, fv)` and `select(tv, fv, tv >= fv)` === `MAX(tv, fv)`
                    // are also 100% bit-exact whenever either `tv` or `fv` is a non-zero, non-NaN constant.
                    let sse_minmax: Option<(bool, bool)> = match (ty, kind) {
                        (Ty::F32, CmpBranchKind::F32(CmpOp::LtS)) if a == tv && b == fv => {
                            Some((false, false))
                        }
                        (Ty::F32, CmpBranchKind::F32(CmpOp::GtS)) if a == fv && b == tv => {
                            Some((false, false))
                        }
                        (Ty::F32, CmpBranchKind::F32(CmpOp::GtS)) if a == tv && b == fv => {
                            Some((false, true))
                        }
                        (Ty::F32, CmpBranchKind::F32(CmpOp::LtS)) if a == fv && b == tv => {
                            Some((false, true))
                        }
                        (Ty::F64, CmpBranchKind::F64(CmpOp::LtS)) if a == tv && b == fv => {
                            Some((true, false))
                        }
                        (Ty::F64, CmpBranchKind::F64(CmpOp::GtS)) if a == fv && b == tv => {
                            Some((true, false))
                        }
                        (Ty::F64, CmpBranchKind::F64(CmpOp::GtS)) if a == tv && b == fv => {
                            Some((true, true))
                        }
                        (Ty::F64, CmpBranchKind::F64(CmpOp::LtS)) if a == fv && b == tv => {
                            Some((true, true))
                        }
                        (Ty::F32, CmpBranchKind::F32(CmpOp::LeS))
                            if a == tv
                                && b == fv
                                && (self.is_nonzero_non_nan_fp_const(tv)
                                    || self.is_nonzero_non_nan_fp_const(fv)) =>
                        {
                            Some((false, false))
                        }
                        (Ty::F32, CmpBranchKind::F32(CmpOp::GeS))
                            if a == fv
                                && b == tv
                                && (self.is_nonzero_non_nan_fp_const(tv)
                                    || self.is_nonzero_non_nan_fp_const(fv)) =>
                        {
                            Some((false, false))
                        }
                        (Ty::F32, CmpBranchKind::F32(CmpOp::GeS))
                            if a == tv
                                && b == fv
                                && (self.is_nonzero_non_nan_fp_const(tv)
                                    || self.is_nonzero_non_nan_fp_const(fv)) =>
                        {
                            Some((false, true))
                        }
                        (Ty::F32, CmpBranchKind::F32(CmpOp::LeS))
                            if a == fv
                                && b == tv
                                && (self.is_nonzero_non_nan_fp_const(tv)
                                    || self.is_nonzero_non_nan_fp_const(fv)) =>
                        {
                            Some((false, true))
                        }
                        (Ty::F64, CmpBranchKind::F64(CmpOp::LeS))
                            if a == tv
                                && b == fv
                                && (self.is_nonzero_non_nan_fp_const(tv)
                                    || self.is_nonzero_non_nan_fp_const(fv)) =>
                        {
                            Some((true, false))
                        }
                        (Ty::F64, CmpBranchKind::F64(CmpOp::GeS))
                            if a == fv
                                && b == tv
                                && (self.is_nonzero_non_nan_fp_const(tv)
                                    || self.is_nonzero_non_nan_fp_const(fv)) =>
                        {
                            Some((true, false))
                        }
                        (Ty::F64, CmpBranchKind::F64(CmpOp::GeS))
                            if a == tv
                                && b == fv
                                && (self.is_nonzero_non_nan_fp_const(tv)
                                    || self.is_nonzero_non_nan_fp_const(fv)) =>
                        {
                            Some((true, true))
                        }
                        (Ty::F64, CmpBranchKind::F64(CmpOp::LeS))
                            if a == fv
                                && b == tv
                                && (self.is_nonzero_non_nan_fp_const(tv)
                                    || self.is_nonzero_non_nan_fp_const(fv)) =>
                        {
                            Some((true, true))
                        }
                        _ => None,
                    };
                    if let Some((is64, is_max)) = sse_minmax {
                        let d = self.fp_write_reg(r);
                        let emit_rr = |asm: &mut Asm, dst: Xmm, src: Xmm| match (is64, is_max) {
                            (false, false) => asm.minss(dst, src),
                            (false, true) => asm.maxss(dst, src),
                            (true, false) => asm.minsd(dst, src),
                            (true, true) => asm.maxsd(dst, src),
                        };
                        if self.loc(fv) == Loc::Xmm(d) && self.loc(tv) != Loc::Xmm(d) {
                            // Preserve `fv` in SCRATCH_FP2 before overwriting `d` with `tv`.
                            self.asm.movaps_rr(SCRATCH_FP2, d);
                            let tr = self.fp_read(tv, d);
                            if tr != d {
                                self.asm.movaps_rr(d, tr);
                            }
                            emit_rr(&mut self.asm, d, SCRATCH_FP2);
                        } else {
                            let tr = self.fp_read(tv, d);
                            if tr != d {
                                self.asm.movaps_rr(d, tr);
                            }
                            match self.loc(fv) {
                                Loc::Spill(off) => {
                                    let m = Mem::base_disp(Gp::Rsp, off);
                                    match (is64, is_max) {
                                        (false, false) => self.asm.minss_xm(d, m),
                                        (false, true) => self.asm.maxss_xm(d, m),
                                        (true, false) => self.asm.minsd_xm(d, m),
                                        (true, true) => self.asm.maxsd_xm(d, m),
                                    }
                                }
                                Loc::Remat(RematConst::F32(bits)) if !is64 && bits != 0 => {
                                    let loff = self.asm.intern_f32(bits);
                                    self.asm.xmm_rip_op(
                                        Some(0xf3),
                                        if is_max { 0x5f } else { 0x5d },
                                        d,
                                        RelocTarget::LocalRodata(loff),
                                    );
                                }
                                Loc::Remat(RematConst::F64(bits)) if is64 && bits != 0 => {
                                    let loff = self.asm.intern_f64(bits);
                                    self.asm.xmm_rip_op(
                                        Some(0xf2),
                                        if is_max { 0x5f } else { 0x5d },
                                        d,
                                        RelocTarget::LocalRodata(loff),
                                    );
                                }
                                _ => {
                                    let fr = self.fp_read(fv, SCRATCH_FP2);
                                    emit_rr(&mut self.asm, d, fr);
                                }
                            }
                        }
                        self.fp_commit(r, d);
                        return Ok(());
                    }
                    let d = self.fp_write_reg(r);
                    let (cond, fp_eq_ne, _) = emit_cmp_flags(self);
                    let lbl_use_tv = self.asm.new_label();
                    let lbl_done = self.asm.new_label();
                    let tv_same = self.loc(tv) == Loc::Xmm(d);
                    let fv_same = self.loc(fv) == Loc::Xmm(d);
                    if fp_eq_ne.is_none() && fv_same {
                        // `d` already holds `fv`! Only overwrite with `tv` if condition is true.
                        self.asm.jcc(cond.invert(), lbl_done);
                        let tr = self.fp_read(tv, d);
                        if tr != d {
                            self.asm.movaps_rr(d, tr);
                        }
                        self.asm.bind(lbl_done);
                    } else if fp_eq_ne.is_none() {
                        // SSE `movaps`/`movss`/`movsd`/`xorps` NEVER modify EFLAGS on x86-64:
                        // preload `tv` into `d` (unless `tv_same`), skip `fv` with a single `jcc` (zero `jmp`!).
                        if !tv_same {
                            let tr = self.fp_read(tv, d);
                            if tr != d {
                                self.asm.movaps_rr(d, tr);
                            }
                        }
                        self.asm.jcc(cond, lbl_done);
                        let fr = self.fp_read(fv, d);
                        if fr != d {
                            self.asm.movaps_rr(d, fr);
                        }
                        self.asm.bind(lbl_done);
                    } else {
                        match fp_eq_ne {
                            Some(CmpOp::Eq) => {
                                let lbl_fv = self.asm.new_label();
                                self.asm.jcc(Cond::P, lbl_fv);
                                self.asm.jcc(Cond::E, lbl_use_tv);
                                self.asm.bind(lbl_fv);
                            }
                            Some(CmpOp::Ne) => {
                                self.asm.jcc(Cond::P, lbl_use_tv);
                                self.asm.jcc(Cond::Ne, lbl_use_tv);
                            }
                            _ => {
                                self.asm.jcc(cond, lbl_use_tv);
                            }
                        }
                        let fr = self.fp_read(fv, d);
                        if fr != d {
                            self.asm.movaps_rr(d, fr);
                        }
                        self.asm.jmp(lbl_done);
                        self.asm.bind(lbl_use_tv);
                        let tr = self.fp_read(tv, d);
                        if tr != d {
                            self.asm.movaps_rr(d, tr);
                        }
                        self.asm.bind(lbl_done);
                    }
                    self.fp_commit(r, d);
                }
            }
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
                if self.layout.is_store {
                    self.asm.mov_rm(
                        true,
                        Gp::R13,
                        Mem::base_disp(Gp::R15, OFF_MEM_RESERVE_BYTES),
                    );
                    self.asm.mov_rm(true, Gp::R13, Mem::base_disp(Gp::R13, 8));
                    self.asm.mov_rr(true, d, Gp::R13);
                    self.asm.shr_imm(true, d, 16);
                } else if let Some(cap) = self.layout.fixed_mem_bytes {
                    if self.layout.memory64 {
                        self.asm.mov_ri64(d, cap >> 16);
                    } else {
                        self.asm.mov_ri32(d, (cap >> 16) as u32);
                    }
                } else {
                    self.asm.mov_rr(true, d, Gp::R13);
                    self.asm.shr_imm(true, d, 16);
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
            } => {
                let r = res.unwrap();
                self.emit_extra_mem_ptr(mem, addr, offset, kind.bytes());
                self.emit_load_from_mem(r, kind, Mem::base(SCRATCH_GP1));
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
                self.emit_extra_mem_ptr(mem, addr, offset, u64::from(width));
                let m = Mem::base(SCRATCH_GP1);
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
                } else {
                    let desc_off = self.layout.mem_desc_off(mem);
                    self.asm
                        .mov_rm(true, d, Mem::base_disp(Gp::R15, desc_off + 8));
                }
                self.asm.shr_imm(true, d, 16);
                self.gp_commit(r, d);
            }
            Op::MemGrowIdx { mem, delta } => {
                let r = res.unwrap();
                let desc_off = self.layout.mem_desc_off(mem);
                let is64 = self.layout.mem_is64(mem);
                let dr = self.gp_read(delta, Gp::Rdi);
                if is64 {
                    if dr != Gp::Rdi {
                        self.asm.mov_rr(true, Gp::Rdi, dr);
                    }
                } else {
                    self.asm.mov_rr(false, Gp::Rdi, dr);
                }
                self.asm.mov_ri32(Gp::Rsi, desc_off as u32);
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
            Op::MemByteSum {
                base,
                count,
                offset,
            } => {
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                let br = self.gp_read(base, SCRATCH_GP1);
                if br != SCRATCH_GP1 {
                    self.asm.mov_rr(false, SCRATCH_GP1, br);
                }
                let cr = self.gp_read(count, SCRATCH_GP2);
                if cr != SCRATCH_GP2 {
                    self.asm.mov_rr(false, SCRATCH_GP2, cr);
                }
                let lbl_zero = self.asm.new_label();
                let lbl_done = self.asm.new_label();
                self.asm.test_rr(false, SCRATCH_GP2, SCRATCH_GP2);
                self.asm.jcc(Cond::E, lbl_zero);

                // Compute `SCRATCH_GP1 = R14 + base + offset`, `SCRATCH_GP2 = SCRATCH_GP1 + count`.
                if offset != 0 {
                    if let Ok(disp) = i32::try_from(offset) {
                        self.asm
                            .lea(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP1, disp));
                    } else {
                        self.asm.movq_xr(SCRATCH_FP1, SCRATCH_GP2);
                        self.asm.mov_ri64(SCRATCH_GP2, offset);
                        self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                        self.asm.movq_rx(SCRATCH_GP2, SCRATCH_FP1);
                    }
                }
                self.asm.add_rr(true, SCRATCH_GP1, Gp::R14);
                self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1);

                // Preserve `Xmm0` in `ctx->scratch_v128` (16B) so we have a dedicated zero vector register.
                self.asm
                    .movdqu_mx(Mem::base_disp(Gp::R15, super::OFF_SCRATCH_V128), Xmm::Xmm0);

                if self.isa.has_avx512 {
                    self.asm.vpxord_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm0);
                    self.asm.vpxord_zzz(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP1);
                    let lbl_loop128 = self.asm.new_label();
                    let lbl_after128 = self.asm.new_label();
                    let lbl_after64 = self.asm.new_label();
                    let lbl_after32 = self.asm.new_label();
                    let lbl_after16 = self.asm.new_label();

                    // 128-byte unrolled AVX-512 main loop (`cur <= end - 128`).
                    self.asm.sub_ri(true, SCRATCH_GP2, 128);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::A, lbl_after128);
                    self.asm.mark_align32(lbl_loop128);
                    self.asm.bind(lbl_loop128);
                    self.asm
                        .vpsadbw_zzm(SCRATCH_FP2, Xmm::Xmm0, Mem::base(SCRATCH_GP1));
                    self.asm.vpaddq_zzz(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                    self.asm
                        .vpsadbw_zzm(SCRATCH_FP2, Xmm::Xmm0, Mem::base_disp(SCRATCH_GP1, 64));
                    self.asm.vpaddq_zzz(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                    self.asm.add_ri(true, SCRATCH_GP1, 128);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::Be, lbl_loop128);

                    self.asm.bind(lbl_after128);
                    // Optional 64-byte chunk (`cur <= end - 64`).
                    self.asm.add_ri(true, SCRATCH_GP2, 64);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::A, lbl_after64);
                    self.asm
                        .vpsadbw_zzm(SCRATCH_FP2, Xmm::Xmm0, Mem::base(SCRATCH_GP1));
                    self.asm.vpaddq_zzz(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                    self.asm.add_ri(true, SCRATCH_GP1, 64);

                    self.asm.bind(lbl_after64);
                    self.asm.vextracti64x4_yz(SCRATCH_FP2, SCRATCH_FP1, 1);
                    self.asm.vpaddq_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);

                    // Optional 32-byte chunk (`cur <= end - 32`).
                    self.asm.add_ri(true, SCRATCH_GP2, 32);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::A, lbl_after32);
                    self.asm
                        .vpsadbw_yym(SCRATCH_FP2, Xmm::Xmm0, Mem::base(SCRATCH_GP1));
                    self.asm.vpaddq_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                    self.asm.add_ri(true, SCRATCH_GP1, 32);

                    self.asm.bind(lbl_after32);
                    self.asm.vextracti128_xy(SCRATCH_FP2, SCRATCH_FP1, 1);
                    self.asm.vzeroupper();
                    self.asm.paddq(SCRATCH_FP1, SCRATCH_FP2);

                    // Optional 16-byte chunk (`cur <= end - 16`).
                    self.asm.add_ri(true, SCRATCH_GP2, 16);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::A, lbl_after16);
                    self.asm.movdqu_xm(SCRATCH_FP2, Mem::base(SCRATCH_GP1));
                    self.asm.psadbw(SCRATCH_FP2, Xmm::Xmm0);
                    self.asm.paddq(SCRATCH_FP1, SCRATCH_FP2);

                    self.asm.bind(lbl_after16);
                } else if self.isa.has_avx2 {
                    self.asm.vpxor_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm0);
                    self.asm.vpxor_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP1);
                    let lbl_loop64 = self.asm.new_label();
                    let lbl_after64 = self.asm.new_label();
                    let lbl_after32 = self.asm.new_label();
                    let lbl_after16 = self.asm.new_label();

                    // 64-byte unrolled AVX2 main loop (`cur <= end - 64`).
                    self.asm.sub_ri(true, SCRATCH_GP2, 64);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::A, lbl_after64);
                    self.asm.mark_align32(lbl_loop64);
                    self.asm.bind(lbl_loop64);
                    self.asm
                        .vpsadbw_yym(SCRATCH_FP2, Xmm::Xmm0, Mem::base(SCRATCH_GP1));
                    self.asm.vpaddq_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                    self.asm
                        .vpsadbw_yym(SCRATCH_FP2, Xmm::Xmm0, Mem::base_disp(SCRATCH_GP1, 32));
                    self.asm.vpaddq_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                    self.asm.add_ri(true, SCRATCH_GP1, 64);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::Be, lbl_loop64);

                    self.asm.bind(lbl_after64);
                    // Optional 32-byte chunk (`cur <= end - 32`).
                    self.asm.add_ri(true, SCRATCH_GP2, 32);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::A, lbl_after32);
                    self.asm
                        .vpsadbw_yym(SCRATCH_FP2, Xmm::Xmm0, Mem::base(SCRATCH_GP1));
                    self.asm.vpaddq_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                    self.asm.add_ri(true, SCRATCH_GP1, 32);

                    self.asm.bind(lbl_after32);
                    self.asm.vextracti128_xy(SCRATCH_FP2, SCRATCH_FP1, 1);
                    self.asm.vzeroupper();
                    self.asm.paddq(SCRATCH_FP1, SCRATCH_FP2);

                    // Optional 16-byte chunk (`cur <= end - 16`; `Xmm0` lower 128 bits are still 0).
                    self.asm.add_ri(true, SCRATCH_GP2, 16);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::A, lbl_after16);
                    self.asm.movdqu_xm(SCRATCH_FP2, Mem::base(SCRATCH_GP1));
                    self.asm.psadbw(SCRATCH_FP2, Xmm::Xmm0);
                    self.asm.paddq(SCRATCH_FP1, SCRATCH_FP2);

                    self.asm.bind(lbl_after16);
                } else {
                    self.asm.pxor(Xmm::Xmm0, Xmm::Xmm0);
                    self.asm.pxor(SCRATCH_FP1, SCRATCH_FP1);
                    let lbl_loop16 = self.asm.new_label();
                    self.asm.mark_align32(lbl_loop16);
                    self.asm.bind(lbl_loop16);
                    self.asm.movdqu_xm(SCRATCH_FP2, Mem::base(SCRATCH_GP1));
                    self.asm.psadbw(SCRATCH_FP2, Xmm::Xmm0);
                    self.asm.paddq(SCRATCH_FP1, SCRATCH_FP2);
                    self.asm.add_ri(true, SCRATCH_GP1, 16);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::B, lbl_loop16);
                }

                // Restore `Xmm0` and horizontally sum both 64-bit lanes mod `2^32`.
                self.asm
                    .movdqu_xm(Xmm::Xmm0, Mem::base_disp(Gp::R15, super::OFF_SCRATCH_V128));
                self.asm.pshufd(SCRATCH_FP2, SCRATCH_FP1, 0xee);
                self.asm.paddd(SCRATCH_FP1, SCRATCH_FP2);
                self.asm.movd_rx(d, SCRATCH_FP1);
                self.asm.jmp(lbl_done);

                self.asm.bind(lbl_zero);
                self.asm.xor_rr(false, d, d);
                self.asm.bind(lbl_done);
                self.gp_commit(r, d);
            }
            Op::MemByteBlur3Div {
                base,
                count,
                src_off,
                dst_off,
                divisor,
            } => {
                let delta = i32::try_from(dst_off as i128 - src_off as i128)
                    .map_err(|_| "x64: MemByteBlur3Div delta exceeds i32")?;
                let br = self.gp_read(base, SCRATCH_GP1);
                if br != SCRATCH_GP1 {
                    self.asm.mov_rr(false, SCRATCH_GP1, br);
                }
                let cr = self.gp_read(count, SCRATCH_GP2);
                if cr != SCRATCH_GP2 {
                    self.asm.mov_rr(false, SCRATCH_GP2, cr);
                }
                let lbl_done = self.asm.new_label();
                self.asm.test_rr(false, SCRATCH_GP2, SCRATCH_GP2);
                self.asm.jcc(Cond::E, lbl_done);

                // `SCRATCH_GP1 = R14 + base + src_off`, `SCRATCH_GP2 = SCRATCH_GP1 + count`.
                if src_off != 0 {
                    if let Ok(disp) = i32::try_from(src_off) {
                        self.asm
                            .lea(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP1, disp));
                    } else {
                        self.asm.movq_xr(SCRATCH_FP1, SCRATCH_GP2);
                        self.asm.mov_ri64(SCRATCH_GP2, src_off);
                        self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                        self.asm.movq_rx(SCRATCH_GP2, SCRATCH_FP1);
                    }
                }
                self.asm.add_rr(true, SCRATCH_GP1, Gp::R14);
                self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1);

                let is_pow2 = divisor.is_power_of_two();
                let (magic16, shift16) = if is_pow2 {
                    (0u16, divisor.trailing_zeros() as u8)
                } else {
                    let (m, sh, add) = magic_u(16, u64::from(divisor));
                    debug_assert!(!add);
                    (m as u16, sh as u8)
                };

                // Preserve `Xmm0` in `ctx->scratch_v128` for splatted magic constant.
                if !is_pow2 {
                    self.asm
                        .movdqu_mx(Mem::base_disp(Gp::R15, super::OFF_SCRATCH_V128), Xmm::Xmm0);
                    let mut splat = [0u8; 16];
                    for chunk in splat.as_chunks_mut::<2>().0 {
                        *chunk = magic16.to_le_bytes();
                    }
                    let loff = self.asm.add_local_rodata(16, &splat);
                    self.asm
                        .movdqu_rip(Xmm::Xmm0, RelocTarget::LocalRodata(loff));
                }

                if self.isa.has_avx2 {
                    if !is_pow2 {
                        self.asm.vpbroadcastw_yx(Xmm::Xmm0, Xmm::Xmm0);
                    }
                    let lbl_loop16 = self.asm.new_label();
                    self.asm.mark_align32(lbl_loop16);
                    self.asm.bind(lbl_loop16);
                    self.asm.vpmovzxbw_ym(SCRATCH_FP1, Mem::base(SCRATCH_GP1));
                    self.asm
                        .vpmovzxbw_ym(SCRATCH_FP2, Mem::base_disp(SCRATCH_GP1, 1));
                    self.asm.vpaddw_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                    self.asm
                        .vpmovzxbw_ym(SCRATCH_FP2, Mem::base_disp(SCRATCH_GP1, 2));
                    self.asm.vpaddw_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                    if !is_pow2 {
                        self.asm.vpmulhuw_yyy(SCRATCH_FP1, SCRATCH_FP1, Xmm::Xmm0);
                    }
                    if shift16 > 0 {
                        self.asm.vpsrlw_yyi(SCRATCH_FP1, SCRATCH_FP1, shift16);
                    }
                    self.asm
                        .vpackuswb_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP1);
                    self.asm.vpermq_yyi(SCRATCH_FP1, SCRATCH_FP1, 0xd8);
                    self.asm
                        .vmovdqu_mx(Mem::base_disp(SCRATCH_GP1, delta), SCRATCH_FP1);
                    self.asm.add_ri(true, SCRATCH_GP1, 16);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::B, lbl_loop16);
                    self.asm.vzeroupper();
                } else {
                    // Portable SSE4.1 (x86-64-v2) 8 output bytes/iter fallback!
                    let lbl_loop8 = self.asm.new_label();
                    self.asm.mark_align16(lbl_loop8);
                    self.asm.bind(lbl_loop8);
                    self.asm.pmovzxbw_xm(SCRATCH_FP1, Mem::base(SCRATCH_GP1));
                    self.asm
                        .pmovzxbw_xm(SCRATCH_FP2, Mem::base_disp(SCRATCH_GP1, 1));
                    self.asm.paddw(SCRATCH_FP1, SCRATCH_FP2);
                    self.asm
                        .pmovzxbw_xm(SCRATCH_FP2, Mem::base_disp(SCRATCH_GP1, 2));
                    self.asm.paddw(SCRATCH_FP1, SCRATCH_FP2);
                    if !is_pow2 {
                        self.asm.pmulhuw(SCRATCH_FP1, Xmm::Xmm0);
                    }
                    if shift16 > 0 {
                        self.asm.psrlw_imm(SCRATCH_FP1, shift16);
                    }
                    self.asm.packuswb(SCRATCH_FP1, SCRATCH_FP1);
                    self.asm
                        .movsd_mx(Mem::base_disp(SCRATCH_GP1, delta), SCRATCH_FP1);
                    self.asm.add_ri(true, SCRATCH_GP1, 8);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::B, lbl_loop8);
                }

                if !is_pow2 {
                    self.asm
                        .movdqu_xm(Xmm::Xmm0, Mem::base_disp(Gp::R15, super::OFF_SCRATCH_V128));
                }
                self.asm.bind(lbl_done);
            }
            Op::F64AxpyLoop {
                dst,
                src,
                count,
                scale,
                is_sub,
            } => {
                // Read `scale` into non-allocatable `SCRATCH_FP2` BEFORE clobbering `Xmm0..Xmm2`,
                // and move `(dst, src, count)` into `(Rax, Rdx, Rcx)` via cycle-safe parallel moves.
                let sr_scale = self.fp_read(scale, SCRATCH_FP2);
                if sr_scale != SCRATCH_FP2 {
                    self.asm.movaps_rr(SCRATCH_FP2, sr_scale);
                }
                let moves = [
                    (MoveLoc::Gp(Gp::Rax), MoveLoc::from(self.loc(dst)), Ty::I32),
                    (MoveLoc::Gp(Gp::Rdx), MoveLoc::from(self.loc(src)), Ty::I32),
                    (
                        MoveLoc::Gp(Gp::Rcx),
                        MoveLoc::from(self.loc(count)),
                        Ty::I32,
                    ),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                // Zero-extend 32-bit offsets & count into 64-bit registers.
                self.asm.mov_rr(false, Gp::Rax, Gp::Rax);
                self.asm.mov_rr(false, Gp::Rdx, Gp::Rdx);
                self.asm.mov_rr(false, Gp::Rcx, Gp::Rcx);

                let lbl_done = self.asm.new_label();
                self.asm.test_rr(false, Gp::Rcx, Gp::Rcx);
                self.asm.jcc(Cond::E, lbl_done);

                self.asm.add_rr(true, Gp::Rax, Gp::R14);
                self.asm.add_rr(true, Gp::Rdx, Gp::R14);

                if self.isa.has_avx512 {
                    // 2× unrolled 512-bit AVX-512 main loop (16× f64 = 128 B/iter) + 8 + 4 + scalar tail.
                    self.asm.vbroadcastsd_zx(Xmm::Xmm0, SCRATCH_FP2);
                    let lbl_vec16 = self.asm.new_label();
                    let lbl_vec8 = self.asm.new_label();
                    let lbl_vec4 = self.asm.new_label();
                    let lbl_tail = self.asm.new_label();

                    self.asm.cmp_ri(true, Gp::Rcx, 16);
                    self.asm.jcc(Cond::B, lbl_vec8);

                    self.asm.mark_align32(lbl_vec16);
                    self.asm.bind(lbl_vec16);
                    self.asm
                        .vmulpd_zzm(Xmm::Xmm1, Xmm::Xmm0, Mem::base(Gp::Rdx));
                    self.asm
                        .vmulpd_zzm(Xmm::Xmm2, Xmm::Xmm0, Mem::base_disp(Gp::Rdx, 64));
                    if !is_sub {
                        self.asm
                            .vaddpd_zzm(Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rax));
                        self.asm
                            .vaddpd_zzm(Xmm::Xmm2, Xmm::Xmm2, Mem::base_disp(Gp::Rax, 64));
                    } else {
                        self.asm.vmovupd_zm(SCRATCH_FP1, Mem::base(Gp::Rax));
                        self.asm.vsubpd_zzz(Xmm::Xmm1, SCRATCH_FP1, Xmm::Xmm1);
                        self.asm
                            .vmovupd_zm(SCRATCH_FP1, Mem::base_disp(Gp::Rax, 64));
                        self.asm.vsubpd_zzz(Xmm::Xmm2, SCRATCH_FP1, Xmm::Xmm2);
                    }
                    self.asm.vmovupd_mz(Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.vmovupd_mz(Mem::base_disp(Gp::Rax, 64), Xmm::Xmm2);
                    self.asm.add_ri(true, Gp::Rdx, 128);
                    self.asm.add_ri(true, Gp::Rax, 128);
                    self.asm.sub_ri(true, Gp::Rcx, 16);
                    self.asm.cmp_ri(true, Gp::Rcx, 16);
                    self.asm.jcc(Cond::Ae, lbl_vec16);

                    self.asm.bind(lbl_vec8);
                    self.asm.cmp_ri(true, Gp::Rcx, 8);
                    self.asm.jcc(Cond::B, lbl_vec4);
                    self.asm
                        .vmulpd_zzm(Xmm::Xmm1, Xmm::Xmm0, Mem::base(Gp::Rdx));
                    if !is_sub {
                        self.asm
                            .vaddpd_zzm(Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rax));
                    } else {
                        self.asm.vmovupd_zm(SCRATCH_FP1, Mem::base(Gp::Rax));
                        self.asm.vsubpd_zzz(Xmm::Xmm1, SCRATCH_FP1, Xmm::Xmm1);
                    }
                    self.asm.vmovupd_mz(Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.add_ri(true, Gp::Rdx, 64);
                    self.asm.add_ri(true, Gp::Rax, 64);
                    self.asm.sub_ri(true, Gp::Rcx, 8);

                    self.asm.bind(lbl_vec4);
                    self.asm.cmp_ri(true, Gp::Rcx, 4);
                    self.asm.jcc(Cond::B, lbl_tail);
                    self.asm
                        .vmulpd_yym(Xmm::Xmm1, Xmm::Xmm0, Mem::base(Gp::Rdx));
                    if !is_sub {
                        self.asm
                            .vaddpd_yym(Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rax));
                    } else {
                        self.asm.vmovupd_ym(SCRATCH_FP1, Mem::base(Gp::Rax));
                        self.asm.vsubpd_yyy(Xmm::Xmm1, SCRATCH_FP1, Xmm::Xmm1);
                    }
                    self.asm.vmovupd_my(Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.add_ri(true, Gp::Rdx, 32);
                    self.asm.add_ri(true, Gp::Rax, 32);
                    self.asm.sub_ri(true, Gp::Rcx, 4);

                    self.asm.bind(lbl_tail);
                    self.asm.vzeroupper();
                    self.asm.test_rr(true, Gp::Rcx, Gp::Rcx);
                    self.asm.jcc(Cond::E, lbl_done);
                    let lbl_sc = self.asm.new_label();
                    self.asm.bind(lbl_sc);
                    self.asm.movsd_xm(Xmm::Xmm1, Mem::base(Gp::Rdx));
                    self.asm.vmulsd_xxx(Xmm::Xmm1, Xmm::Xmm1, SCRATCH_FP2);
                    self.asm.movsd_xm(SCRATCH_FP1, Mem::base(Gp::Rax));
                    if !is_sub {
                        self.asm.vaddsd_xxx(Xmm::Xmm1, SCRATCH_FP1, Xmm::Xmm1);
                    } else {
                        self.asm.vsubsd_xxx(Xmm::Xmm1, SCRATCH_FP1, Xmm::Xmm1);
                    }
                    self.asm.movsd_mx(Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.add_ri(true, Gp::Rdx, 8);
                    self.asm.add_ri(true, Gp::Rax, 8);
                    self.asm.sub_ri(true, Gp::Rcx, 1);
                    self.asm.jcc(Cond::Ne, lbl_sc);
                } else if self.isa.has_avx2 {
                    self.asm.vbroadcastsd_yx(Xmm::Xmm0, SCRATCH_FP2);
                    let lbl_vec8 = self.asm.new_label();
                    let lbl_vec4 = self.asm.new_label();
                    let lbl_tail = self.asm.new_label();

                    self.asm.cmp_ri(true, Gp::Rcx, 8);
                    self.asm.jcc(Cond::B, lbl_vec4);

                    self.asm.mark_align32(lbl_vec8);
                    self.asm.bind(lbl_vec8);
                    self.asm
                        .vmulpd_yym(Xmm::Xmm1, Xmm::Xmm0, Mem::base(Gp::Rdx));
                    self.asm
                        .vmulpd_yym(Xmm::Xmm2, Xmm::Xmm0, Mem::base_disp(Gp::Rdx, 32));
                    if !is_sub {
                        self.asm
                            .vaddpd_yym(Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rax));
                        self.asm
                            .vaddpd_yym(Xmm::Xmm2, Xmm::Xmm2, Mem::base_disp(Gp::Rax, 32));
                    } else {
                        self.asm.vmovupd_ym(SCRATCH_FP1, Mem::base(Gp::Rax));
                        self.asm.vsubpd_yyy(Xmm::Xmm1, SCRATCH_FP1, Xmm::Xmm1);
                        self.asm
                            .vmovupd_ym(SCRATCH_FP1, Mem::base_disp(Gp::Rax, 32));
                        self.asm.vsubpd_yyy(Xmm::Xmm2, SCRATCH_FP1, Xmm::Xmm2);
                    }
                    self.asm.vmovupd_my(Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.vmovupd_my(Mem::base_disp(Gp::Rax, 32), Xmm::Xmm2);
                    self.asm.add_ri(true, Gp::Rdx, 64);
                    self.asm.add_ri(true, Gp::Rax, 64);
                    self.asm.sub_ri(true, Gp::Rcx, 8);
                    self.asm.cmp_ri(true, Gp::Rcx, 8);
                    self.asm.jcc(Cond::Ae, lbl_vec8);

                    self.asm.bind(lbl_vec4);
                    self.asm.cmp_ri(true, Gp::Rcx, 4);
                    self.asm.jcc(Cond::B, lbl_tail);
                    self.asm
                        .vmulpd_yym(Xmm::Xmm1, Xmm::Xmm0, Mem::base(Gp::Rdx));
                    if !is_sub {
                        self.asm
                            .vaddpd_yym(Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rax));
                    } else {
                        self.asm.vmovupd_ym(SCRATCH_FP1, Mem::base(Gp::Rax));
                        self.asm.vsubpd_yyy(Xmm::Xmm1, SCRATCH_FP1, Xmm::Xmm1);
                    }
                    self.asm.vmovupd_my(Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.add_ri(true, Gp::Rdx, 32);
                    self.asm.add_ri(true, Gp::Rax, 32);
                    self.asm.sub_ri(true, Gp::Rcx, 4);

                    self.asm.bind(lbl_tail);
                    self.asm.vzeroupper();
                    self.asm.test_rr(true, Gp::Rcx, Gp::Rcx);
                    self.asm.jcc(Cond::E, lbl_done);
                    let lbl_sc = self.asm.new_label();
                    self.asm.bind(lbl_sc);
                    self.asm.movsd_xm(Xmm::Xmm1, Mem::base(Gp::Rdx));
                    self.asm.vmulsd_xxx(Xmm::Xmm1, Xmm::Xmm1, SCRATCH_FP2);
                    self.asm.movsd_xm(SCRATCH_FP1, Mem::base(Gp::Rax));
                    if !is_sub {
                        self.asm.vaddsd_xxx(Xmm::Xmm1, SCRATCH_FP1, Xmm::Xmm1);
                    } else {
                        self.asm.vsubsd_xxx(Xmm::Xmm1, SCRATCH_FP1, Xmm::Xmm1);
                    }
                    self.asm.movsd_mx(Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.add_ri(true, Gp::Rdx, 8);
                    self.asm.add_ri(true, Gp::Rax, 8);
                    self.asm.sub_ri(true, Gp::Rcx, 1);
                    self.asm.jcc(Cond::Ne, lbl_sc);
                } else {
                    // Pure SSE2 (`x64-v2`, zero VEX): 2× `f64` per iter + scalar tail.
                    self.asm.movaps_rr(Xmm::Xmm0, SCRATCH_FP2);
                    self.asm.unpcklpd(Xmm::Xmm0, Xmm::Xmm0);
                    let lbl_vec2 = self.asm.new_label();
                    let lbl_tail = self.asm.new_label();
                    self.asm.cmp_ri(true, Gp::Rcx, 2);
                    self.asm.jcc(Cond::B, lbl_tail);

                    self.asm.mark_align16(lbl_vec2);
                    self.asm.bind(lbl_vec2);
                    self.asm.movdqu_xm(Xmm::Xmm1, Mem::base(Gp::Rdx));
                    self.asm.mulpd(Xmm::Xmm1, Xmm::Xmm0);
                    self.asm.movdqu_xm(SCRATCH_FP1, Mem::base(Gp::Rax));
                    if !is_sub {
                        self.asm.addpd(SCRATCH_FP1, Xmm::Xmm1);
                    } else {
                        self.asm.subpd(SCRATCH_FP1, Xmm::Xmm1);
                    }
                    self.asm.movdqu_mx(Mem::base(Gp::Rax), SCRATCH_FP1);
                    self.asm.add_ri(true, Gp::Rdx, 16);
                    self.asm.add_ri(true, Gp::Rax, 16);
                    self.asm.sub_ri(true, Gp::Rcx, 2);
                    self.asm.cmp_ri(true, Gp::Rcx, 2);
                    self.asm.jcc(Cond::Ae, lbl_vec2);

                    self.asm.bind(lbl_tail);
                    self.asm.test_rr(true, Gp::Rcx, Gp::Rcx);
                    self.asm.jcc(Cond::E, lbl_done);
                    self.asm.movsd_xm(Xmm::Xmm1, Mem::base(Gp::Rdx));
                    self.asm.mulsd(Xmm::Xmm1, SCRATCH_FP2);
                    self.asm.movsd_xm(SCRATCH_FP1, Mem::base(Gp::Rax));
                    if !is_sub {
                        self.asm.addsd(SCRATCH_FP1, Xmm::Xmm1);
                    } else {
                        self.asm.subsd(SCRATCH_FP1, Xmm::Xmm1);
                    }
                    self.asm.movsd_mx(Mem::base(Gp::Rax), SCRATCH_FP1);
                }
                self.asm.bind(lbl_done);
            }
            Op::VecElemLoop {
                kind,
                dst,
                src_a,
                src_b,
                count,
                rhs_is_scalar,
            } => {
                // Load scalar RHS into Xmm0 FIRST (if scalar), then load pointer/count operands into
                // Rax=dst, Rdx=src_a, Rsi=src_b (if array), Rcx=count via alias-safe parallel moves.
                let is8 = kind.elem_bytes() == 8;
                if rhs_is_scalar {
                    if kind.elem_ty().is_fp() {
                        let rr = self.fp_read(src_b, Xmm::Xmm0);
                        if rr != Xmm::Xmm0 {
                            self.asm.movaps_rr(Xmm::Xmm0, rr);
                        }
                    } else {
                        let gr = self.gp_read(src_b, SCRATCH_GP1);
                        if is8 {
                            self.asm.movq_xr(Xmm::Xmm0, gr);
                        } else {
                            self.asm.movd_xr(Xmm::Xmm0, gr);
                        }
                    }
                    let moves = [
                        (MoveLoc::Gp(Gp::Rax), MoveLoc::from(self.loc(dst)), Ty::I32),
                        (
                            MoveLoc::Gp(Gp::Rdx),
                            MoveLoc::from(self.loc(src_a)),
                            Ty::I32,
                        ),
                        (
                            MoveLoc::Gp(Gp::Rcx),
                            MoveLoc::from(self.loc(count)),
                            Ty::I32,
                        ),
                    ];
                    emit_parallel_moves(&mut self.asm, &moves);
                } else {
                    let moves = [
                        (MoveLoc::Gp(Gp::Rax), MoveLoc::from(self.loc(dst)), Ty::I32),
                        (
                            MoveLoc::Gp(Gp::Rdx),
                            MoveLoc::from(self.loc(src_a)),
                            Ty::I32,
                        ),
                        (
                            MoveLoc::Gp(Gp::Rsi),
                            MoveLoc::from(self.loc(src_b)),
                            Ty::I32,
                        ),
                        (
                            MoveLoc::Gp(Gp::Rcx),
                            MoveLoc::from(self.loc(count)),
                            Ty::I32,
                        ),
                    ];
                    emit_parallel_moves(&mut self.asm, &moves);
                }
                let lbl_done = self.asm.new_label();
                self.asm.mov_rr(false, Gp::Rcx, Gp::Rcx);
                self.asm.test_rr(true, Gp::Rcx, Gp::Rcx);
                self.asm.jcc(Cond::E, lbl_done);
                self.asm.mov_rr(false, Gp::Rax, Gp::Rax);
                self.asm.add_rr(true, Gp::Rax, Gp::R14);
                self.asm.mov_rr(false, Gp::Rdx, Gp::Rdx);
                self.asm.add_rr(true, Gp::Rdx, Gp::R14);
                if !rhs_is_scalar {
                    self.asm.mov_rr(false, Gp::Rsi, Gp::Rsi);
                    self.asm.add_rr(true, Gp::Rsi, Gp::R14);
                }

                let emit_zmm_load = |asm: &mut Asm, d: Xmm, mem: Mem| match kind {
                    VecElemKind::F32Add
                    | VecElemKind::F32Sub
                    | VecElemKind::F32Mul
                    | VecElemKind::F32Div => asm.vmovups_zm(d, mem),
                    VecElemKind::F64Add
                    | VecElemKind::F64Sub
                    | VecElemKind::F64Mul
                    | VecElemKind::F64Div => asm.vmovupd_zm(d, mem),
                    VecElemKind::I64Add
                    | VecElemKind::I64Sub
                    | VecElemKind::I64And
                    | VecElemKind::I64Or
                    | VecElemKind::I64Xor => asm.vmovdqu64_zm(d, mem),
                    _ => asm.vmovdqu32_zm(d, mem),
                };
                let emit_zmm_store = |asm: &mut Asm, mem: Mem, s: Xmm| match kind {
                    VecElemKind::F32Add
                    | VecElemKind::F32Sub
                    | VecElemKind::F32Mul
                    | VecElemKind::F32Div => asm.vmovups_mz(mem, s),
                    VecElemKind::F64Add
                    | VecElemKind::F64Sub
                    | VecElemKind::F64Mul
                    | VecElemKind::F64Div => asm.vmovupd_mz(mem, s),
                    VecElemKind::I64Add
                    | VecElemKind::I64Sub
                    | VecElemKind::I64And
                    | VecElemKind::I64Or
                    | VecElemKind::I64Xor => asm.vmovdqu64_mz(mem, s),
                    _ => asm.vmovdqu32_mz(mem, s),
                };
                let emit_zmm_op_rr = |asm: &mut Asm, d: Xmm, a: Xmm, b: Xmm| match kind {
                    VecElemKind::I32Add => asm.vpaddd_zzz(d, a, b),
                    VecElemKind::I32Sub => asm.vpsubd_zzz(d, a, b),
                    VecElemKind::I32Mul => asm.vpmulld_zzz(d, a, b),
                    VecElemKind::I32And => asm.vpandd_zzz(d, a, b),
                    VecElemKind::I32Or => asm.vpord_zzz(d, a, b),
                    VecElemKind::I32Xor => asm.vpxord_zzz(d, a, b),
                    VecElemKind::I64Add => asm.vpaddq_zzz(d, a, b),
                    VecElemKind::I64Sub => asm.vpsubq_zzz(d, a, b),
                    VecElemKind::I64And => asm.vpandq_zzz(d, a, b),
                    VecElemKind::I64Or => asm.vporq_zzz(d, a, b),
                    VecElemKind::I64Xor => asm.vpxorq_zzz(d, a, b),
                    VecElemKind::F32Add => asm.vaddps_zzz(d, a, b),
                    VecElemKind::F32Sub => asm.vsubps_zzz(d, a, b),
                    VecElemKind::F32Mul => asm.vmulps_zzz(d, a, b),
                    VecElemKind::F32Div => asm.vdivps_zzz(d, a, b),
                    VecElemKind::F64Add => asm.vaddpd_zzz(d, a, b),
                    VecElemKind::F64Sub => asm.vsubpd_zzz(d, a, b),
                    VecElemKind::F64Mul => asm.vmulpd_zzz(d, a, b),
                    VecElemKind::F64Div => asm.vdivpd_zzz(d, a, b),
                };
                let emit_zmm_op_rm = |asm: &mut Asm, d: Xmm, a: Xmm, mem: Mem| match kind {
                    VecElemKind::I32Add => asm.vpaddd_zzm(d, a, mem),
                    VecElemKind::I32Sub => asm.vpsubd_zzm(d, a, mem),
                    VecElemKind::I32Mul => asm.vpmulld_zzm(d, a, mem),
                    VecElemKind::I32And => asm.vpandd_zzm(d, a, mem),
                    VecElemKind::I32Or => asm.vpord_zzm(d, a, mem),
                    VecElemKind::I32Xor => asm.vpxord_zzm(d, a, mem),
                    VecElemKind::I64Add => asm.vpaddq_zzm(d, a, mem),
                    VecElemKind::I64Sub => asm.vpsubq_zzm(d, a, mem),
                    VecElemKind::I64And => asm.vpandq_zzm(d, a, mem),
                    VecElemKind::I64Or => asm.vporq_zzm(d, a, mem),
                    VecElemKind::I64Xor => asm.vpxorq_zzm(d, a, mem),
                    VecElemKind::F32Add => asm.vaddps_zzm(d, a, mem),
                    VecElemKind::F32Sub => asm.vsubps_zzm(d, a, mem),
                    VecElemKind::F32Mul => asm.vmulps_zzm(d, a, mem),
                    VecElemKind::F32Div => asm.vdivps_zzm(d, a, mem),
                    VecElemKind::F64Add => asm.vaddpd_zzm(d, a, mem),
                    VecElemKind::F64Sub => asm.vsubpd_zzm(d, a, mem),
                    VecElemKind::F64Mul => asm.vmulpd_zzm(d, a, mem),
                    VecElemKind::F64Div => asm.vdivpd_zzm(d, a, mem),
                };
                let emit_ymm_load = |asm: &mut Asm, d: Xmm, mem: Mem| match kind {
                    VecElemKind::F32Add
                    | VecElemKind::F32Sub
                    | VecElemKind::F32Mul
                    | VecElemKind::F32Div => asm.vmovups_ym(d, mem),
                    VecElemKind::F64Add
                    | VecElemKind::F64Sub
                    | VecElemKind::F64Mul
                    | VecElemKind::F64Div => asm.vmovupd_ym(d, mem),
                    _ => asm.vmovdqu_ym(d, mem),
                };
                let emit_ymm_store = |asm: &mut Asm, mem: Mem, s: Xmm| match kind {
                    VecElemKind::F32Add
                    | VecElemKind::F32Sub
                    | VecElemKind::F32Mul
                    | VecElemKind::F32Div => asm.vmovups_my(mem, s),
                    VecElemKind::F64Add
                    | VecElemKind::F64Sub
                    | VecElemKind::F64Mul
                    | VecElemKind::F64Div => asm.vmovupd_my(mem, s),
                    _ => asm.vmovdqu_my(mem, s),
                };
                let emit_ymm_op_rr = |asm: &mut Asm, d: Xmm, a: Xmm, b: Xmm| match kind {
                    VecElemKind::I32Add => asm.vpaddd_yyy(d, a, b),
                    VecElemKind::I32Sub => asm.vpsubd_yyy(d, a, b),
                    VecElemKind::I32Mul => asm.vpmulld_yyy(d, a, b),
                    VecElemKind::I32And | VecElemKind::I64And => asm.vpand_yyy(d, a, b),
                    VecElemKind::I32Or | VecElemKind::I64Or => asm.vpor_yyy(d, a, b),
                    VecElemKind::I32Xor | VecElemKind::I64Xor => asm.vpxor_yyy(d, a, b),
                    VecElemKind::I64Add => asm.vpaddq_yyy(d, a, b),
                    VecElemKind::I64Sub => asm.vpsubq_yyy(d, a, b),
                    VecElemKind::F32Add => asm.vaddps_yyy(d, a, b),
                    VecElemKind::F32Sub => asm.vsubps_yyy(d, a, b),
                    VecElemKind::F32Mul => asm.vmulps_yyy(d, a, b),
                    VecElemKind::F32Div => asm.vdivps_yyy(d, a, b),
                    VecElemKind::F64Add => asm.vaddpd_yyy(d, a, b),
                    VecElemKind::F64Sub => asm.vsubpd_yyy(d, a, b),
                    VecElemKind::F64Mul => asm.vmulpd_yyy(d, a, b),
                    VecElemKind::F64Div => asm.vdivpd_yyy(d, a, b),
                };
                let emit_ymm_op_rm = |asm: &mut Asm, d: Xmm, a: Xmm, mem: Mem| match kind {
                    VecElemKind::I32Add => asm.vpaddd_yym(d, a, mem),
                    VecElemKind::I32Sub => asm.vpsubd_yym(d, a, mem),
                    VecElemKind::I32Mul => asm.vpmulld_yym(d, a, mem),
                    VecElemKind::I32And | VecElemKind::I64And => asm.vpand_yym(d, a, mem),
                    VecElemKind::I32Or | VecElemKind::I64Or => asm.vpor_yym(d, a, mem),
                    VecElemKind::I32Xor | VecElemKind::I64Xor => asm.vpxor_yym(d, a, mem),
                    VecElemKind::I64Add => asm.vpaddq_yym(d, a, mem),
                    VecElemKind::I64Sub => asm.vpsubq_yym(d, a, mem),
                    VecElemKind::F32Add => asm.vaddps_yym(d, a, mem),
                    VecElemKind::F32Sub => asm.vsubps_yym(d, a, mem),
                    VecElemKind::F32Mul => asm.vmulps_yym(d, a, mem),
                    VecElemKind::F32Div => asm.vdivps_yym(d, a, mem),
                    VecElemKind::F64Add => asm.vaddpd_yym(d, a, mem),
                    VecElemKind::F64Sub => asm.vsubpd_yym(d, a, mem),
                    VecElemKind::F64Mul => asm.vmulpd_yym(d, a, mem),
                    VecElemKind::F64Div => asm.vdivpd_yym(d, a, mem),
                };
                let emit_xmm_op_rr = |asm: &mut Asm, d: Xmm, b: Xmm| match kind {
                    VecElemKind::I32Add => asm.paddd(d, b),
                    VecElemKind::I32Sub => asm.psubd(d, b),
                    VecElemKind::I32Mul => asm.pmulld(d, b),
                    VecElemKind::I32And | VecElemKind::I64And => asm.pand(d, b),
                    VecElemKind::I32Or | VecElemKind::I64Or => asm.por(d, b),
                    VecElemKind::I32Xor | VecElemKind::I64Xor => asm.pxor(d, b),
                    VecElemKind::I64Add => asm.paddq(d, b),
                    VecElemKind::I64Sub => asm.psubq(d, b),
                    VecElemKind::F32Add => asm.addps(d, b),
                    VecElemKind::F32Sub => asm.subps(d, b),
                    VecElemKind::F32Mul => asm.mulps(d, b),
                    VecElemKind::F32Div => asm.divps(d, b),
                    VecElemKind::F64Add => asm.addpd(d, b),
                    VecElemKind::F64Sub => asm.subpd(d, b),
                    VecElemKind::F64Mul => asm.mulpd(d, b),
                    VecElemKind::F64Div => asm.divpd(d, b),
                };

                let lanes_zmm: i32 = if is8 { 8 } else { 16 };
                let lanes_ymm: i32 = if is8 { 4 } else { 8 };
                let lanes_xmm: i32 = if is8 { 2 } else { 4 };

                if self.isa.has_avx512 {
                    if rhs_is_scalar {
                        match kind.elem_ty() {
                            Ty::I32 => self.asm.vpbroadcastd_zx(Xmm::Xmm0, Xmm::Xmm0),
                            Ty::I64 => self.asm.vpbroadcastq_zx(Xmm::Xmm0, Xmm::Xmm0),
                            Ty::F32 => self.asm.vbroadcastss_zx(Xmm::Xmm0, Xmm::Xmm0),
                            Ty::F64 => self.asm.vbroadcastsd_zx(Xmm::Xmm0, Xmm::Xmm0),
                            _ => unreachable!(),
                        }
                    }
                    let lbl_z2 = self.asm.new_label();
                    let lbl_z1 = self.asm.new_label();
                    let lbl_y1 = self.asm.new_label();
                    let lbl_tail = self.asm.new_label();

                    self.asm.cmp_ri(true, Gp::Rcx, lanes_zmm * 2);
                    self.asm.jcc(Cond::B, lbl_z1);
                    self.asm.mark_align32(lbl_z2);
                    self.asm.bind(lbl_z2);
                    emit_zmm_load(&mut self.asm, Xmm::Xmm1, Mem::base(Gp::Rdx));
                    emit_zmm_load(&mut self.asm, Xmm::Xmm2, Mem::base_disp(Gp::Rdx, 64));
                    if rhs_is_scalar {
                        emit_zmm_op_rr(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm0);
                        emit_zmm_op_rr(&mut self.asm, Xmm::Xmm2, Xmm::Xmm2, Xmm::Xmm0);
                    } else {
                        emit_zmm_op_rm(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rsi));
                        emit_zmm_op_rm(
                            &mut self.asm,
                            Xmm::Xmm2,
                            Xmm::Xmm2,
                            Mem::base_disp(Gp::Rsi, 64),
                        );
                        self.asm.add_ri(true, Gp::Rsi, 128);
                    }
                    emit_zmm_store(&mut self.asm, Mem::base(Gp::Rax), Xmm::Xmm1);
                    emit_zmm_store(&mut self.asm, Mem::base_disp(Gp::Rax, 64), Xmm::Xmm2);
                    self.asm.add_ri(true, Gp::Rdx, 128);
                    self.asm.add_ri(true, Gp::Rax, 128);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_zmm * 2);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_zmm * 2);
                    self.asm.jcc(Cond::Ae, lbl_z2);

                    self.asm.bind(lbl_z1);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_zmm);
                    self.asm.jcc(Cond::B, lbl_y1);
                    emit_zmm_load(&mut self.asm, Xmm::Xmm1, Mem::base(Gp::Rdx));
                    if rhs_is_scalar {
                        emit_zmm_op_rr(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm0);
                    } else {
                        emit_zmm_op_rm(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rsi));
                        self.asm.add_ri(true, Gp::Rsi, 64);
                    }
                    emit_zmm_store(&mut self.asm, Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.add_ri(true, Gp::Rdx, 64);
                    self.asm.add_ri(true, Gp::Rax, 64);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_zmm);

                    self.asm.bind(lbl_y1);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_ymm);
                    self.asm.jcc(Cond::B, lbl_tail);
                    emit_ymm_load(&mut self.asm, Xmm::Xmm1, Mem::base(Gp::Rdx));
                    if rhs_is_scalar {
                        emit_ymm_op_rr(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm0);
                    } else {
                        emit_ymm_op_rm(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rsi));
                        self.asm.add_ri(true, Gp::Rsi, 32);
                    }
                    emit_ymm_store(&mut self.asm, Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.add_ri(true, Gp::Rdx, 32);
                    self.asm.add_ri(true, Gp::Rax, 32);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_ymm);

                    self.asm.bind(lbl_tail);
                    self.asm.vzeroupper();
                } else if self.isa.has_avx2 {
                    if rhs_is_scalar {
                        match kind.elem_ty() {
                            Ty::I32 => self.asm.vpbroadcastd_yx(Xmm::Xmm0, Xmm::Xmm0),
                            Ty::I64 => self.asm.vpbroadcastq_yx(Xmm::Xmm0, Xmm::Xmm0),
                            Ty::F32 => self.asm.vbroadcastss_yx(Xmm::Xmm0, Xmm::Xmm0),
                            Ty::F64 => self.asm.vbroadcastsd_yx(Xmm::Xmm0, Xmm::Xmm0),
                            _ => unreachable!(),
                        }
                    }
                    let lbl_y2 = self.asm.new_label();
                    let lbl_y1 = self.asm.new_label();
                    let lbl_tail = self.asm.new_label();

                    self.asm.cmp_ri(true, Gp::Rcx, lanes_ymm * 2);
                    self.asm.jcc(Cond::B, lbl_y1);
                    self.asm.mark_align32(lbl_y2);
                    self.asm.bind(lbl_y2);
                    emit_ymm_load(&mut self.asm, Xmm::Xmm1, Mem::base(Gp::Rdx));
                    emit_ymm_load(&mut self.asm, Xmm::Xmm2, Mem::base_disp(Gp::Rdx, 32));
                    if rhs_is_scalar {
                        emit_ymm_op_rr(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm0);
                        emit_ymm_op_rr(&mut self.asm, Xmm::Xmm2, Xmm::Xmm2, Xmm::Xmm0);
                    } else {
                        emit_ymm_op_rm(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rsi));
                        emit_ymm_op_rm(
                            &mut self.asm,
                            Xmm::Xmm2,
                            Xmm::Xmm2,
                            Mem::base_disp(Gp::Rsi, 32),
                        );
                        self.asm.add_ri(true, Gp::Rsi, 64);
                    }
                    emit_ymm_store(&mut self.asm, Mem::base(Gp::Rax), Xmm::Xmm1);
                    emit_ymm_store(&mut self.asm, Mem::base_disp(Gp::Rax, 32), Xmm::Xmm2);
                    self.asm.add_ri(true, Gp::Rdx, 64);
                    self.asm.add_ri(true, Gp::Rax, 64);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_ymm * 2);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_ymm * 2);
                    self.asm.jcc(Cond::Ae, lbl_y2);

                    self.asm.bind(lbl_y1);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_ymm);
                    self.asm.jcc(Cond::B, lbl_tail);
                    emit_ymm_load(&mut self.asm, Xmm::Xmm1, Mem::base(Gp::Rdx));
                    if rhs_is_scalar {
                        emit_ymm_op_rr(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm0);
                    } else {
                        emit_ymm_op_rm(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rsi));
                        self.asm.add_ri(true, Gp::Rsi, 32);
                    }
                    emit_ymm_store(&mut self.asm, Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.add_ri(true, Gp::Rdx, 32);
                    self.asm.add_ri(true, Gp::Rax, 32);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_ymm);

                    self.asm.bind(lbl_tail);
                    self.asm.vzeroupper();
                } else {
                    if rhs_is_scalar {
                        if is8 {
                            self.asm.punpcklqdq(Xmm::Xmm0, Xmm::Xmm0);
                        } else {
                            self.asm.pshufd(Xmm::Xmm0, Xmm::Xmm0, 0x00);
                        }
                    }
                    let lbl_x1 = self.asm.new_label();
                    let lbl_tail = self.asm.new_label();
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_xmm);
                    self.asm.jcc(Cond::B, lbl_tail);
                    self.asm.mark_align16(lbl_x1);
                    self.asm.bind(lbl_x1);
                    self.asm.movdqu_xm(Xmm::Xmm1, Mem::base(Gp::Rdx));
                    if rhs_is_scalar {
                        emit_xmm_op_rr(&mut self.asm, Xmm::Xmm1, Xmm::Xmm0);
                    } else {
                        self.asm.movdqu_xm(Xmm::Xmm2, Mem::base(Gp::Rsi));
                        emit_xmm_op_rr(&mut self.asm, Xmm::Xmm1, Xmm::Xmm2);
                        self.asm.add_ri(true, Gp::Rsi, 16);
                    }
                    self.asm.movdqu_mx(Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.add_ri(true, Gp::Rdx, 16);
                    self.asm.add_ri(true, Gp::Rax, 16);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_xmm);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_xmm);
                    self.asm.jcc(Cond::Ae, lbl_x1);
                    self.asm.bind(lbl_tail);
                }

                // Exact scalar tail for remaining `Rcx` elements (`0..lanes-1`).
                self.asm.test_rr(true, Gp::Rcx, Gp::Rcx);
                self.asm.jcc(Cond::E, lbl_done);
                if rhs_is_scalar && !kind.elem_ty().is_fp() {
                    if is8 {
                        self.asm.movq_rx(SCRATCH_GP2, Xmm::Xmm0);
                    } else {
                        self.asm.movd_rx(SCRATCH_GP2, Xmm::Xmm0);
                    }
                }
                let lbl_sc = self.asm.new_label();
                self.asm.bind(lbl_sc);
                match kind {
                    VecElemKind::I32Add
                    | VecElemKind::I32Sub
                    | VecElemKind::I32Mul
                    | VecElemKind::I32And
                    | VecElemKind::I32Or
                    | VecElemKind::I32Xor
                    | VecElemKind::I64Add
                    | VecElemKind::I64Sub
                    | VecElemKind::I64And
                    | VecElemKind::I64Or
                    | VecElemKind::I64Xor => {
                        self.asm.mov_rm(is8, SCRATCH_GP1, Mem::base(Gp::Rdx));
                        let rhs_r = if rhs_is_scalar {
                            SCRATCH_GP2
                        } else {
                            self.asm.mov_rm(is8, SCRATCH_GP2, Mem::base(Gp::Rsi));
                            self.asm.add_ri(true, Gp::Rsi, if is8 { 8 } else { 4 });
                            SCRATCH_GP2
                        };
                        match kind {
                            VecElemKind::I32Add | VecElemKind::I64Add => {
                                self.asm.add_rr(is8, SCRATCH_GP1, rhs_r)
                            }
                            VecElemKind::I32Sub | VecElemKind::I64Sub => {
                                self.asm.sub_rr(is8, SCRATCH_GP1, rhs_r)
                            }
                            VecElemKind::I32Mul => self.asm.imul_rr(false, SCRATCH_GP1, rhs_r),
                            VecElemKind::I32And | VecElemKind::I64And => {
                                self.asm.and_rr(is8, SCRATCH_GP1, rhs_r)
                            }
                            VecElemKind::I32Or | VecElemKind::I64Or => {
                                self.asm.or_rr(is8, SCRATCH_GP1, rhs_r)
                            }
                            VecElemKind::I32Xor | VecElemKind::I64Xor => {
                                self.asm.xor_rr(is8, SCRATCH_GP1, rhs_r)
                            }
                            _ => unreachable!(),
                        }
                        self.asm.mov_mr(is8, Mem::base(Gp::Rax), SCRATCH_GP1);
                    }
                    VecElemKind::F32Add
                    | VecElemKind::F32Sub
                    | VecElemKind::F32Mul
                    | VecElemKind::F32Div => {
                        self.asm.movss_xm(Xmm::Xmm1, Mem::base(Gp::Rdx));
                        let rhs_x = if rhs_is_scalar {
                            Xmm::Xmm0
                        } else {
                            self.asm.movss_xm(Xmm::Xmm2, Mem::base(Gp::Rsi));
                            self.asm.add_ri(true, Gp::Rsi, 4);
                            Xmm::Xmm2
                        };
                        match kind {
                            VecElemKind::F32Add => self.asm.addss(Xmm::Xmm1, rhs_x),
                            VecElemKind::F32Sub => self.asm.subss(Xmm::Xmm1, rhs_x),
                            VecElemKind::F32Mul => self.asm.mulss(Xmm::Xmm1, rhs_x),
                            VecElemKind::F32Div => self.asm.divss(Xmm::Xmm1, rhs_x),
                            _ => unreachable!(),
                        }
                        self.asm.movss_mx(Mem::base(Gp::Rax), Xmm::Xmm1);
                    }
                    VecElemKind::F64Add
                    | VecElemKind::F64Sub
                    | VecElemKind::F64Mul
                    | VecElemKind::F64Div => {
                        self.asm.movsd_xm(Xmm::Xmm1, Mem::base(Gp::Rdx));
                        let rhs_x = if rhs_is_scalar {
                            Xmm::Xmm0
                        } else {
                            self.asm.movsd_xm(Xmm::Xmm2, Mem::base(Gp::Rsi));
                            self.asm.add_ri(true, Gp::Rsi, 8);
                            Xmm::Xmm2
                        };
                        match kind {
                            VecElemKind::F64Add => self.asm.addsd(Xmm::Xmm1, rhs_x),
                            VecElemKind::F64Sub => self.asm.subsd(Xmm::Xmm1, rhs_x),
                            VecElemKind::F64Mul => self.asm.mulsd(Xmm::Xmm1, rhs_x),
                            VecElemKind::F64Div => self.asm.divsd(Xmm::Xmm1, rhs_x),
                            _ => unreachable!(),
                        }
                        self.asm.movsd_mx(Mem::base(Gp::Rax), Xmm::Xmm1);
                    }
                }
                self.asm.add_ri(true, Gp::Rdx, if is8 { 8 } else { 4 });
                self.asm.add_ri(true, Gp::Rax, if is8 { 8 } else { 4 });
                self.asm.sub_ri(true, Gp::Rcx, 1);
                self.asm.jcc(Cond::Ne, lbl_sc);
                self.asm.bind(lbl_done);
            }
            Op::VecReduceLoop {
                kind,
                src_a,
                src_b,
                count,
            } => {
                let r = res.unwrap();
                let elem_is8 = kind.elem_bytes() == 8;
                let res_is64 = kind.result_ty() == Ty::I64;
                let is_dot = matches!(kind, VecReduceKind::I32Dot);
                let is_xor = matches!(kind, VecReduceKind::I32Xor | VecReduceKind::I64Xor);
                let is_widen = matches!(
                    kind,
                    VecReduceKind::U32ZextSum | VecReduceKind::U32XorZextSum
                );
                let is_widen_xor = matches!(kind, VecReduceKind::U32XorZextSum);
                if is_dot || is_widen_xor {
                    let moves = [
                        (
                            MoveLoc::Gp(Gp::Rax),
                            MoveLoc::from(self.loc(src_a)),
                            Ty::I32,
                        ),
                        (
                            MoveLoc::Gp(Gp::Rdx),
                            MoveLoc::from(self.loc(src_b)),
                            Ty::I32,
                        ),
                        (
                            MoveLoc::Gp(Gp::Rcx),
                            MoveLoc::from(self.loc(count)),
                            Ty::I32,
                        ),
                    ];
                    emit_parallel_moves(&mut self.asm, &moves);
                } else {
                    let moves = [
                        (
                            MoveLoc::Gp(Gp::Rax),
                            MoveLoc::from(self.loc(src_a)),
                            Ty::I32,
                        ),
                        (
                            MoveLoc::Gp(Gp::Rcx),
                            MoveLoc::from(self.loc(count)),
                            Ty::I32,
                        ),
                    ];
                    emit_parallel_moves(&mut self.asm, &moves);
                }
                let lbl_zero = self.asm.new_label();
                let lbl_done = self.asm.new_label();
                self.asm.mov_rr(false, Gp::Rcx, Gp::Rcx);
                self.asm.test_rr(true, Gp::Rcx, Gp::Rcx);
                self.asm.jcc(Cond::E, lbl_zero);
                self.asm.mov_rr(false, Gp::Rax, Gp::Rax);
                self.asm.add_rr(true, Gp::Rax, Gp::R14);
                if is_dot {
                    self.asm.mov_rr(false, Gp::Rdx, Gp::Rdx);
                    self.asm.add_rr(true, Gp::Rdx, Gp::R14);
                } else if is_widen_xor {
                    self.asm.mov_rr(false, Gp::Rdx, Gp::Rdx);
                    // Load u32 XOR mask into `SCRATCH_FP2` BEFORE any VEX/EVEX ops to avoid transition stall.
                    self.asm.movd_xr(SCRATCH_FP2, Gp::Rdx);
                }

                let lanes_zmm: i32 = if res_is64 { 8 } else { 16 };
                let lanes_ymm: i32 = if res_is64 { 4 } else { 8 };
                let lanes_xmm: i32 = if elem_is8 { 2 } else { 4 };
                let elem_b: i32 = if elem_is8 { 8 } else { 4 };
                let bytes_zmm: i32 = lanes_zmm * elem_b;
                let bytes_ymm: i32 = lanes_ymm * elem_b;

                if self.isa.has_avx512 {
                    self.asm.vpxord_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm0);
                    self.asm.vpxord_zzz(Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm1);
                    if is_widen_xor {
                        self.asm.vpbroadcastd_yx(SCRATCH_FP2, SCRATCH_FP2);
                    }
                    let lbl_z2 = self.asm.new_label();
                    let lbl_z1 = self.asm.new_label();
                    let lbl_y1 = self.asm.new_label();
                    let lbl_red = self.asm.new_label();

                    self.asm.cmp_ri(true, Gp::Rcx, lanes_zmm * 2);
                    self.asm.jcc(Cond::B, lbl_z1);
                    self.asm.mark_align32(lbl_z2);
                    self.asm.bind(lbl_z2);
                    match kind {
                        VecReduceKind::I32Sum => {
                            self.asm
                                .vpaddd_zzm(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                            self.asm
                                .vpaddd_zzm(Xmm::Xmm1, Xmm::Xmm1, Mem::base_disp(Gp::Rax, 64));
                        }
                        VecReduceKind::I32Xor => {
                            self.asm
                                .vpxord_zzm(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                            self.asm
                                .vpxord_zzm(Xmm::Xmm1, Xmm::Xmm1, Mem::base_disp(Gp::Rax, 64));
                        }
                        VecReduceKind::I64Sum => {
                            self.asm
                                .vpaddq_zzm(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                            self.asm
                                .vpaddq_zzm(Xmm::Xmm1, Xmm::Xmm1, Mem::base_disp(Gp::Rax, 64));
                        }
                        VecReduceKind::I64Xor => {
                            self.asm
                                .vpxorq_zzm(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                            self.asm
                                .vpxorq_zzm(Xmm::Xmm1, Xmm::Xmm1, Mem::base_disp(Gp::Rax, 64));
                        }
                        VecReduceKind::I32Dot => {
                            self.asm.vmovdqu32_zm(Xmm::Xmm2, Mem::base(Gp::Rax));
                            self.asm
                                .vpmulld_zzm(Xmm::Xmm2, Xmm::Xmm2, Mem::base(Gp::Rdx));
                            self.asm.vpaddd_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                            self.asm
                                .vmovdqu32_zm(Xmm::Xmm2, Mem::base_disp(Gp::Rax, 64));
                            self.asm
                                .vpmulld_zzm(Xmm::Xmm2, Xmm::Xmm2, Mem::base_disp(Gp::Rdx, 64));
                            self.asm.vpaddd_zzz(Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm2);
                            self.asm.add_ri(true, Gp::Rdx, 128);
                        }
                        VecReduceKind::U32ZextSum | VecReduceKind::U32XorZextSum => {
                            self.asm.vmovdqu_ym(Xmm::Xmm2, Mem::base(Gp::Rax));
                            if is_widen_xor {
                                self.asm.vpxor_yyy(Xmm::Xmm2, Xmm::Xmm2, SCRATCH_FP2);
                            }
                            self.asm.vpmovzxdq_zy(Xmm::Xmm2, Xmm::Xmm2);
                            self.asm.vpaddq_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                            self.asm.vmovdqu_ym(Xmm::Xmm2, Mem::base_disp(Gp::Rax, 32));
                            if is_widen_xor {
                                self.asm.vpxor_yyy(Xmm::Xmm2, Xmm::Xmm2, SCRATCH_FP2);
                            }
                            self.asm.vpmovzxdq_zy(Xmm::Xmm2, Xmm::Xmm2);
                            self.asm.vpaddq_zzz(Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm2);
                        }
                    }
                    self.asm.add_ri(true, Gp::Rax, bytes_zmm * 2);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_zmm * 2);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_zmm * 2);
                    self.asm.jcc(Cond::Ae, lbl_z2);

                    self.asm.bind(lbl_z1);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_zmm);
                    self.asm.jcc(Cond::B, lbl_y1);
                    match kind {
                        VecReduceKind::I32Sum => {
                            self.asm
                                .vpaddd_zzm(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I32Xor => {
                            self.asm
                                .vpxord_zzm(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I64Sum => {
                            self.asm
                                .vpaddq_zzm(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I64Xor => {
                            self.asm
                                .vpxorq_zzm(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I32Dot => {
                            self.asm.vmovdqu32_zm(Xmm::Xmm2, Mem::base(Gp::Rax));
                            self.asm
                                .vpmulld_zzm(Xmm::Xmm2, Xmm::Xmm2, Mem::base(Gp::Rdx));
                            self.asm.vpaddd_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                            self.asm.add_ri(true, Gp::Rdx, 64);
                        }
                        VecReduceKind::U32ZextSum | VecReduceKind::U32XorZextSum => {
                            self.asm.vmovdqu_ym(Xmm::Xmm2, Mem::base(Gp::Rax));
                            if is_widen_xor {
                                self.asm.vpxor_yyy(Xmm::Xmm2, Xmm::Xmm2, SCRATCH_FP2);
                            }
                            self.asm.vpmovzxdq_zy(Xmm::Xmm2, Xmm::Xmm2);
                            self.asm.vpaddq_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                        }
                    }
                    self.asm.add_ri(true, Gp::Rax, bytes_zmm);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_zmm);

                    self.asm.bind(lbl_y1);
                    // Merge ZMM1 into ZMM0, then fold upper 256 bits -> YMM0.
                    match kind {
                        VecReduceKind::I32Sum | VecReduceKind::I32Dot => {
                            self.asm.vpaddd_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                        VecReduceKind::I32Xor => {
                            self.asm.vpxord_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                        VecReduceKind::I64Sum
                        | VecReduceKind::U32ZextSum
                        | VecReduceKind::U32XorZextSum => {
                            self.asm.vpaddq_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                        VecReduceKind::I64Xor => {
                            self.asm.vpxorq_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                    }
                    self.asm.vextracti64x4_yz(Xmm::Xmm1, Xmm::Xmm0, 1);
                    match kind {
                        VecReduceKind::I32Sum | VecReduceKind::I32Dot => {
                            self.asm.vpaddd_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                        VecReduceKind::I32Xor | VecReduceKind::I64Xor => {
                            self.asm.vpxor_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                        VecReduceKind::I64Sum
                        | VecReduceKind::U32ZextSum
                        | VecReduceKind::U32XorZextSum => {
                            self.asm.vpaddq_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                    }
                    // Optional YMM chunk.
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_ymm);
                    self.asm.jcc(Cond::B, lbl_red);
                    match kind {
                        VecReduceKind::I32Sum => {
                            self.asm
                                .vpaddd_yym(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I32Xor | VecReduceKind::I64Xor => {
                            self.asm.vpxor_yym(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I64Sum => {
                            self.asm
                                .vpaddq_yym(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I32Dot => {
                            self.asm.vmovdqu_ym(Xmm::Xmm2, Mem::base(Gp::Rax));
                            self.asm
                                .vpmulld_yym(Xmm::Xmm2, Xmm::Xmm2, Mem::base(Gp::Rdx));
                            self.asm.vpaddd_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                            self.asm.add_ri(true, Gp::Rdx, 32);
                        }
                        VecReduceKind::U32ZextSum | VecReduceKind::U32XorZextSum => {
                            self.asm.vmovdqu_xm(Xmm::Xmm2, Mem::base(Gp::Rax));
                            if is_widen_xor {
                                self.asm.vpxor_xxx(Xmm::Xmm2, Xmm::Xmm2, SCRATCH_FP2);
                            }
                            self.asm.vpmovzxdq_yx(Xmm::Xmm2, Xmm::Xmm2);
                            self.asm.vpaddq_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                        }
                    }
                    self.asm.add_ri(true, Gp::Rax, bytes_ymm);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_ymm);

                    self.asm.bind(lbl_red);
                    self.asm.vextracti128_xy(Xmm::Xmm1, Xmm::Xmm0, 1);
                    self.asm.vzeroupper();
                    if is_xor {
                        self.asm.pxor(Xmm::Xmm0, Xmm::Xmm1);
                    } else if res_is64 {
                        self.asm.paddq(Xmm::Xmm0, Xmm::Xmm1);
                    } else {
                        self.asm.paddd(Xmm::Xmm0, Xmm::Xmm1);
                    }
                } else if self.isa.has_avx2 {
                    self.asm.vpxor_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm0);
                    self.asm.vpxor_yyy(Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm1);
                    if is_widen_xor {
                        self.asm.vpbroadcastd_xx(SCRATCH_FP2, SCRATCH_FP2);
                    }
                    let lbl_y2 = self.asm.new_label();
                    let lbl_y1 = self.asm.new_label();
                    let lbl_red = self.asm.new_label();

                    self.asm.cmp_ri(true, Gp::Rcx, lanes_ymm * 2);
                    self.asm.jcc(Cond::B, lbl_y1);
                    self.asm.mark_align32(lbl_y2);
                    self.asm.bind(lbl_y2);
                    match kind {
                        VecReduceKind::I32Sum => {
                            self.asm
                                .vpaddd_yym(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                            self.asm
                                .vpaddd_yym(Xmm::Xmm1, Xmm::Xmm1, Mem::base_disp(Gp::Rax, 32));
                        }
                        VecReduceKind::I32Xor | VecReduceKind::I64Xor => {
                            self.asm.vpxor_yym(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                            self.asm
                                .vpxor_yym(Xmm::Xmm1, Xmm::Xmm1, Mem::base_disp(Gp::Rax, 32));
                        }
                        VecReduceKind::I64Sum => {
                            self.asm
                                .vpaddq_yym(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                            self.asm
                                .vpaddq_yym(Xmm::Xmm1, Xmm::Xmm1, Mem::base_disp(Gp::Rax, 32));
                        }
                        VecReduceKind::I32Dot => {
                            self.asm.vmovdqu_ym(Xmm::Xmm2, Mem::base(Gp::Rax));
                            self.asm
                                .vpmulld_yym(Xmm::Xmm2, Xmm::Xmm2, Mem::base(Gp::Rdx));
                            self.asm.vpaddd_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                            self.asm.vmovdqu_ym(Xmm::Xmm2, Mem::base_disp(Gp::Rax, 32));
                            self.asm
                                .vpmulld_yym(Xmm::Xmm2, Xmm::Xmm2, Mem::base_disp(Gp::Rdx, 32));
                            self.asm.vpaddd_yyy(Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm2);
                            self.asm.add_ri(true, Gp::Rdx, 64);
                        }
                        VecReduceKind::U32ZextSum | VecReduceKind::U32XorZextSum => {
                            self.asm.vmovdqu_xm(Xmm::Xmm2, Mem::base(Gp::Rax));
                            if is_widen_xor {
                                self.asm.vpxor_xxx(Xmm::Xmm2, Xmm::Xmm2, SCRATCH_FP2);
                            }
                            self.asm.vpmovzxdq_yx(Xmm::Xmm2, Xmm::Xmm2);
                            self.asm.vpaddq_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                            self.asm.vmovdqu_xm(Xmm::Xmm2, Mem::base_disp(Gp::Rax, 16));
                            if is_widen_xor {
                                self.asm.vpxor_xxx(Xmm::Xmm2, Xmm::Xmm2, SCRATCH_FP2);
                            }
                            self.asm.vpmovzxdq_yx(Xmm::Xmm2, Xmm::Xmm2);
                            self.asm.vpaddq_yyy(Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm2);
                        }
                    }
                    self.asm.add_ri(true, Gp::Rax, bytes_ymm * 2);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_ymm * 2);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_ymm * 2);
                    self.asm.jcc(Cond::Ae, lbl_y2);

                    self.asm.bind(lbl_y1);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_ymm);
                    self.asm.jcc(Cond::B, lbl_red);
                    match kind {
                        VecReduceKind::I32Sum => {
                            self.asm
                                .vpaddd_yym(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I32Xor | VecReduceKind::I64Xor => {
                            self.asm.vpxor_yym(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I64Sum => {
                            self.asm
                                .vpaddq_yym(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I32Dot => {
                            self.asm.vmovdqu_ym(Xmm::Xmm2, Mem::base(Gp::Rax));
                            self.asm
                                .vpmulld_yym(Xmm::Xmm2, Xmm::Xmm2, Mem::base(Gp::Rdx));
                            self.asm.vpaddd_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                            self.asm.add_ri(true, Gp::Rdx, 32);
                        }
                        VecReduceKind::U32ZextSum | VecReduceKind::U32XorZextSum => {
                            self.asm.vmovdqu_xm(Xmm::Xmm2, Mem::base(Gp::Rax));
                            if is_widen_xor {
                                self.asm.vpxor_xxx(Xmm::Xmm2, Xmm::Xmm2, SCRATCH_FP2);
                            }
                            self.asm.vpmovzxdq_yx(Xmm::Xmm2, Xmm::Xmm2);
                            self.asm.vpaddq_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                        }
                    }
                    self.asm.add_ri(true, Gp::Rax, bytes_ymm);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_ymm);

                    self.asm.bind(lbl_red);
                    match kind {
                        VecReduceKind::I32Sum | VecReduceKind::I32Dot => {
                            self.asm.vpaddd_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                        VecReduceKind::I32Xor | VecReduceKind::I64Xor => {
                            self.asm.vpxor_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                        VecReduceKind::I64Sum
                        | VecReduceKind::U32ZextSum
                        | VecReduceKind::U32XorZextSum => {
                            self.asm.vpaddq_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                    }
                    self.asm.vextracti128_xy(Xmm::Xmm1, Xmm::Xmm0, 1);
                    self.asm.vzeroupper();
                    if is_xor {
                        self.asm.pxor(Xmm::Xmm0, Xmm::Xmm1);
                    } else if res_is64 {
                        self.asm.paddq(Xmm::Xmm0, Xmm::Xmm1);
                    } else {
                        self.asm.paddd(Xmm::Xmm0, Xmm::Xmm1);
                    }
                } else {
                    self.asm.pxor(Xmm::Xmm0, Xmm::Xmm0);
                    if is_widen {
                        self.asm.pxor(SCRATCH_FP1, SCRATCH_FP1);
                        if is_widen_xor {
                            self.asm.pshufd(SCRATCH_FP2, SCRATCH_FP2, 0);
                        }
                    }
                    let lbl_x1 = self.asm.new_label();
                    let lbl_red = self.asm.new_label();
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_xmm);
                    self.asm.jcc(Cond::B, lbl_red);
                    self.asm.mark_align16(lbl_x1);
                    self.asm.bind(lbl_x1);
                    self.asm.movdqu_xm(Xmm::Xmm1, Mem::base(Gp::Rax));
                    if is_dot {
                        self.asm.movdqu_xm(Xmm::Xmm2, Mem::base(Gp::Rdx));
                        self.asm.pmulld(Xmm::Xmm1, Xmm::Xmm2);
                        self.asm.paddd(Xmm::Xmm0, Xmm::Xmm1);
                        self.asm.add_ri(true, Gp::Rdx, 16);
                    } else if is_widen {
                        if is_widen_xor {
                            self.asm.pxor(Xmm::Xmm1, SCRATCH_FP2);
                        }
                        self.asm.movaps_rr(Xmm::Xmm2, Xmm::Xmm1);
                        self.asm.punpckldq(Xmm::Xmm1, SCRATCH_FP1);
                        self.asm.punpckhdq(Xmm::Xmm2, SCRATCH_FP1);
                        self.asm.paddq(Xmm::Xmm0, Xmm::Xmm1);
                        self.asm.paddq(Xmm::Xmm0, Xmm::Xmm2);
                    } else if is_xor {
                        self.asm.pxor(Xmm::Xmm0, Xmm::Xmm1);
                    } else if elem_is8 {
                        self.asm.paddq(Xmm::Xmm0, Xmm::Xmm1);
                    } else {
                        self.asm.paddd(Xmm::Xmm0, Xmm::Xmm1);
                    }
                    self.asm.add_ri(true, Gp::Rax, 16);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_xmm);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_xmm);
                    self.asm.jcc(Cond::Ae, lbl_x1);
                    self.asm.bind(lbl_red);
                }

                // Horizontally reduce 128-bit `Xmm0` -> `SCRATCH_GP1`, then fold remaining scalar tail.
                self.asm.pshufd(Xmm::Xmm1, Xmm::Xmm0, 0xee);
                if is_xor {
                    self.asm.pxor(Xmm::Xmm0, Xmm::Xmm1);
                } else if res_is64 {
                    self.asm.paddq(Xmm::Xmm0, Xmm::Xmm1);
                } else {
                    self.asm.paddd(Xmm::Xmm0, Xmm::Xmm1);
                }
                if !res_is64 {
                    self.asm.pshufd(Xmm::Xmm1, Xmm::Xmm0, 0x55);
                    if is_xor {
                        self.asm.pxor(Xmm::Xmm0, Xmm::Xmm1);
                    } else {
                        self.asm.paddd(Xmm::Xmm0, Xmm::Xmm1);
                    }
                    self.asm.movd_rx(SCRATCH_GP1, Xmm::Xmm0);
                } else {
                    self.asm.movq_rx(SCRATCH_GP1, Xmm::Xmm0);
                }

                self.asm.test_rr(true, Gp::Rcx, Gp::Rcx);
                self.asm.jcc(Cond::E, lbl_done);
                let lbl_sc = self.asm.new_label();
                self.asm.bind(lbl_sc);
                self.asm.mov_rm(elem_is8, SCRATCH_GP2, Mem::base(Gp::Rax));
                if is_dot {
                    self.asm.imul_rm(false, SCRATCH_GP2, Mem::base(Gp::Rdx));
                    self.asm.add_rr(false, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.add_ri(true, Gp::Rdx, 4);
                } else if is_widen {
                    if is_widen_xor {
                        self.asm.xor_rr(false, SCRATCH_GP2, Gp::Rdx);
                    }
                    self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                } else if is_xor {
                    self.asm.xor_rr(elem_is8, SCRATCH_GP1, SCRATCH_GP2);
                } else {
                    self.asm.add_rr(elem_is8, SCRATCH_GP1, SCRATCH_GP2);
                }
                self.asm.add_ri(true, Gp::Rax, elem_b);
                self.asm.sub_ri(true, Gp::Rcx, 1);
                self.asm.jcc(Cond::Ne, lbl_sc);
                self.asm.jmp(lbl_done);

                self.asm.bind(lbl_zero);
                self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.bind(lbl_done);
                self.gp_commit(r, SCRATCH_GP1);
            }
            Op::F64x4BinMem {
                op,
                dst,
                dst_off,
                lhs,
                lhs_off,
                rhs,
                rhs_off,
                rhs_is_splat,
            } => {
                // Compute effective memory operands cleanly using `SCRATCH_GP1` (lhs/dst) and `SCRATCH_GP2` (rhs).
                let load_addr_reg = |this: &mut Self, addr_v: Val, dst_reg: Gp| {
                    let ar = this.gp_read(addr_v, dst_reg);
                    if ar != dst_reg {
                        this.asm.mov_rr(this.ir.memory64, dst_reg, ar);
                    } else if !this.ir.memory64 {
                        this.asm.mov_rr(false, dst_reg, dst_reg);
                    }
                };
                let mem_pair = |off: u64, reg: Gp| -> Result<(Mem, Mem), String> {
                    let d0 = i32::try_from(off).map_err(|_| "x64: F64x4BinMem offset > i32")?;
                    let d1 = off
                        .checked_add(16)
                        .and_then(|v| i32::try_from(v).ok())
                        .ok_or_else(|| "x64: F64x4BinMem offset+16 > i32".to_string())?;
                    Ok((
                        Mem::indexed(Gp::R14, reg, 1, d0),
                        Mem::indexed(Gp::R14, reg, 1, d1),
                    ))
                };

                if self.isa.has_avx2 {
                    load_addr_reg(self, lhs, SCRATCH_GP1);
                    let (lhs_m0, _) = mem_pair(lhs_off, SCRATCH_GP1)?;
                    self.asm.vmovupd_ym(SCRATCH_FP1, lhs_m0);
                    if rhs_is_splat {
                        let rr = self.fp_read_low16(rhs, SCRATCH_FP2);
                        self.asm.vbroadcastsd_yx(SCRATCH_FP2, rr);
                        match op {
                            FloatBinOp::Add => {
                                self.asm.vaddpd_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2)
                            }
                            FloatBinOp::Sub => {
                                self.asm.vsubpd_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2)
                            }
                            FloatBinOp::Mul => {
                                self.asm.vmulpd_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2)
                            }
                            FloatBinOp::Div => {
                                self.asm.vdivpd_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2)
                            }
                            _ => unreachable!(),
                        }
                    } else {
                        load_addr_reg(self, rhs, SCRATCH_GP2);
                        let (rhs_m0, _) = mem_pair(rhs_off, SCRATCH_GP2)?;
                        match op {
                            FloatBinOp::Add => {
                                self.asm.vaddpd_yym(SCRATCH_FP1, SCRATCH_FP1, rhs_m0)
                            }
                            FloatBinOp::Sub => {
                                self.asm.vsubpd_yym(SCRATCH_FP1, SCRATCH_FP1, rhs_m0)
                            }
                            FloatBinOp::Mul => {
                                self.asm.vmulpd_yym(SCRATCH_FP1, SCRATCH_FP1, rhs_m0)
                            }
                            FloatBinOp::Div => {
                                self.asm.vdivpd_yym(SCRATCH_FP1, SCRATCH_FP1, rhs_m0)
                            }
                            _ => unreachable!(),
                        }
                    }
                    load_addr_reg(self, dst, SCRATCH_GP1);
                    let (dst_m0, _) = mem_pair(dst_off, SCRATCH_GP1)?;
                    self.asm.vmovupd_my(dst_m0, SCRATCH_FP1);
                } else {
                    // Portable 2×128-bit SSE2 fallback (exact same load-all-before-store order).
                    // If `rhs_is_splat`, read `rhs` into `SCRATCH_FP2` BEFORE clobbering `Xmm0`
                    // (in case `rhs` itself is allocated to `Xmm0`!).
                    if rhs_is_splat {
                        let rr = self.fp_read(rhs, SCRATCH_FP2);
                        self.asm.movaps_rr(SCRATCH_FP2, rr);
                        self.asm.unpcklpd(SCRATCH_FP2, SCRATCH_FP2);
                    }
                    load_addr_reg(self, lhs, SCRATCH_GP1);
                    let (lhs_m0, lhs_m1) = mem_pair(lhs_off, SCRATCH_GP1)?;
                    self.asm.movdqu_xm(SCRATCH_FP1, lhs_m0);
                    // Preserve `Xmm0` in `ctx->scratch_v128` to hold hi half while computing lo half.
                    self.asm
                        .movdqu_mx(Mem::base_disp(Gp::R15, super::OFF_SCRATCH_V128), Xmm::Xmm0);
                    self.asm.movdqu_xm(Xmm::Xmm0, lhs_m1);
                    if rhs_is_splat {
                        match op {
                            FloatBinOp::Add => {
                                self.asm.addpd(SCRATCH_FP1, SCRATCH_FP2);
                                self.asm.addpd(Xmm::Xmm0, SCRATCH_FP2);
                            }
                            FloatBinOp::Sub => {
                                self.asm.subpd(SCRATCH_FP1, SCRATCH_FP2);
                                self.asm.subpd(Xmm::Xmm0, SCRATCH_FP2);
                            }
                            FloatBinOp::Mul => {
                                self.asm.mulpd(SCRATCH_FP1, SCRATCH_FP2);
                                self.asm.mulpd(Xmm::Xmm0, SCRATCH_FP2);
                            }
                            FloatBinOp::Div => {
                                self.asm.divpd(SCRATCH_FP1, SCRATCH_FP2);
                                self.asm.divpd(Xmm::Xmm0, SCRATCH_FP2);
                            }
                            _ => unreachable!(),
                        }
                    } else {
                        load_addr_reg(self, rhs, SCRATCH_GP2);
                        let (rhs_m0, rhs_m1) = mem_pair(rhs_off, SCRATCH_GP2)?;
                        self.asm.movdqu_xm(SCRATCH_FP2, rhs_m0);
                        match op {
                            FloatBinOp::Add => self.asm.addpd(SCRATCH_FP1, SCRATCH_FP2),
                            FloatBinOp::Sub => self.asm.subpd(SCRATCH_FP1, SCRATCH_FP2),
                            FloatBinOp::Mul => self.asm.mulpd(SCRATCH_FP1, SCRATCH_FP2),
                            FloatBinOp::Div => self.asm.divpd(SCRATCH_FP1, SCRATCH_FP2),
                            _ => unreachable!(),
                        }
                        self.asm.movdqu_xm(SCRATCH_FP2, rhs_m1);
                        match op {
                            FloatBinOp::Add => self.asm.addpd(Xmm::Xmm0, SCRATCH_FP2),
                            FloatBinOp::Sub => self.asm.subpd(Xmm::Xmm0, SCRATCH_FP2),
                            FloatBinOp::Mul => self.asm.mulpd(Xmm::Xmm0, SCRATCH_FP2),
                            FloatBinOp::Div => self.asm.divpd(Xmm::Xmm0, SCRATCH_FP2),
                            _ => unreachable!(),
                        }
                    }
                    load_addr_reg(self, dst, SCRATCH_GP1);
                    let (dst_m0, dst_m1) = mem_pair(dst_off, SCRATCH_GP1)?;
                    self.asm.movdqu_mx(dst_m0, SCRATCH_FP1);
                    self.asm.movdqu_mx(dst_m1, Xmm::Xmm0);
                    self.asm
                        .movdqu_xm(Xmm::Xmm0, Mem::base_disp(Gp::R15, super::OFF_SCRATCH_V128));
                }
            }
            Op::SimdOuterLoop { desc_idx, args } => {
                self.emit_simd_outer_loop(desc_idx, args, res.unwrap());
            }
            Op::Avx2ByteMask32 {
                combine,
                mem_a,
                addr_a,
                off_a,
                checked_a,
                vec_a,
                mem_b,
                addr_b,
                off_b,
                checked_b,
                vec_b,
            } => {
                let r = res.unwrap();
                let emit_stream_mem = |this: &mut Self,
                                       mem: u32,
                                       addr: Val,
                                       off64: u64,
                                       access_bytes: u64,
                                       checked: bool|
                 -> Mem {
                    if mem == 0 {
                        let ar = this.gp_read(addr, SCRATCH_GP2);
                        let guard_ok = this.layout.use_guard_pages
                            && !this.layout.memory64
                            && off64 <= u32::MAX as u64 - access_bytes;
                        let (eff_ar, eff_off) =
                            if this.layout.spectre_mitigations || (!checked && !guard_ok) {
                                this.emit_bounds_check_for_access(ar, off64, access_bytes)
                            } else {
                                (ar, off64)
                            };
                        this.mem_addr(eff_ar, eff_off)
                    } else {
                        this.emit_extra_mem_ptr(mem, addr, off64, access_bytes);
                        Mem::base(SCRATCH_GP1)
                    }
                };
                if self.isa.has_avx2 {
                    let mem_op_a =
                        emit_stream_mem(self, mem_a, addr_a, u64::from(off_a), 32, checked_a);
                    let va = self.fp_read_low16(vec_a, SCRATCH_FP1);
                    self.asm.vinserti128_yyx(SCRATCH_FP1, va, va, 1);
                    self.asm.vpcmpeqb_yym(SCRATCH_FP1, SCRATCH_FP1, mem_op_a);
                    if combine != ByteMaskCombine::None {
                        let mem_op_b =
                            emit_stream_mem(self, mem_b, addr_b, u64::from(off_b), 32, checked_b);
                        let vb = self.fp_read_low16(vec_b, SCRATCH_FP2);
                        self.asm.vinserti128_yyx(SCRATCH_FP2, vb, vb, 1);
                        self.asm.vpcmpeqb_yym(SCRATCH_FP2, SCRATCH_FP2, mem_op_b);
                        match combine {
                            ByteMaskCombine::None => unreachable!(),
                            ByteMaskCombine::And => {
                                self.asm.vpand_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                            }
                            ByteMaskCombine::Or => {
                                self.asm.vpor_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                            }
                            ByteMaskCombine::Xor => {
                                self.asm.vpxor_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                            }
                            ByteMaskCombine::MinU => {
                                self.asm.vpminub_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                            }
                            ByteMaskCombine::MaxU => {
                                self.asm.vpmaxub_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                            }
                        }
                    }
                    let d = self.gp_write_reg(r);
                    self.asm.vpmovmskb_ymm(d, SCRATCH_FP1);
                    self.gp_commit(r, d);
                } else {
                    // Exact 2×128-bit SSE2 fallback (`x64-v2`).
                    for half_off in [0u64, 16u64] {
                        let acc_bytes = if half_off == 0 { 32 } else { 16 };
                        let chk_a = if half_off == 0 {
                            checked_a
                        } else {
                            !self.layout.spectre_mitigations
                        };
                        let mem_op_a = emit_stream_mem(
                            self,
                            mem_a,
                            addr_a,
                            u64::from(off_a) + half_off,
                            acc_bytes,
                            chk_a,
                        );
                        self.asm.movdqu_xm(SCRATCH_FP1, mem_op_a);
                        let va = self.fp_read_low16(vec_a, SCRATCH_FP2);
                        self.asm.pcmpeqb(SCRATCH_FP1, va);
                        if combine != ByteMaskCombine::None {
                            self.asm.movdqu_mx(
                                Mem::base_disp(Gp::R15, super::OFF_SCRATCH_V128),
                                SCRATCH_FP1,
                            );
                            let chk_b = if half_off == 0 {
                                checked_b
                            } else {
                                !self.layout.spectre_mitigations
                            };
                            let mem_op_b = emit_stream_mem(
                                self,
                                mem_b,
                                addr_b,
                                u64::from(off_b) + half_off,
                                acc_bytes,
                                chk_b,
                            );
                            self.asm.movdqu_xm(SCRATCH_FP1, mem_op_b);
                            let vb = self.fp_read_low16(vec_b, SCRATCH_FP2);
                            self.asm.pcmpeqb(SCRATCH_FP1, vb);
                            self.asm.movdqu_xm(
                                SCRATCH_FP2,
                                Mem::base_disp(Gp::R15, super::OFF_SCRATCH_V128),
                            );
                            match combine {
                                ByteMaskCombine::None => unreachable!(),
                                ByteMaskCombine::And => self.asm.pand(SCRATCH_FP1, SCRATCH_FP2),
                                ByteMaskCombine::Or => self.asm.por(SCRATCH_FP1, SCRATCH_FP2),
                                ByteMaskCombine::Xor => self.asm.pxor(SCRATCH_FP1, SCRATCH_FP2),
                                ByteMaskCombine::MinU => {
                                    self.asm.pminub(SCRATCH_FP1, SCRATCH_FP2);
                                }
                                ByteMaskCombine::MaxU => {
                                    self.asm.pmaxub(SCRATCH_FP1, SCRATCH_FP2);
                                }
                            }
                        }
                        self.asm.pmovmskb(SCRATCH_GP1, SCRATCH_FP1);
                        if half_off == 0 {
                            self.asm.mov_mr(
                                false,
                                Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP),
                                SCRATCH_GP1,
                            );
                        } else {
                            self.asm.shl_imm(false, SCRATCH_GP1, 16);
                            self.asm.or_rm(
                                false,
                                SCRATCH_GP1,
                                Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP),
                            );
                            let d = self.gp_write_reg(r);
                            if d != SCRATCH_GP1 {
                                self.asm.mov_rr(false, d, SCRATCH_GP1);
                            }
                            self.gp_commit(r, d);
                        }
                    }
                }
            }
            Op::SlpWideChain { desc_idx, args } => {
                use super::ir::{WideStep, WideStepOp};
                let desc = self.ir.wide_chains[desc_idx as usize].clone();
                let arg_vals: Vec<Val> = self.ir.pool_slice(args).to_vec();
                let dst_val = arg_vals[0];
                let load_vals = &arg_vals[1..1 + desc.n_loads as usize];
                let bcast_vals = &arg_vals[1 + desc.n_loads as usize..];
                let slot_reg = |s: u8| if s == 0 { SCRATCH_FP1 } else { SCRATCH_FP2 };
                let mem_at = |this: &mut Self, addr_v: Val, off: u32| -> Mem {
                    if let Loc::Gp(g) = this.loc(addr_v)
                        && (this.ir.memory64 || this.is_upper32_zero(addr_v))
                    {
                        return Mem::indexed(Gp::R14, g, 1, off as i32);
                    }
                    let ar = this.gp_read(addr_v, SCRATCH_GP1);
                    if ar != SCRATCH_GP1 {
                        this.asm.mov_rr(this.ir.memory64, SCRATCH_GP1, ar);
                    } else if !this.ir.memory64 {
                        this.asm.mov_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                    }
                    Mem::indexed(Gp::R14, SCRATCH_GP1, 1, off as i32)
                };
                let load_eff_into = |this: &mut Self, addr_v: Val, off: u32, dst_gp: Gp| {
                    let ar = this.gp_read(addr_v, dst_gp);
                    if ar != dst_gp {
                        this.asm.mov_rr(this.ir.memory64, dst_gp, ar);
                    } else if !this.ir.memory64 {
                        this.asm.mov_rr(false, dst_gp, dst_gp);
                    }
                    if off != 0 {
                        this.asm.add_ri(true, dst_gp, off as i32);
                    }
                };

                // Helper emitting one 128-bit chunk `c` (`off + 16*c`) in VEX/EVEX (`has_avx2`) or SSE2.
                let emit_chunk_128 = |this: &mut Self, c: u32| {
                    let delta = c * 16;
                    for &step in &desc.steps {
                        match step {
                            WideStep::Load {
                                dst_slot,
                                load_idx,
                                offset,
                            } => {
                                let m = mem_at(this, load_vals[load_idx as usize], offset + delta);
                                if this.isa.has_avx2 {
                                    this.asm.vmovdqu_xm(slot_reg(dst_slot), m);
                                } else {
                                    this.asm.movdqu_xm(slot_reg(dst_slot), m);
                                }
                            }
                            WideStep::Broadcast {
                                dst_slot,
                                bcast_idx,
                            } => {
                                let d = slot_reg(dst_slot);
                                let br = this.fp_read(bcast_vals[bcast_idx as usize], d);
                                if br != d {
                                    this.asm.movaps_rr(d, br);
                                }
                            }
                            WideStep::Bin {
                                op,
                                dst_slot,
                                lhs_slot,
                                rhs_slot,
                            } => {
                                let d = slot_reg(dst_slot);
                                let l = slot_reg(lhs_slot);
                                let r = slot_reg(rhs_slot);
                                if this.isa.has_avx2 {
                                    match op {
                                        WideStepOp::F32Add => this.asm.vaddps_xxx(d, l, r),
                                        WideStepOp::F32Sub => this.asm.vsubps_xxx(d, l, r),
                                        WideStepOp::F32Mul => this.asm.vmulps_xxx(d, l, r),
                                        WideStepOp::F32Div => this.asm.vdivps_xxx(d, l, r),
                                        WideStepOp::F64Add => this.asm.vaddpd_xxx(d, l, r),
                                        WideStepOp::F64Sub => this.asm.vsubpd_xxx(d, l, r),
                                        WideStepOp::F64Mul => this.asm.vmulpd_xxx(d, l, r),
                                        WideStepOp::F64Div => this.asm.vdivpd_xxx(d, l, r),
                                        WideStepOp::I32Add => this.asm.vpaddd_xxx(d, l, r),
                                        WideStepOp::I32Sub => this.asm.vpsubd_xxx(d, l, r),
                                        WideStepOp::I32Mul => this.asm.vpmulld_xxx(d, l, r),
                                        WideStepOp::I64Add => this.asm.vpaddq_xxx(d, l, r),
                                        WideStepOp::I64Sub => this.asm.vpsubq_xxx(d, l, r),
                                        WideStepOp::VAnd => this.asm.vpand_xxx(d, l, r),
                                        WideStepOp::VOr => this.asm.vpor_xxx(d, l, r),
                                        WideStepOp::VXor => this.asm.vpxor_xxx(d, l, r),
                                        WideStepOp::F32CanonNan => {
                                            if this.isa.has_avx512 {
                                                this.asm.vcmpps_k1_evex(0, l, l, 3);
                                                this.asm.vmovaps_k1_evex(0, d, r);
                                            } else {
                                                this.asm.vcmpps_xxxi(Xmm::Xmm0, l, l, 0);
                                                this.asm.vblendvps_xxxx(d, r, l, Xmm::Xmm0);
                                            }
                                        }
                                        WideStepOp::F64CanonNan => {
                                            if this.isa.has_avx512 {
                                                this.asm.vcmppd_k1_evex(0, l, l, 3);
                                                this.asm.vmovapd_k1_evex(0, d, r);
                                            } else {
                                                this.asm.vcmppd_xxxi(Xmm::Xmm0, l, l, 0);
                                                this.asm.vblendvpd_xxxx(d, r, l, Xmm::Xmm0);
                                            }
                                        }
                                        _ => unreachable!(),
                                    }
                                } else {
                                    // SSE2: `d == l` and `r == 1 - d` (and `Xmm0` is clobbered).
                                    debug_assert_eq!(d, l);
                                    match op {
                                        WideStepOp::F32Add => this.asm.addps(d, r),
                                        WideStepOp::F32Sub => this.asm.subps(d, r),
                                        WideStepOp::F32Mul => this.asm.mulps(d, r),
                                        WideStepOp::F32Div => this.asm.divps(d, r),
                                        WideStepOp::F64Add => this.asm.addpd(d, r),
                                        WideStepOp::F64Sub => this.asm.subpd(d, r),
                                        WideStepOp::F64Mul => this.asm.mulpd(d, r),
                                        WideStepOp::F64Div => this.asm.divpd(d, r),
                                        WideStepOp::I32Add => this.asm.paddd(d, r),
                                        WideStepOp::I32Sub => this.asm.psubd(d, r),
                                        WideStepOp::I32Mul => this.asm.pmulld(d, r),
                                        WideStepOp::I64Add => this.asm.paddq(d, r),
                                        WideStepOp::I64Sub => this.asm.psubq(d, r),
                                        WideStepOp::VAnd => this.asm.pand(d, r),
                                        WideStepOp::VOr => this.asm.por(d, r),
                                        WideStepOp::VXor => this.asm.pxor(d, r),
                                        WideStepOp::F32CanonNan => {
                                            this.asm.movaps_rr(Xmm::Xmm0, d);
                                            this.asm.cmpps(Xmm::Xmm0, d, 0);
                                            this.asm.pxor(d, r);
                                            this.asm.pand(d, Xmm::Xmm0);
                                            this.asm.pxor(d, r);
                                        }
                                        WideStepOp::F64CanonNan => {
                                            this.asm.movaps_rr(Xmm::Xmm0, d);
                                            this.asm.cmppd(Xmm::Xmm0, d, 0);
                                            this.asm.pxor(d, r);
                                            this.asm.pand(d, Xmm::Xmm0);
                                            this.asm.pxor(d, r);
                                        }
                                        _ => unreachable!(),
                                    }
                                }
                            }
                            WideStep::BinMem {
                                op,
                                dst_slot,
                                lhs_slot,
                                load_idx,
                                offset,
                            } => {
                                let d = slot_reg(dst_slot);
                                let l = slot_reg(lhs_slot);
                                let m = mem_at(this, load_vals[load_idx as usize], offset + delta);
                                if this.isa.has_avx2 {
                                    match op {
                                        WideStepOp::F32Add => this.asm.vaddps_xxm(d, l, m),
                                        WideStepOp::F32Sub => this.asm.vsubps_xxm(d, l, m),
                                        WideStepOp::F32Mul => this.asm.vmulps_xxm(d, l, m),
                                        WideStepOp::F32Div => this.asm.vdivps_xxm(d, l, m),
                                        WideStepOp::F64Add => this.asm.vaddpd_xxm(d, l, m),
                                        WideStepOp::F64Sub => this.asm.vsubpd_xxm(d, l, m),
                                        WideStepOp::F64Mul => this.asm.vmulpd_xxm(d, l, m),
                                        WideStepOp::F64Div => this.asm.vdivpd_xxm(d, l, m),
                                        WideStepOp::I32Add => this.asm.vpaddd_xxm(d, l, m),
                                        WideStepOp::I32Sub => this.asm.vpsubd_xxm(d, l, m),
                                        WideStepOp::I32Mul => this.asm.vpmulld_xxm(d, l, m),
                                        WideStepOp::I64Add => this.asm.vpaddq_xxm(d, l, m),
                                        WideStepOp::I64Sub => this.asm.vpsubq_xxm(d, l, m),
                                        WideStepOp::VAnd => this.asm.vpand_xxm(d, l, m),
                                        WideStepOp::VOr => this.asm.vpor_xxm(d, l, m),
                                        WideStepOp::VXor => this.asm.vpxor_xxm(d, l, m),
                                        _ => unreachable!(),
                                    }
                                } else {
                                    debug_assert_eq!(d, l);
                                    this.asm.movdqu_xm(Xmm::Xmm0, m);
                                    match op {
                                        WideStepOp::F32Add => this.asm.addps(d, Xmm::Xmm0),
                                        WideStepOp::F32Sub => this.asm.subps(d, Xmm::Xmm0),
                                        WideStepOp::F32Mul => this.asm.mulps(d, Xmm::Xmm0),
                                        WideStepOp::F32Div => this.asm.divps(d, Xmm::Xmm0),
                                        WideStepOp::F64Add => this.asm.addpd(d, Xmm::Xmm0),
                                        WideStepOp::F64Sub => this.asm.subpd(d, Xmm::Xmm0),
                                        WideStepOp::F64Mul => this.asm.mulpd(d, Xmm::Xmm0),
                                        WideStepOp::F64Div => this.asm.divpd(d, Xmm::Xmm0),
                                        WideStepOp::I32Add => this.asm.paddd(d, Xmm::Xmm0),
                                        WideStepOp::I32Sub => this.asm.psubd(d, Xmm::Xmm0),
                                        WideStepOp::I32Mul => this.asm.pmulld(d, Xmm::Xmm0),
                                        WideStepOp::I64Add => this.asm.paddq(d, Xmm::Xmm0),
                                        WideStepOp::I64Sub => this.asm.psubq(d, Xmm::Xmm0),
                                        WideStepOp::VAnd => this.asm.pand(d, Xmm::Xmm0),
                                        WideStepOp::VOr => this.asm.por(d, Xmm::Xmm0),
                                        WideStepOp::VXor => this.asm.pxor(d, Xmm::Xmm0),
                                        _ => unreachable!(),
                                    }
                                }
                            }
                            WideStep::TerMem {
                                op,
                                acc_slot,
                                a_slot,
                                load_idx,
                                offset,
                            } => {
                                let acc = slot_reg(acc_slot);
                                let a = slot_reg(a_slot);
                                let m = mem_at(this, load_vals[load_idx as usize], offset + delta);
                                if this.isa.has_avx2 {
                                    match op {
                                        WideStepOp::F32Madd => this.asm.vfmadd231ps_xxm(acc, a, m),
                                        WideStepOp::F32Nmadd => {
                                            this.asm.vfnmadd231ps_xxm(acc, a, m)
                                        }
                                        WideStepOp::F64Madd => this.asm.vfmadd231pd_xxm(acc, a, m),
                                        WideStepOp::F64Nmadd => {
                                            this.asm.vfnmadd231pd_xxm(acc, a, m)
                                        }
                                        _ => unreachable!(),
                                    }
                                } else {
                                    this.asm.movdqu_xm(Xmm::Xmm0, m);
                                    match op {
                                        WideStepOp::F32Madd => {
                                            this.asm.mulps(Xmm::Xmm0, a);
                                            this.asm.addps(acc, Xmm::Xmm0);
                                        }
                                        WideStepOp::F32Nmadd => {
                                            this.asm.mulps(Xmm::Xmm0, a);
                                            this.asm.xmm_rip_op(
                                                None,
                                                0x57,
                                                Xmm::Xmm0,
                                                RelocTarget::Rodata(this.ro.f32_neg),
                                            );
                                            this.asm.addps(acc, Xmm::Xmm0);
                                        }
                                        WideStepOp::F64Madd => {
                                            this.asm.mulpd(Xmm::Xmm0, a);
                                            this.asm.addpd(acc, Xmm::Xmm0);
                                        }
                                        WideStepOp::F64Nmadd => {
                                            this.asm.mulpd(Xmm::Xmm0, a);
                                            this.asm.xmm_rip_op(
                                                Some(0x66),
                                                0x57,
                                                Xmm::Xmm0,
                                                RelocTarget::Rodata(this.ro.f64_neg),
                                            );
                                            this.asm.addpd(acc, Xmm::Xmm0);
                                        }
                                        _ => unreachable!(),
                                    }
                                }
                            }
                        }
                    }
                };

                if !self.isa.has_avx2 {
                    // Portable SSE2 (`x64-v2`) path: exact original chunk order (or buffered for `buffer_all_loads`).
                    if desc.buffer_all_loads {
                        emit_chunk_128(self, 0);
                        self.asm.movdqu_mx(
                            Mem::base_disp(Gp::R15, super::OFF_SCRATCH_V128),
                            slot_reg(desc.result_slot),
                        );
                        emit_chunk_128(self, 1);
                        self.asm
                            .movdqu_xm(Xmm::Xmm0, Mem::base_disp(Gp::R15, super::OFF_SCRATCH_V128));
                        let m0 = mem_at(self, dst_val, desc.dst_off);
                        self.asm.movdqu_mx(m0, Xmm::Xmm0);
                        let m1 = mem_at(self, dst_val, desc.dst_off + 16);
                        self.asm.movdqu_mx(m1, slot_reg(desc.result_slot));
                    } else {
                        for j in 0..u32::from(desc.chunks) {
                            let c = if desc.descending {
                                u32::from(desc.chunks) - 1 - j
                            } else {
                                j
                            };
                            emit_chunk_128(self, c);
                            let m = mem_at(self, dst_val, desc.dst_off + c * 16);
                            self.asm.movdqu_mx(m, slot_reg(desc.result_slot));
                        }
                    }
                } else {
                    // Wide AVX-512 (`ZMM`, 64 B) / AVX2 (`YMM`, 32 B) path with optional runtime overlap guard.
                    let width = u32::from(desc.chunks) * 16;
                    let dyn_checks: Vec<(Val, u32)> = if desc.need_overlap_check {
                        load_vals
                            .iter()
                            .copied()
                            .zip(desc.load_offs.iter().copied())
                            .filter(|&(la, lo)| {
                                if la == dst_val {
                                    let identical = lo == desc.dst_off;
                                    let disjoint = u64::from(lo) + u64::from(width)
                                        <= u64::from(desc.dst_off)
                                        || u64::from(desc.dst_off) + u64::from(width)
                                            <= u64::from(lo);
                                    !(identical || disjoint)
                                } else {
                                    true
                                }
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let lbl_slow = if !dyn_checks.is_empty() {
                        Some(self.asm.new_label())
                    } else {
                        None
                    };
                    let lbl_done = if !dyn_checks.is_empty() {
                        Some(self.asm.new_label())
                    } else {
                        None
                    };
                    if let Some(slow) = lbl_slow {
                        load_eff_into(self, dst_val, desc.dst_off, SCRATCH_GP1);
                        for (la, lo) in dyn_checks {
                            let ok_lbl = self.asm.new_label();
                            load_eff_into(self, la, lo, SCRATCH_GP2);
                            self.asm.sub_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                            self.asm.jcc(Cond::E, ok_lbl);
                            self.asm.add_ri(true, SCRATCH_GP2, (width - 1) as i32);
                            self.asm.cmp_ri(true, SCRATCH_GP2, (2 * width - 1) as i32);
                            self.asm.jcc(Cond::B, slow);
                            self.asm.bind(ok_lbl);
                        }
                    }

                    if self.isa.has_avx512 && desc.chunks == 4 {
                        // Single 512-bit `ZMM` pass (64 bytes!).
                        for &step in &desc.steps {
                            match step {
                                WideStep::Load {
                                    dst_slot,
                                    load_idx,
                                    offset,
                                } => {
                                    let m = mem_at(self, load_vals[load_idx as usize], offset);
                                    self.asm.vmovups_zm(slot_reg(dst_slot), m);
                                }
                                WideStep::Broadcast {
                                    dst_slot,
                                    bcast_idx,
                                } => {
                                    let d = slot_reg(dst_slot);
                                    let br = self.fp_read(bcast_vals[bcast_idx as usize], d);
                                    self.asm.vshufi32x4_zzz(d, br, br, 0x00);
                                }
                                WideStep::Bin {
                                    op,
                                    dst_slot,
                                    lhs_slot,
                                    rhs_slot,
                                } => {
                                    let d = slot_reg(dst_slot);
                                    let l = slot_reg(lhs_slot);
                                    let r = slot_reg(rhs_slot);
                                    match op {
                                        WideStepOp::F32Add => self.asm.vaddps_zzz(d, l, r),
                                        WideStepOp::F32Sub => self.asm.vsubps_zzz(d, l, r),
                                        WideStepOp::F32Mul => self.asm.vmulps_zzz(d, l, r),
                                        WideStepOp::F32Div => self.asm.vdivps_zzz(d, l, r),
                                        WideStepOp::F64Add => self.asm.vaddpd_zzz(d, l, r),
                                        WideStepOp::F64Sub => self.asm.vsubpd_zzz(d, l, r),
                                        WideStepOp::F64Mul => self.asm.vmulpd_zzz(d, l, r),
                                        WideStepOp::F64Div => self.asm.vdivpd_zzz(d, l, r),
                                        WideStepOp::I32Add => self.asm.vpaddd_zzz(d, l, r),
                                        WideStepOp::I32Sub => self.asm.vpsubd_zzz(d, l, r),
                                        WideStepOp::I32Mul => self.asm.vpmulld_zzz(d, l, r),
                                        WideStepOp::I64Add => self.asm.vpaddq_zzz(d, l, r),
                                        WideStepOp::I64Sub => self.asm.vpsubq_zzz(d, l, r),
                                        WideStepOp::VAnd => self.asm.vpandd_zzz(d, l, r),
                                        WideStepOp::VOr => self.asm.vpord_zzz(d, l, r),
                                        WideStepOp::VXor => self.asm.vpxord_zzz(d, l, r),
                                        WideStepOp::F32CanonNan => {
                                            self.asm.vcmpps_k1_evex(2, l, l, 3);
                                            self.asm.vmovaps_k1_evex(2, d, r);
                                        }
                                        WideStepOp::F64CanonNan => {
                                            self.asm.vcmppd_k1_evex(2, l, l, 3);
                                            self.asm.vmovapd_k1_evex(2, d, r);
                                        }
                                        _ => unreachable!(),
                                    }
                                }
                                WideStep::BinMem {
                                    op,
                                    dst_slot,
                                    lhs_slot,
                                    load_idx,
                                    offset,
                                } => {
                                    let d = slot_reg(dst_slot);
                                    let l = slot_reg(lhs_slot);
                                    let m = mem_at(self, load_vals[load_idx as usize], offset);
                                    match op {
                                        WideStepOp::F32Add => self.asm.vaddps_zzm(d, l, m),
                                        WideStepOp::F32Sub => self.asm.vsubps_zzm(d, l, m),
                                        WideStepOp::F32Mul => self.asm.vmulps_zzm(d, l, m),
                                        WideStepOp::F32Div => self.asm.vdivps_zzm(d, l, m),
                                        WideStepOp::F64Add => self.asm.vaddpd_zzm(d, l, m),
                                        WideStepOp::F64Sub => self.asm.vsubpd_zzm(d, l, m),
                                        WideStepOp::F64Mul => self.asm.vmulpd_zzm(d, l, m),
                                        WideStepOp::F64Div => self.asm.vdivpd_zzm(d, l, m),
                                        WideStepOp::I32Add => self.asm.vpaddd_zzm(d, l, m),
                                        WideStepOp::I32Sub => self.asm.vpsubd_zzm(d, l, m),
                                        WideStepOp::I32Mul => self.asm.vpmulld_zzm(d, l, m),
                                        WideStepOp::I64Add => self.asm.vpaddq_zzm(d, l, m),
                                        WideStepOp::I64Sub => self.asm.vpsubq_zzm(d, l, m),
                                        WideStepOp::VAnd => self.asm.vpandd_zzm(d, l, m),
                                        WideStepOp::VOr => self.asm.vpord_zzm(d, l, m),
                                        WideStepOp::VXor => self.asm.vpxord_zzm(d, l, m),
                                        _ => unreachable!(),
                                    }
                                }
                                WideStep::TerMem {
                                    op,
                                    acc_slot,
                                    a_slot,
                                    load_idx,
                                    offset,
                                } => {
                                    let acc = slot_reg(acc_slot);
                                    let a = slot_reg(a_slot);
                                    let m = mem_at(self, load_vals[load_idx as usize], offset);
                                    match op {
                                        WideStepOp::F32Madd => self.asm.vfmadd231ps_zzm(acc, a, m),
                                        WideStepOp::F32Nmadd => {
                                            self.asm.vfnmadd231ps_zzm(acc, a, m)
                                        }
                                        WideStepOp::F64Madd => self.asm.vfmadd231pd_zzm(acc, a, m),
                                        WideStepOp::F64Nmadd => {
                                            self.asm.vfnmadd231pd_zzm(acc, a, m)
                                        }
                                        _ => unreachable!(),
                                    }
                                }
                            }
                        }
                        let mdst = mem_at(self, dst_val, desc.dst_off);
                        self.asm.vmovups_mz(mdst, slot_reg(desc.result_slot));
                    } else {
                        // 256-bit `YMM` passes (`1` pass for `chunks == 2`, `2` passes for `chunks == 4` on `x64-v3`).
                        let passes = u32::from(desc.chunks) / 2;
                        for pass in 0..passes {
                            let delta = pass * 32;
                            for &step in &desc.steps {
                                match step {
                                    WideStep::Load {
                                        dst_slot,
                                        load_idx,
                                        offset,
                                    } => {
                                        let m = mem_at(
                                            self,
                                            load_vals[load_idx as usize],
                                            offset + delta,
                                        );
                                        self.asm.vmovups_ym(slot_reg(dst_slot), m);
                                    }
                                    WideStep::Broadcast {
                                        dst_slot,
                                        bcast_idx,
                                    } => {
                                        let d = slot_reg(dst_slot);
                                        let br = self.fp_read(bcast_vals[bcast_idx as usize], d);
                                        if self.isa.has_avx512 {
                                            self.asm.vinsertf32x4_yyx(d, br, br, 1);
                                        } else {
                                            self.asm.vinsertf128_yyx(d, br, br, 1);
                                        }
                                    }
                                    WideStep::Bin {
                                        op,
                                        dst_slot,
                                        lhs_slot,
                                        rhs_slot,
                                    } => {
                                        let d = slot_reg(dst_slot);
                                        let l = slot_reg(lhs_slot);
                                        let r = slot_reg(rhs_slot);
                                        match op {
                                            WideStepOp::F32Add => self.asm.vaddps_yyy(d, l, r),
                                            WideStepOp::F32Sub => self.asm.vsubps_yyy(d, l, r),
                                            WideStepOp::F32Mul => self.asm.vmulps_yyy(d, l, r),
                                            WideStepOp::F32Div => self.asm.vdivps_yyy(d, l, r),
                                            WideStepOp::F64Add => self.asm.vaddpd_yyy(d, l, r),
                                            WideStepOp::F64Sub => self.asm.vsubpd_yyy(d, l, r),
                                            WideStepOp::F64Mul => self.asm.vmulpd_yyy(d, l, r),
                                            WideStepOp::F64Div => self.asm.vdivpd_yyy(d, l, r),
                                            WideStepOp::I32Add => self.asm.vpaddd_yyy(d, l, r),
                                            WideStepOp::I32Sub => self.asm.vpsubd_yyy(d, l, r),
                                            WideStepOp::I32Mul => self.asm.vpmulld_yyy(d, l, r),
                                            WideStepOp::I64Add => self.asm.vpaddq_yyy(d, l, r),
                                            WideStepOp::I64Sub => self.asm.vpsubq_yyy(d, l, r),
                                            WideStepOp::VAnd => self.asm.vpand_yyy(d, l, r),
                                            WideStepOp::VOr => self.asm.vpor_yyy(d, l, r),
                                            WideStepOp::VXor => self.asm.vpxor_yyy(d, l, r),
                                            WideStepOp::F32CanonNan => {
                                                if self.isa.has_avx512 {
                                                    self.asm.vcmpps_k1_evex(1, l, l, 3);
                                                    self.asm.vmovaps_k1_evex(1, d, r);
                                                } else {
                                                    self.asm.vcmpeqps_yyy(Xmm::Xmm0, l, l);
                                                    self.asm.vblendvps_yyyy(d, r, l, Xmm::Xmm0);
                                                }
                                            }
                                            WideStepOp::F64CanonNan => {
                                                if self.isa.has_avx512 {
                                                    self.asm.vcmppd_k1_evex(1, l, l, 3);
                                                    self.asm.vmovapd_k1_evex(1, d, r);
                                                } else {
                                                    self.asm.vcmpeqpd_yyy(Xmm::Xmm0, l, l);
                                                    self.asm.vblendvpd_yyyy(d, r, l, Xmm::Xmm0);
                                                }
                                            }
                                            _ => unreachable!(),
                                        }
                                    }
                                    WideStep::BinMem {
                                        op,
                                        dst_slot,
                                        lhs_slot,
                                        load_idx,
                                        offset,
                                    } => {
                                        let d = slot_reg(dst_slot);
                                        let l = slot_reg(lhs_slot);
                                        let m = mem_at(
                                            self,
                                            load_vals[load_idx as usize],
                                            offset + delta,
                                        );
                                        match op {
                                            WideStepOp::F32Add => self.asm.vaddps_yym(d, l, m),
                                            WideStepOp::F32Sub => self.asm.vsubps_yym(d, l, m),
                                            WideStepOp::F32Mul => self.asm.vmulps_yym(d, l, m),
                                            WideStepOp::F32Div => self.asm.vdivps_yym(d, l, m),
                                            WideStepOp::F64Add => self.asm.vaddpd_yym(d, l, m),
                                            WideStepOp::F64Sub => self.asm.vsubpd_yym(d, l, m),
                                            WideStepOp::F64Mul => self.asm.vmulpd_yym(d, l, m),
                                            WideStepOp::F64Div => self.asm.vdivpd_yym(d, l, m),
                                            WideStepOp::I32Add => self.asm.vpaddd_yym(d, l, m),
                                            WideStepOp::I32Sub => self.asm.vpsubd_yym(d, l, m),
                                            WideStepOp::I32Mul => self.asm.vpmulld_yym(d, l, m),
                                            WideStepOp::I64Add => self.asm.vpaddq_yym(d, l, m),
                                            WideStepOp::I64Sub => self.asm.vpsubq_yym(d, l, m),
                                            WideStepOp::VAnd => self.asm.vpand_yym(d, l, m),
                                            WideStepOp::VOr => self.asm.vpor_yym(d, l, m),
                                            WideStepOp::VXor => self.asm.vpxor_yym(d, l, m),
                                            _ => unreachable!(),
                                        }
                                    }
                                    WideStep::TerMem {
                                        op,
                                        acc_slot,
                                        a_slot,
                                        load_idx,
                                        offset,
                                    } => {
                                        let acc = slot_reg(acc_slot);
                                        let a = slot_reg(a_slot);
                                        let m = mem_at(
                                            self,
                                            load_vals[load_idx as usize],
                                            offset + delta,
                                        );
                                        match op {
                                            WideStepOp::F32Madd => {
                                                self.asm.vfmadd231ps_yym(acc, a, m)
                                            }
                                            WideStepOp::F32Nmadd => {
                                                self.asm.vfnmadd231ps_yym(acc, a, m)
                                            }
                                            WideStepOp::F64Madd => {
                                                self.asm.vfmadd231pd_yym(acc, a, m)
                                            }
                                            WideStepOp::F64Nmadd => {
                                                self.asm.vfnmadd231pd_yym(acc, a, m)
                                            }
                                            _ => unreachable!(),
                                        }
                                    }
                                }
                            }
                            let mdst = mem_at(self, dst_val, desc.dst_off + delta);
                            self.asm.vmovups_my(mdst, slot_reg(desc.result_slot));
                        }
                    }
                    if let (Some(slow), Some(done)) = (lbl_slow, lbl_done) {
                        self.asm.bind(done);
                        self.wide_slow_tramps.push((slow, done, desc_idx, args));
                    }
                }
            }
            Op::V128Splat { kind, val } => {
                let r = res.unwrap();
                let d = self.fp_write_reg(r);
                if kind.scalar_ty().is_fp() {
                    let sr = self.fp_read(val, SCRATCH_FP1);
                    super::simd_lower::emit_v128_splat(
                        &mut self.asm,
                        kind,
                        d,
                        None,
                        Some(sr),
                        self.isa,
                    );
                } else {
                    let vr = self.gp_read(val, SCRATCH_GP1);
                    super::simd_lower::emit_v128_splat(
                        &mut self.asm,
                        kind,
                        d,
                        Some(vr),
                        None,
                        self.isa,
                    );
                }
                self.fp_commit(r, d);
            }
            Op::V128ExtractLane { kind, v, lane } => {
                let r = res.unwrap();
                let vr = self.fp_read(v, SCRATCH_FP1);
                if kind.scalar_ty().is_fp() {
                    let d = self.fp_write_reg(r);
                    super::simd_lower::emit_v128_extract_lane(
                        &mut self.asm,
                        kind,
                        vr,
                        lane,
                        None,
                        Some(d),
                        self.isa.has_avx2,
                    );
                    self.fp_commit(r, d);
                } else {
                    let d = self.gp_write_reg(r);
                    super::simd_lower::emit_v128_extract_lane(
                        &mut self.asm,
                        kind,
                        vr,
                        lane,
                        Some(d),
                        None,
                        self.isa.has_avx2,
                    );
                    self.gp_commit(r, d);
                }
            }
            Op::V128ReplaceLane { kind, v, x, lane } => {
                let r = res.unwrap();
                let d = self.fp_write_reg(r);
                if kind.scalar_ty().is_fp() {
                    let vr = self.fp_read(v, SCRATCH_FP1);
                    let xr = self.fp_read(x, SCRATCH_FP2);
                    super::simd_lower::emit_v128_replace_lane(
                        &mut self.asm,
                        kind,
                        d,
                        vr,
                        lane,
                        None,
                        Some(xr),
                        self.isa,
                    );
                } else {
                    let vr = self.fp_read(v, SCRATCH_FP1);
                    let xr = self.gp_read(x, SCRATCH_GP1);
                    super::simd_lower::emit_v128_replace_lane(
                        &mut self.asm,
                        kind,
                        d,
                        vr,
                        lane,
                        Some(xr),
                        None,
                        self.isa,
                    );
                }
                self.fp_commit(r, d);
            }
            Op::V128Shuffle { a, b, lanes_idx } => {
                let r = res.unwrap();
                let lanes = self.ir.v128_consts[lanes_idx as usize];
                let ar = self.fp_read(a, SCRATCH_FP1);
                let br = self.fp_read(b, SCRATCH_FP2);
                let d = self.fp_write_reg(r);
                super::simd_lower::emit_v128_shuffle(&mut self.asm, d, ar, br, &lanes, self.isa);
                self.fp_commit(r, d);
            }
            Op::V128Un { op, a } => {
                let r = res.unwrap();
                let need_low16 = matches!(
                    op,
                    0xfd62 | 0xfd67
                        ..=0xfd6a
                            | 0xfd74
                            | 0xfd75
                            | 0xfd7a
                            | 0xfd94
                            | 0xfdf8
                            | 0xfdf9
                            | 0xfdfc
                            | 0xfdfd
                ) || (!self.isa.has_avx512 && op == 0xfd4d);
                let ar = if need_low16 {
                    self.fp_read_low16(a, SCRATCH_FP1)
                } else {
                    self.fp_read(a, SCRATCH_FP1)
                };
                let d = if need_low16 {
                    self.fp_write_low16(r)
                } else {
                    self.fp_write_reg(r)
                };
                super::simd_lower::emit_v128_un_full(&mut self.asm, op, d, ar, self.ro, self.isa)?;
                self.fp_commit(r, d);
            }
            Op::V128Bin { op, a, b } => {
                let r = res.unwrap();
                let need_low16 = matches!(
                    op,
                    0xfd23..=0xfd4c
                        | 0xfd82
                        | 0xfdd5..=0xfddb
                        | 0xfde8
                        | 0xfde9
                        | 0xfdf4
                        | 0xfdf5
                );
                let d = if need_low16 {
                    self.fp_write_low16(r)
                } else {
                    self.fp_write_reg(r)
                };
                if self.isa.has_avx2 && !need_low16 {
                    // Fold spilled stack RHS (or commutative integer/bitwise LHS) directly into a 3-address VEX/EVEX memory operand!
                    if let Loc::Spill(boff) = self.loc(b) {
                        let ar = self.fp_read(a, SCRATCH_FP1);
                        if super::simd_lower::try_emit_v128_bin_mem_vex(
                            &mut self.asm,
                            op,
                            d,
                            ar,
                            Mem::base_disp(Gp::Rsp, boff),
                        ) {
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                    } else if super::simd_lower::is_bitexact_commutative_v128_bin(op)
                        && let Loc::Spill(aoff) = self.loc(a)
                    {
                        let br = self.fp_read(b, SCRATCH_FP1);
                        if super::simd_lower::try_emit_v128_bin_mem_vex(
                            &mut self.asm,
                            op,
                            d,
                            br,
                            Mem::base_disp(Gp::Rsp, aoff),
                        ) {
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                    }
                }
                let ar = if need_low16 {
                    self.fp_read_low16(a, SCRATCH_FP1)
                } else {
                    self.fp_read(a, SCRATCH_FP1)
                };
                let br = if need_low16 {
                    self.fp_read_low16(b, SCRATCH_FP2)
                } else {
                    self.fp_read(b, SCRATCH_FP2)
                };
                super::simd_lower::emit_v128_bin_full(&mut self.asm, op, d, ar, br, self.isa)?;
                self.fp_commit(r, d);
            }
            Op::V128Ternary { op, a, b, c } if matches!(op, 0xfa05..=0xfa08) => {
                // Wasm 3.0 relaxed FMA: `±(a * b) + c` (`0xfa05`=f32 madd, `0xfa06`=f32 nmadd,
                // `0xfa07`=f64 madd, `0xfa08`=f64 nmadd). Hardware FMA3 on `x64-v3`/`x64-v4`;
                // SSE2 unfused `mul + add` fallback on `x64-v2`.
                let r = res.unwrap();
                let is64 = op >= 0xfa07;
                let is_neg = (op & 1) == 0;
                let d = self.fp_write_reg(r);
                if self.isa.has_avx2 {
                    let ar = self.fp_read(a, SCRATCH_FP1);
                    let br = self.fp_read(b, SCRATCH_FP2);
                    match self.loc(c) {
                        Loc::Xmm(cx) => {
                            if d == cx {
                                match (is64, is_neg) {
                                    (false, false) => self.asm.vfmadd231ps(d, ar, br),
                                    (false, true) => self.asm.vfnmadd231ps(d, ar, br),
                                    (true, false) => self.asm.vfmadd231pd(d, ar, br),
                                    (true, true) => self.asm.vfnmadd231pd(d, ar, br),
                                }
                            } else if d == ar {
                                match (is64, is_neg) {
                                    (false, false) => self.asm.vfmadd213ps(d, br, cx),
                                    (false, true) => self.asm.vfnmadd213ps(d, br, cx),
                                    (true, false) => self.asm.vfmadd213pd(d, br, cx),
                                    (true, true) => self.asm.vfnmadd213pd(d, br, cx),
                                }
                            } else if d == br {
                                match (is64, is_neg) {
                                    (false, false) => self.asm.vfmadd213ps(d, ar, cx),
                                    (false, true) => self.asm.vfnmadd213ps(d, ar, cx),
                                    (true, false) => self.asm.vfmadd213pd(d, ar, cx),
                                    (true, true) => self.asm.vfnmadd213pd(d, ar, cx),
                                }
                            } else {
                                self.asm.vmovaps_rr(d, cx);
                                match (is64, is_neg) {
                                    (false, false) => self.asm.vfmadd231ps(d, ar, br),
                                    (false, true) => self.asm.vfnmadd231ps(d, ar, br),
                                    (true, false) => self.asm.vfmadd231pd(d, ar, br),
                                    (true, true) => self.asm.vfnmadd231pd(d, ar, br),
                                }
                            }
                        }
                        Loc::Spill(coff) => {
                            let cm = Mem::base_disp(Gp::Rsp, coff);
                            if d == ar {
                                match (is64, is_neg) {
                                    (false, false) => self.asm.vfmadd213ps_xxm(d, br, cm),
                                    (false, true) => self.asm.vfnmadd213ps_xxm(d, br, cm),
                                    (true, false) => self.asm.vfmadd213pd_xxm(d, br, cm),
                                    (true, true) => self.asm.vfnmadd213pd_xxm(d, br, cm),
                                }
                            } else if d == br {
                                match (is64, is_neg) {
                                    (false, false) => self.asm.vfmadd213ps_xxm(d, ar, cm),
                                    (false, true) => self.asm.vfnmadd213ps_xxm(d, ar, cm),
                                    (true, false) => self.asm.vfmadd213pd_xxm(d, ar, cm),
                                    (true, true) => self.asm.vfnmadd213pd_xxm(d, ar, cm),
                                }
                            } else {
                                self.asm.vmovdqu_xm(d, cm);
                                match (is64, is_neg) {
                                    (false, false) => self.asm.vfmadd231ps(d, ar, br),
                                    (false, true) => self.asm.vfnmadd231ps(d, ar, br),
                                    (true, false) => self.asm.vfmadd231pd(d, ar, br),
                                    (true, true) => self.asm.vfnmadd231pd(d, ar, br),
                                }
                            }
                        }
                        _ => unreachable!(),
                    }
                } else {
                    // SSE2 (`x64-v2`) fallback: `(is_neg ? -a : a) * b + c` (100% alias-safe via `ctx_v128_tmp`).
                    let cr = self.fp_read(c, SCRATCH_FP2);
                    self.asm
                        .movdqu_mx(Mem::base_disp(Gp::R15, super::OFF_SCRATCH_V128), cr);
                    let ar = self.fp_read(a, SCRATCH_FP1);
                    let br = self.fp_read(b, SCRATCH_FP2);
                    let mul_op = if is64 { 0xfdf2 } else { 0xfde6 };
                    let add_op = if is64 { 0xfdf0 } else { 0xfde4 };
                    if is_neg {
                        // Compute `d = (-a) * b` without clobbering `b` if `d == b`
                        let b_save = if d == br {
                            self.asm.movaps_rr(SCRATCH_FP2, br);
                            SCRATCH_FP2
                        } else {
                            br
                        };
                        self.asm.movaps_rr(d, ar);
                        if is64 {
                            self.asm.xmm_rip_op(
                                Some(0x66),
                                0x57,
                                d,
                                RelocTarget::Rodata(self.ro.f64_neg),
                            );
                        } else {
                            self.asm.xmm_rip_op(
                                None,
                                0x57,
                                d,
                                RelocTarget::Rodata(self.ro.f32_neg),
                            );
                        }
                        super::simd_lower::emit_v128_bin_full(
                            &mut self.asm,
                            mul_op,
                            d,
                            d,
                            b_save,
                            self.isa,
                        )?;
                    } else {
                        super::simd_lower::emit_v128_bin_full(
                            &mut self.asm,
                            mul_op,
                            d,
                            ar,
                            br,
                            self.isa,
                        )?;
                    }
                    self.asm.movdqu_xm(
                        SCRATCH_FP2,
                        Mem::base_disp(Gp::R15, super::OFF_SCRATCH_V128),
                    );
                    super::simd_lower::emit_v128_bin_full(
                        &mut self.asm,
                        add_op,
                        d,
                        d,
                        SCRATCH_FP2,
                        self.isa,
                    )?;
                }
                self.fp_commit(r, d);
            }
            Op::V128Ternary { op: _, a, b, c } => {
                let r = res.unwrap();
                if self.isa.has_avx512
                    && let Loc::Xmm(cx) = self.loc(c)
                {
                    let ar = self.fp_read(a, SCRATCH_FP1);
                    let br = self.fp_read(b, SCRATCH_FP2);
                    let d = self.fp_write_reg(r);
                    if d == ar {
                        self.asm.vpternlogd_xxx(d, br, cx, 0xe4);
                    } else if d == br {
                        self.asm.vpternlogd_xxx(d, ar, cx, 0xd8);
                    } else if d == cx {
                        self.asm.vpternlogd_xxx(d, ar, br, 0xca);
                    } else {
                        self.asm.movaps_rr(d, ar);
                        self.asm.vpternlogd_xxx(d, br, cx, 0xe4);
                    }
                    self.fp_commit(r, d);
                    return Ok(());
                }
                let c_in_tmp = if let Loc::Xmm(cx) = self.loc(c) {
                    let _ = cx;
                    false
                } else {
                    let cr = self.fp_read(c, SCRATCH_FP2);
                    self.asm
                        .movdqu_mx(Mem::base_disp(Gp::R15, super::OFF_SCRATCH_V128), cr);
                    true
                };
                let cx = match self.loc(c) {
                    Loc::Xmm(x) => x,
                    _ => SCRATCH_FP2,
                };
                let ar = self.fp_read(a, SCRATCH_FP1);
                let br = self.fp_read(b, SCRATCH_FP2);
                let d = self.fp_write_reg(r);
                super::simd_lower::emit_v128_bitselect(
                    &mut self.asm,
                    d,
                    ar,
                    br,
                    c_in_tmp,
                    cx,
                    self.isa,
                );
                self.fp_commit(r, d);
            }
            Op::V128ToI32 { op, a } => {
                let r = res.unwrap();
                let ar = self.fp_read_low16(a, SCRATCH_FP1);
                let d = self.gp_write_reg(r);
                super::simd_lower::emit_v128_to_i32(&mut self.asm, op, d, ar, self.isa)?;
                self.gp_commit(r, d);
            }
            Op::V128Shift { op, v, shift } => {
                let r = res.unwrap();
                if matches!(op, 0xfd8b..=0xfd8d | 0xfdab..=0xfdad | 0xfdcb | 0xfdcd)
                    && let Loc::Remat(RematConst::I32(c)) = self.loc(shift)
                {
                    let vr = self.fp_read(v, SCRATCH_FP1);
                    let d = self.fp_write_reg(r);
                    super::simd_lower::emit_v128_shift_imm(
                        &mut self.asm,
                        op,
                        d,
                        vr,
                        c as u32,
                        self.isa,
                    );
                    self.fp_commit(r, d);
                    return Ok(());
                }
                let need_low16 = op == 0xfd6c;
                let vr = if need_low16 {
                    self.fp_read_low16(v, SCRATCH_FP1)
                } else {
                    self.fp_read(v, SCRATCH_FP1)
                };
                let sr = self.gp_read(shift, SCRATCH_GP1);
                let d = if need_low16 {
                    self.fp_write_low16(r)
                } else {
                    self.fp_write_reg(r)
                };
                super::simd_lower::emit_v128_shift(&mut self.asm, op, d, vr, sr, self.isa)?;
                self.fp_commit(r, d);
            }
            Op::Call { func, args, rets } => self.emit_call_abi(args, rets, None, Some(func))?,
            Op::CallIndirect {
                ci_id,
                idx,
                args,
                rets,
            } => self.emit_call_abi(args, rets, Some((ci_id, idx)), None)?,
            Op::ExnAlloc { tag, args } => {
                let r = res.unwrap();
                let (ref fields, rec_size) = self.layout.tag_layouts[tag as usize];
                let arg_vals: Vec<Val> = self.ir.pool_slice(args).to_vec();
                let field_specs: Vec<(Ty, i32)> = fields.clone();
                if self.layout.is_store {
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(Gp::R15, OFF_STORE_TAG_IDS),
                    );
                    self.asm.mov_rm(
                        false,
                        SCRATCH_GP1,
                        Mem::base_disp(SCRATCH_GP1, (tag as i32) * 4),
                    );
                    self.asm.mov_ri32(SCRATCH_GP2, rec_size);
                    self.asm
                        .call_reloc(RelocTarget::Helper(HELPER_STORE_EXN_ALLOC));
                    let prop = self.trap_prop_lbl();
                    self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                    self.asm.jcc(Cond::Ne, prop);
                    // `SCRATCH_GP2 (R10)` holds `exn_ptr` (with `global_tag_id` already written at `+0`).
                    self.asm
                        .mov_mr(true, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP), SCRATCH_GP2);
                    self.asm.mov_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    for (av, (ty, foff)) in arg_vals.into_iter().zip(field_specs) {
                        let mem = Mem::base_disp(SCRATCH_GP1, foff);
                        if ty.is_fp() {
                            let xr = self.fp_read(av, SCRATCH_FP1);
                            emit_fp_store(&mut self.asm, mem, xr, ty);
                        } else {
                            let gr = self.gp_read(av, SCRATCH_GP2);
                            self.asm.mov_mr(ty == Ty::I64, mem, gr);
                        }
                    }
                    let d = self.gp_write_reg(r);
                    self.asm
                        .mov_rm(true, d, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP));
                    self.gp_commit(r, d);
                } else {
                    let exn_off = self.layout.exn_state_off.expect("exn_state_off missing");
                    let lbl_oom = self.asm.new_label();
                    let lbl_ok = self.asm.new_label();
                    self.asm
                        .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, exn_off + 16));
                    self.asm.mov_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    self.asm.add_ri(true, SCRATCH_GP2, rec_size as i32);
                    self.asm
                        .cmp_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, exn_off + 24));
                    self.asm.jcc(Cond::A, lbl_oom);
                    self.asm
                        .mov_mr(true, Mem::base_disp(Gp::R15, exn_off + 16), SCRATCH_GP2);
                    self.asm
                        .mov_mr(true, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP), SCRATCH_GP1);
                    self.asm
                        .add_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, exn_off + 8));
                    self.asm
                        .mov_mi32(false, Mem::base_disp(SCRATCH_GP1, 0), tag as i32);
                    self.asm.mov_mi32(false, Mem::base_disp(SCRATCH_GP1, 4), 0);
                    for (av, (ty, foff)) in arg_vals.into_iter().zip(field_specs) {
                        let mem = Mem::base_disp(SCRATCH_GP1, foff);
                        if ty.is_fp() {
                            let xr = self.fp_read(av, SCRATCH_FP1);
                            emit_fp_store(&mut self.asm, mem, xr, ty);
                        } else {
                            let gr = self.gp_read(av, SCRATCH_GP2);
                            self.asm.mov_mr(ty == Ty::I64, mem, gr);
                        }
                    }
                    let d = self.gp_write_reg(r);
                    self.asm
                        .mov_rm(true, d, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP));
                    self.gp_commit(r, d);
                    self.asm.jmp(lbl_ok);
                    self.asm.bind(lbl_oom);
                    self.asm
                        .mov_ri32(SCRATCH_GP1, u32::from(super::TRAP_ALLOC_FAILED));
                    let ep = self.epilogue_trap_lbl();
                    self.asm.jmp(ep);
                    self.asm.bind(lbl_ok);
                }
            }
            Op::ExnSetActive(h) => {
                let hr = self.gp_read(h, SCRATCH_GP1);
                if self.layout.is_store {
                    self.asm
                        .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                    self.asm
                        .mov_mr(true, Mem::base_disp(SCRATCH_GP2, STORE_OFF_EXN_ACTIVE), hr);
                } else {
                    let exn_off = self.layout.exn_state_off.expect("exn_state_off missing");
                    self.asm.mov_mr(true, Mem::base_disp(Gp::R15, exn_off), hr);
                }
            }
            Op::ExnGetActive => {
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                if self.layout.is_store {
                    self.asm
                        .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                    self.asm
                        .mov_rm(true, d, Mem::base_disp(SCRATCH_GP1, STORE_OFF_EXN_ACTIVE));
                } else {
                    let exn_off = self.layout.exn_state_off.expect("exn_state_off missing");
                    self.asm.mov_rm(true, d, Mem::base_disp(Gp::R15, exn_off));
                }
                self.gp_commit(r, d);
            }
            Op::ExnClearActive => {
                self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                if self.layout.is_store {
                    self.asm
                        .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                    self.asm.mov_mr(
                        true,
                        Mem::base_disp(SCRATCH_GP2, STORE_OFF_EXN_ACTIVE),
                        SCRATCH_GP1,
                    );
                } else {
                    let exn_off = self.layout.exn_state_off.expect("exn_state_off missing");
                    self.asm
                        .mov_mr(true, Mem::base_disp(Gp::R15, exn_off), SCRATCH_GP1);
                }
            }
            Op::ExnGetTag(h) => {
                let r = res.unwrap();
                let hr = self.gp_read(h, SCRATCH_GP2);
                let d = self.gp_write_reg(r);
                if self.layout.is_store {
                    self.asm.mov_rm(false, d, Mem::base_disp(hr, 0));
                } else {
                    let exn_off = self.layout.exn_state_off.expect("exn_state_off missing");
                    self.asm
                        .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, exn_off + 8));
                    self.asm.add_rr(true, SCRATCH_GP1, hr);
                    self.asm.mov_rm(false, d, Mem::base_disp(SCRATCH_GP1, 0));
                }
                self.gp_commit(r, d);
            }
            Op::TagId(tag) => {
                let r = res.unwrap();
                self.asm.mov_rm(
                    true,
                    SCRATCH_GP1,
                    Mem::base_disp(Gp::R15, OFF_STORE_TAG_IDS),
                );
                let d = self.gp_write_reg(r);
                self.asm
                    .mov_rm(false, d, Mem::base_disp(SCRATCH_GP1, (tag as i32) * 4));
                self.gp_commit(r, d);
            }
            Op::FuncRef(func) => {
                let r = res.unwrap();
                self.asm.mov_rm(
                    true,
                    SCRATCH_GP1,
                    Mem::base_disp(Gp::R15, OFF_STORE_FUNC_REFS),
                );
                let d = self.gp_write_reg(r);
                self.asm
                    .mov_rm(true, d, Mem::base_disp(SCRATCH_GP1, (func as i32) * 8));
                self.gp_commit(r, d);
            }
            Op::ExnGetPayload {
                handle,
                tag,
                field,
                ty,
            } => {
                let r = res.unwrap();
                let foff = self.layout.tag_layouts[tag as usize].0[field as usize].1;
                let hr = self.gp_read(handle, SCRATCH_GP2);
                let mem = if self.layout.is_store {
                    Mem::base_disp(hr, foff)
                } else {
                    let exn_off = self.layout.exn_state_off.expect("exn_state_off missing");
                    self.asm
                        .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, exn_off + 8));
                    self.asm.add_rr(true, SCRATCH_GP1, hr);
                    Mem::base_disp(SCRATCH_GP1, foff)
                };
                if ty.is_fp() {
                    let d = self.fp_write_reg(r);
                    match ty {
                        Ty::F32 => self.asm.movss_xm(d, mem),
                        Ty::F64 => self.asm.movsd_xm(d, mem),
                        Ty::V128 => self.asm.movdqu_xm(d, mem),
                        _ => unreachable!(),
                    }
                    self.fp_commit(r, d);
                } else {
                    let d = self.gp_write_reg(r);
                    self.asm.mov_rm(ty == Ty::I64, d, mem);
                    self.gp_commit(r, d);
                }
            }
            Op::PgoFuncEnter(def_idx) => {
                if let Some(ref pgo) = self.layout.pgo_gen {
                    let off = (crate::pgo::WTPGO1_HEADER_BYTES as i32)
                        .checked_add((def_idx as i32) * 8)
                        .ok_or("x64: PgoFuncEnter offset overflow")?;
                    self.asm
                        .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, pgo.ctx_ptr_off));
                    self.asm
                        .mov_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, off));
                    self.asm.add_ri(true, SCRATCH_GP2, 1);
                    self.asm
                        .mov_mr(true, Mem::base_disp(SCRATCH_GP1, off), SCRATCH_GP2);
                }
            }
            Op::PgoRecordCi { site, ci_id, idx } => {
                if let Some(ref pgo) = self.layout.pgo_gen {
                    let ci = self.layout.ci_tables[ci_id as usize];
                    let is64 = ci.is_call_ref || ci.table_is64;
                    let ir = self.gp_read(idx, SCRATCH_GP2);
                    if ir != SCRATCH_GP2 {
                        self.asm.mov_rr(is64, SCRATCH_GP2, ir);
                    }
                    let lbl_done = self.asm.new_label();
                    // Resolve `(ci_id, SCRATCH_GP2) -> Rax = 1-based tag (func_idx + 1)`, or jump `lbl_done` if invalid/null.
                    if ci.is_call_ref {
                        self.asm.mov_rr(true, Gp::Rax, SCRATCH_GP2);
                        self.asm.test_rr(true, Gp::Rax, Gp::Rax);
                        self.asm.jcc(Cond::E, lbl_done);
                    } else if ci.dyn_table_desc_off >= 0 {
                        if ci.table_is64 {
                            self.asm.mov_rm(
                                false,
                                SCRATCH_GP1,
                                Mem::base_disp(Gp::R15, ci.dyn_table_desc_off + 8),
                            );
                            self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                        } else {
                            self.asm.cmp_rm(
                                false,
                                SCRATCH_GP2,
                                Mem::base_disp(Gp::R15, ci.dyn_table_desc_off + 8),
                            );
                        }
                        self.asm.jcc(Cond::Ae, lbl_done);
                        self.asm.mov_rm(
                            true,
                            SCRATCH_GP1,
                            Mem::base_disp(Gp::R15, ci.dyn_table_desc_off),
                        );
                        self.asm.mov_rm(
                            true,
                            Gp::Rax,
                            Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 8, 0),
                        );
                        self.asm.test_rr(true, Gp::Rax, Gp::Rax);
                        self.asm.jcc(Cond::E, lbl_done);
                    } else {
                        if ci.span == 0 || ci.pgo_func_id_ro_off == 0 {
                            self.asm.jmp(lbl_done);
                        } else {
                            if ci.table_is64 {
                                self.asm.mov_ri32(SCRATCH_GP1, ci.table_len);
                                self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                            } else {
                                self.asm.cmp_ri(false, SCRATCH_GP2, ci.table_len as i32);
                            }
                            self.asm.jcc(Cond::Ae, lbl_done);
                            if ci.min_slot > 0 {
                                self.asm.sub_ri(false, SCRATCH_GP2, ci.min_slot as i32);
                            }
                            self.asm.cmp_ri(false, SCRATCH_GP2, ci.span as i32);
                            self.asm.jcc(Cond::Ae, lbl_done);
                            self.asm
                                .lea_rip(SCRATCH_GP1, RelocTarget::Rodata(ci.pgo_func_id_ro_off));
                            self.asm.mov_rm(
                                false,
                                Gp::Rax,
                                Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 4, 0),
                            );
                            self.asm.test_rr(false, Gp::Rax, Gp::Rax);
                            self.asm.jcc(Cond::E, lbl_done);
                        }
                    }
                    // `Eax = func_idx` (0-based). Update Boyer-Moore 24-byte slot:
                    //   +0: total_hits (u64), +8: top_hits (u64), +16: top_target (u32)
                    self.asm.sub_ri(false, Gp::Rax, 1);
                    let slot_off = (crate::pgo::WTPGO1_HEADER_BYTES as i32)
                        .checked_add((pgo.n_defs as i32) * 8)
                        .and_then(|v| {
                            v.checked_add((site as i32) * (crate::pgo::WTPGO1_CI_SITE_BYTES as i32))
                        })
                        .ok_or("x64: PgoRecordCi slot offset overflow")?;
                    self.asm
                        .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, pgo.ctx_ptr_off));
                    self.asm.add_ri(true, SCRATCH_GP1, slot_off);
                    // total_hits += 1
                    self.asm
                        .mov_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 0));
                    self.asm.add_ri(true, SCRATCH_GP2, 1);
                    self.asm
                        .mov_mr(true, Mem::base_disp(SCRATCH_GP1, 0), SCRATCH_GP2);
                    // Load top_hits -> SCRATCH_GP2
                    self.asm
                        .mov_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 8));
                    let lbl_miss = self.asm.new_label();
                    let lbl_zero = self.asm.new_label();
                    self.asm
                        .cmp_rm(false, Gp::Rax, Mem::base_disp(SCRATCH_GP1, 16));
                    self.asm.jcc(Cond::Ne, lbl_miss);
                    // Hit: top_hits += 1
                    self.asm.add_ri(true, SCRATCH_GP2, 1);
                    self.asm
                        .mov_mr(true, Mem::base_disp(SCRATCH_GP1, 8), SCRATCH_GP2);
                    self.asm.jmp(lbl_done);
                    self.asm.bind(lbl_miss);
                    self.asm.test_rr(true, SCRATCH_GP2, SCRATCH_GP2);
                    self.asm.jcc(Cond::E, lbl_zero);
                    // Decrement: top_hits -= 1
                    self.asm.sub_ri(true, SCRATCH_GP2, 1);
                    self.asm
                        .mov_mr(true, Mem::base_disp(SCRATCH_GP1, 8), SCRATCH_GP2);
                    self.asm.jmp(lbl_done);
                    self.asm.bind(lbl_zero);
                    // Replace candidate: top_target = func_idx, top_hits = 1
                    self.asm
                        .mov_mr(false, Mem::base_disp(SCRATCH_GP1, 16), Gp::Rax);
                    self.asm.mov_mi32(true, Mem::base_disp(SCRATCH_GP1, 8), 1);
                    self.asm.bind(lbl_done);
                }
            }
            Op::CiCheckTarget {
                ci_id,
                idx,
                expected_func,
            } => {
                let r = res.unwrap();
                let ci = self.layout.ci_tables[ci_id as usize];
                let is64 = ci.is_call_ref || ci.table_is64;
                let ir = self.gp_read(idx, SCRATCH_GP2);
                if ir != SCRATCH_GP2 {
                    self.asm.mov_rr(is64, SCRATCH_GP2, ir);
                }
                let d = self.gp_write_reg(r);
                let lbl_false = self.asm.new_label();
                let lbl_done = self.asm.new_label();
                if ci.is_call_ref {
                    self.asm.mov_ri64(SCRATCH_GP1, u64::from(expected_func) + 1);
                    self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    self.asm.setcc(Cond::E, d);
                    self.asm.movzx_rr8(d, d);
                    self.asm.jmp(lbl_done);
                } else if ci.dyn_table_desc_off >= 0 {
                    if ci.table_is64 {
                        self.asm.mov_rm(
                            false,
                            SCRATCH_GP1,
                            Mem::base_disp(Gp::R15, ci.dyn_table_desc_off + 8),
                        );
                        self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    } else {
                        self.asm.cmp_rm(
                            false,
                            SCRATCH_GP2,
                            Mem::base_disp(Gp::R15, ci.dyn_table_desc_off + 8),
                        );
                    }
                    self.asm.jcc(Cond::Ae, lbl_false);
                    self.emit_speculation_barrier();
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(Gp::R15, ci.dyn_table_desc_off),
                    );
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP2,
                        Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 8, 0),
                    );
                    self.asm.mov_ri64(SCRATCH_GP1, u64::from(expected_func) + 1);
                    self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    self.asm.setcc(Cond::E, d);
                    self.asm.movzx_rr8(d, d);
                    self.asm.jmp(lbl_done);
                } else if ci.span > 0 {
                    if ci.table_is64 {
                        self.asm.mov_ri32(SCRATCH_GP1, ci.table_len);
                        self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    } else {
                        self.asm.cmp_ri(false, SCRATCH_GP2, ci.table_len as i32);
                    }
                    self.asm.jcc(Cond::Ae, lbl_false);
                    self.emit_speculation_barrier();
                    if ci.min_slot > 0 {
                        self.asm.sub_ri(false, SCRATCH_GP2, ci.min_slot as i32);
                    }
                    self.asm.cmp_ri(false, SCRATCH_GP2, ci.span as i32);
                    self.asm.jcc(Cond::Ae, lbl_false);
                    self.emit_speculation_barrier();
                    self.asm
                        .lea_rip(SCRATCH_GP1, RelocTarget::Rodata(ci.rodata_off));
                    self.asm
                        .movsxd_rm(SCRATCH_GP2, Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 4, 0));
                    self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    self.asm
                        .lea_rip(SCRATCH_GP1, RelocTarget::Func(expected_func));
                    self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    self.asm.setcc(Cond::E, d);
                    self.asm.movzx_rr8(d, d);
                    self.asm.jmp(lbl_done);
                }
                self.asm.bind(lbl_false);
                self.asm.xor_rr(false, d, d);
                self.asm.bind(lbl_done);
                self.gp_commit(r, d);
            }
            Op::GcNull | Op::ExternNull => {
                let r = res.unwrap();
                if !matches!(self.loc(r), Loc::Remat(_)) {
                    let d = self.gp_write_reg(r);
                    self.asm.xor_rr(false, d, d);
                    self.gp_commit(r, d);
                }
            }
            Op::GcConstI31(enc) => {
                let r = res.unwrap();
                if !matches!(self.loc(r), Loc::Remat(_)) {
                    let d = self.gp_write_reg(r);
                    self.asm.mov_ri64(d, u64::from(enc));
                    self.gp_commit(r, d);
                }
            }
            Op::ExternConstI31(enc) => {
                let r = res.unwrap();
                if !matches!(self.loc(r), Loc::Remat(_)) {
                    let d = self.gp_write_reg(r);
                    self.asm.mov_ri64(d, GC_EXT_I31_TAG_HI | u64::from(enc));
                    self.gp_commit(r, d);
                }
            }
            Op::RefEq(a, b) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let br = self.gp_read(b, SCRATCH_GP2);
                self.asm.cmp_rr(true, ar, br);
                let d = self.gp_write_reg(r);
                self.asm.setcc(Cond::E, d);
                self.asm.movzx_rr8(d, d);
                self.gp_commit(r, d);
            }
            Op::RefI31(x) => {
                let r = res.unwrap();
                let xr = self.gp_read(x, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.lea(false, d, Mem::indexed(xr, xr, 1, 1));
                self.gp_commit(r, d);
                self.mark_known_nonnull(r);
            }
            Op::I31GetS(v) => {
                let r = res.unwrap();
                let vr = self.gp_read(v, SCRATCH_GP1);
                if !self.is_known_nonnull(v) {
                    let trap = self.trap_ci_lbl();
                    self.asm.test_rr(true, vr, vr);
                    self.asm.jcc(Cond::E, trap);
                    self.mark_known_nonnull(v);
                }
                let d = self.gp_write_reg(r);
                if d != vr {
                    self.asm.mov_rr(false, d, vr);
                }
                self.asm.sar_imm(false, d, 1);
                self.gp_commit(r, d);
            }
            Op::I31GetU(v) => {
                let r = res.unwrap();
                let vr = self.gp_read(v, SCRATCH_GP1);
                if !self.is_known_nonnull(v) {
                    let trap = self.trap_ci_lbl();
                    self.asm.test_rr(true, vr, vr);
                    self.asm.jcc(Cond::E, trap);
                    self.mark_known_nonnull(v);
                }
                let d = self.gp_write_reg(r);
                if d != vr {
                    self.asm.mov_rr(false, d, vr);
                }
                self.asm.shr_imm(false, d, 1);
                self.gp_commit(r, d);
            }
            Op::ExternConvertAny(v) => {
                let r = res.unwrap();
                let vr = self.gp_read(v, SCRATCH_GP2);
                let d = self.gp_write_reg(r);
                if d != vr {
                    self.asm.mov_rr(true, d, vr);
                }
                let lbl_done = self.asm.new_label();
                let lbl_i31 = self.asm.new_label();
                self.asm.test_rr(true, d, d);
                self.asm.jcc(Cond::E, lbl_done);
                self.asm.test_ri(false, d, 1);
                self.asm.jcc(Cond::Ne, lbl_i31);
                let tmp = if d == SCRATCH_GP1 {
                    SCRATCH_GP2
                } else {
                    SCRATCH_GP1
                };
                self.asm.mov_rm(false, tmp, Mem::base(d));
                self.asm.and_ri(false, tmp, 6);
                self.asm
                    .cmp_ri(false, tmp, GC_HDR_KIND_INTERNAL_EXTERN as i32);
                self.asm.jcc(Cond::Ne, lbl_done);
                self.asm.mov_rm(true, d, Mem::base_disp(d, 8));
                self.asm.jmp(lbl_done);
                self.asm.bind(lbl_i31);
                self.asm.mov_ri64(tmp, GC_EXT_I31_TAG_HI);
                self.asm.or_rr(true, d, tmp);
                self.asm.bind(lbl_done);
                self.gp_commit(r, d);
            }
            Op::AnyConvertExtern(v) => {
                let r = res.unwrap();
                let gc_off = self
                    .layout
                    .gc
                    .as_ref()
                    .ok_or("x64: AnyConvertExtern without GcCtxLayout")?
                    .gc_state_off;
                let vr = self.gp_read(v, SCRATCH_GP2);
                if vr != SCRATCH_GP2 {
                    self.asm.mov_rr(true, SCRATCH_GP2, vr);
                }
                let lbl_done = self.asm.new_label();
                let lbl_untag_i31 = self.asm.new_label();
                let lbl_box = self.asm.new_label();
                self.asm.test_rr(true, SCRATCH_GP2, SCRATCH_GP2);
                self.asm.jcc(Cond::E, lbl_done);
                self.asm.mov_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                self.asm.shr_imm(true, SCRATCH_GP1, 32);
                self.asm
                    .cmp_ri(false, SCRATCH_GP1, (GC_EXT_I31_TAG_HI >> 32) as i32);
                self.asm.jcc(Cond::E, lbl_untag_i31);
                self.asm.test_ri(true, SCRATCH_GP2, 7);
                self.asm.jcc(Cond::Ne, lbl_box);
                if self.layout.is_store {
                    let lbl_box_restore = self.asm.new_label();
                    self.asm
                        .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                    self.asm.cmp_rm(
                        true,
                        SCRATCH_GP2,
                        Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_FROM_BASE),
                    );
                    self.asm.jcc(Cond::B, lbl_box);
                    self.asm.sub_rm(
                        true,
                        SCRATCH_GP2,
                        Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_FROM_BASE),
                    );
                    self.asm.cmp_rm(
                        true,
                        SCRATCH_GP2,
                        Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_FROM_CAP),
                    );
                    self.asm.jcc(Cond::Ae, lbl_box_restore);
                    self.asm.add_rm(
                        true,
                        SCRATCH_GP2,
                        Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_FROM_BASE),
                    );
                    self.asm.jmp(lbl_done);
                    self.asm.bind(lbl_box_restore);
                    self.asm.add_rm(
                        true,
                        SCRATCH_GP2,
                        Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_FROM_BASE),
                    );
                } else {
                    self.asm.cmp_rm(
                        true,
                        SCRATCH_GP2,
                        Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_FROM_BASE),
                    );
                    self.asm.jcc(Cond::B, lbl_box);
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_FROM_BASE),
                    );
                    self.asm.add_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_FROM_CAP),
                    );
                    self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    self.asm.jcc(Cond::B, lbl_done);
                }

                // Cold path: allocate 16-byte `InternalExternBox` wrapping opaque host externref.
                self.asm.bind(lbl_box);
                self.asm
                    .mov_mr(true, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP), SCRATCH_GP2);
                self.emit_gc_alloc_fixed(16)?;
                self.asm
                    .mov_ri64(SCRATCH_GP1, u64::from(GC_HDR_KIND_INTERNAL_EXTERN));
                self.asm
                    .mov_mr(true, Mem::base_disp(SCRATCH_GP2, 0), SCRATCH_GP1);
                self.asm
                    .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP));
                self.asm
                    .mov_mr(true, Mem::base_disp(SCRATCH_GP2, 8), SCRATCH_GP1);
                self.asm.jmp(lbl_done);

                self.asm.bind(lbl_untag_i31);
                self.asm.mov_rr(false, SCRATCH_GP2, SCRATCH_GP2);

                self.asm.bind(lbl_done);
                let d = self.gp_write_reg(r);
                if d != SCRATCH_GP2 {
                    self.asm.mov_rr(true, d, SCRATCH_GP2);
                }
                self.gp_commit(r, d);
            }
            Op::StructNew { ty, fields } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let (field_defs, total_bytes) = match &gt.composite {
                    GcCompositeInfo::Struct {
                        fields,
                        total_bytes,
                        ..
                    } => (fields.as_slice(), *total_bytes),
                    _ => return Err("x64: StructNew on non-struct type".into()),
                };
                self.emit_gc_alloc_fixed(total_bytes)?;
                // `SCRATCH_GP2 (R10)` holds `new_obj`; write header + all fields BEFORE committing `r`.
                self.emit_write_gc_header(SCRATCH_GP2, gt, true);
                let fvals = self.ir.pool_slice(fields).to_vec();
                let mut zero_in_sgp1 = false;
                for (&fv, fd) in fvals.iter().zip(field_defs.iter()) {
                    let dst = Mem::base_disp(SCRATCH_GP2, fd.offset as i32);
                    match fd.storage {
                        GcStorageKind::I8
                        | GcStorageKind::I16
                        | GcStorageKind::I32
                        | GcStorageKind::I64
                        | GcStorageKind::GcRef
                        | GcStorageKind::ExternRef
                        | GcStorageKind::OtherRef => {
                            let vr = if matches!(
                                self.loc(fv),
                                Loc::Remat(RematConst::I32(0) | RematConst::I64(0))
                            ) {
                                if !zero_in_sgp1 {
                                    self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                                    zero_in_sgp1 = true;
                                }
                                SCRATCH_GP1
                            } else {
                                let vr = self.gp_read(fv, SCRATCH_GP1);
                                if vr == SCRATCH_GP1 {
                                    zero_in_sgp1 = false;
                                }
                                vr
                            };
                            match fd.storage {
                                GcStorageKind::I8 => self.asm.mov_mr8(dst, vr),
                                GcStorageKind::I16 => self.asm.mov_mr16(dst, vr),
                                GcStorageKind::I32 => self.asm.mov_mr(false, dst, vr),
                                _ => self.asm.mov_mr(true, dst, vr),
                            }
                        }
                        GcStorageKind::F32 => {
                            let fx = self.fp_read(fv, SCRATCH_FP1);
                            self.asm.movss_mx(dst, fx);
                        }
                        GcStorageKind::F64 => {
                            let fx = self.fp_read(fv, SCRATCH_FP1);
                            self.asm.movsd_mx(dst, fx);
                        }
                        GcStorageKind::V128 => {
                            let fx = self.fp_read(fv, SCRATCH_FP1);
                            self.asm.movdqu_mx(dst, fx);
                        }
                    }
                }
                let d = self.gp_write_reg(r);
                if d != SCRATCH_GP2 {
                    self.asm.mov_rr(true, d, SCRATCH_GP2);
                }
                self.gp_commit(r, d);
                self.mark_known_nonnull(r);
                self.mark_known_young(r);
                if matches!(self.loc(r), Loc::Spill(_)) {
                    self.sgp2_val = Some((r, self.asm.code.len()));
                }
            }
            Op::StructNewDefault(ty) => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let total_bytes = match gt.composite {
                    GcCompositeInfo::Struct { total_bytes, .. } => total_bytes,
                    _ => return Err("x64: StructNewDefault on non-struct type".into()),
                };
                self.emit_gc_alloc_fixed(total_bytes)?;
                self.emit_write_gc_header(SCRATCH_GP2, gt, true);
                let zero_qwords = (total_bytes - 8) / 8;
                if zero_qwords > 0 {
                    self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                    for q in 0..zero_qwords {
                        self.asm.mov_mr(
                            true,
                            Mem::base_disp(SCRATCH_GP2, 8 + (q as i32) * 8),
                            SCRATCH_GP1,
                        );
                    }
                }
                let d = self.gp_write_reg(r);
                if d != SCRATCH_GP2 {
                    self.asm.mov_rr(true, d, SCRATCH_GP2);
                }
                self.gp_commit(r, d);
                self.mark_known_nonnull(r);
                self.mark_known_young(r);
                if matches!(self.loc(r), Loc::Spill(_)) {
                    self.sgp2_val = Some((r, self.asm.code.len()));
                }
            }
            Op::StructGet {
                obj,
                ty,
                field,
                kind,
            } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let foff = match &gt.composite {
                    GcCompositeInfo::Struct { fields, .. } => fields[field as usize].offset as i32,
                    _ => return Err("x64: StructGet on non-struct type".into()),
                };
                let or = self.gp_read(obj, SCRATCH_GP2);
                if !self.is_known_nonnull(obj) {
                    let trap = self.trap_ci_lbl();
                    self.asm.test_rr(true, or, or);
                    self.asm.jcc(Cond::E, trap);
                    self.mark_known_nonnull(obj);
                }
                let mem = Mem::base_disp(or, foff);
                match kind {
                    GcFieldLoadKind::I8S => {
                        let d = self.gp_write_reg(r);
                        self.asm.movsx_rm8(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::I8U => {
                        let d = self.gp_write_reg(r);
                        self.asm.movzx_rm8(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::I16S => {
                        let d = self.gp_write_reg(r);
                        self.asm.movsx_rm16(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::I16U => {
                        let d = self.gp_write_reg(r);
                        self.asm.movzx_rm16(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::I32) => {
                        let d = self.gp_write_reg(r);
                        self.asm.mov_rm(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::I64) => {
                        let d = self.gp_write_reg(r);
                        self.asm.mov_rm(true, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::F32) => {
                        let d = self.fp_write_reg(r);
                        self.asm.movss_xm(d, mem);
                        self.fp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::F64) => {
                        let d = self.fp_write_reg(r);
                        self.asm.movsd_xm(d, mem);
                        self.fp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::V128) => {
                        let d = self.fp_write_reg(r);
                        self.asm.movdqu_xm(d, mem);
                        self.fp_commit(r, d);
                    }
                }
                if or == SCRATCH_GP2 {
                    self.sgp2_val = Some((obj, self.asm.code.len()));
                }
            }
            Op::StructSet {
                obj,
                ty,
                field,
                val,
            } => {
                let gt = self.module.gc_type(ty);
                let fd = match &gt.composite {
                    GcCompositeInfo::Struct { fields, .. } => fields[field as usize],
                    _ => return Err("x64: StructSet on non-struct type".into()),
                };
                let or = self.gp_read(obj, SCRATCH_GP2);
                if !self.is_known_nonnull(obj) {
                    let trap = self.trap_ci_lbl();
                    self.asm.test_rr(true, or, or);
                    self.asm.jcc(Cond::E, trap);
                    self.mark_known_nonnull(obj);
                }
                let mem = Mem::base_disp(or, fd.offset as i32);
                match fd.storage {
                    GcStorageKind::I8 => {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        self.asm.mov_mr8(mem, vr);
                    }
                    GcStorageKind::I16 => {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        self.asm.mov_mr16(mem, vr);
                    }
                    GcStorageKind::I32 => {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        self.asm.mov_mr(false, mem, vr);
                    }
                    GcStorageKind::I64
                    | GcStorageKind::GcRef
                    | GcStorageKind::ExternRef
                    | GcStorageKind::OtherRef => {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        self.asm.mov_mr(true, mem, vr);
                        if matches!(fd.storage, GcStorageKind::GcRef | GcStorageKind::ExternRef)
                            && !self.is_known_young(obj)
                            && self.val_needs_write_barrier(val)
                        {
                            self.emit_store_gc_write_barrier(or, Some(vr), false);
                        }
                    }
                    GcStorageKind::F32 => {
                        let fx = self.fp_read(val, SCRATCH_FP1);
                        self.asm.movss_mx(mem, fx);
                    }
                    GcStorageKind::F64 => {
                        let fx = self.fp_read(val, SCRATCH_FP1);
                        self.asm.movsd_mx(mem, fx);
                    }
                    GcStorageKind::V128 => {
                        let fx = self.fp_read(val, SCRATCH_FP1);
                        self.asm.movdqu_mx(mem, fx);
                    }
                }
                if or == SCRATCH_GP2 {
                    self.sgp2_val = Some((obj, self.asm.code.len()));
                }
            }
            Op::ArrayNew { ty, init, len } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let elem = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem,
                    _ => return Err("x64: ArrayNew on non-array type".into()),
                };
                let elem_sz = elem.byte_size();
                self.emit_gc_alloc_array_dyn(len, elem_sz)?;
                let len_ml = MoveLoc::from(self.loc(len));
                match elem {
                    GcStorageKind::F32 => {
                        emit_parallel_moves(
                            &mut self.asm,
                            &[(MoveLoc::Gp(Gp::Rsi), len_ml, Ty::I32)],
                        );
                        let fx = self.fp_read(init, SCRATCH_FP1);
                        self.asm.movd_rx(Gp::Rdx, fx);
                    }
                    GcStorageKind::F64 => {
                        emit_parallel_moves(
                            &mut self.asm,
                            &[(MoveLoc::Gp(Gp::Rsi), len_ml, Ty::I32)],
                        );
                        let fx = self.fp_read(init, SCRATCH_FP1);
                        self.asm.movq_rx(Gp::Rdx, fx);
                    }
                    GcStorageKind::V128 => {
                        emit_parallel_moves(
                            &mut self.asm,
                            &[(MoveLoc::Gp(Gp::Rsi), len_ml, Ty::I32)],
                        );
                        let fx = self.fp_read(init, SCRATCH_FP1);
                        if fx != SCRATCH_FP1 {
                            self.asm.movaps_rr(SCRATCH_FP1, fx);
                        }
                    }
                    _ => {
                        let moves = [
                            (MoveLoc::Gp(Gp::Rsi), len_ml, Ty::I32),
                            (
                                MoveLoc::Gp(Gp::Rdx),
                                MoveLoc::from(self.loc(init)),
                                self.ty(init),
                            ),
                        ];
                        emit_parallel_moves(&mut self.asm, &moves);
                    }
                }
                self.asm.movq_rx(Gp::Rdi, SCRATCH_FP2);
                self.emit_write_gc_header(Gp::Rdi, gt, false);
                self.asm.mov_mr(false, Mem::base_disp(Gp::Rdi, 4), Gp::Rsi);
                self.asm.mov_ri32(Gp::Rcx, elem_sz);
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_GC_ARRAY_FILL_RAW));
                let d = self.gp_write_reg(r);
                if d != Gp::Rax {
                    self.asm.mov_rr(true, d, Gp::Rax);
                }
                self.gp_commit(r, d);
                self.mark_known_nonnull(r);
                self.mark_known_young(r);
            }
            Op::ArrayNewDefault { ty, len } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let elem = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem,
                    _ => return Err("x64: ArrayNewDefault on non-array type".into()),
                };
                let elem_sz = elem.byte_size();
                self.emit_gc_alloc_array_dyn(len, elem_sz)?;
                let len_ml = MoveLoc::from(self.loc(len));
                emit_parallel_moves(&mut self.asm, &[(MoveLoc::Gp(Gp::Rsi), len_ml, Ty::I32)]);
                self.asm.movq_rx(Gp::Rdi, SCRATCH_FP2);
                self.emit_write_gc_header(Gp::Rdi, gt, false);
                self.asm.mov_mr(false, Mem::base_disp(Gp::Rdi, 4), Gp::Rsi);
                if elem_sz == 16 {
                    self.asm.xorps(SCRATCH_FP1, SCRATCH_FP1);
                } else {
                    self.asm.xor_rr(false, Gp::Rdx, Gp::Rdx);
                }
                self.asm.mov_ri32(Gp::Rcx, elem_sz);
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_GC_ARRAY_FILL_RAW));
                let d = self.gp_write_reg(r);
                if d != Gp::Rax {
                    self.asm.mov_rr(true, d, Gp::Rax);
                }
                self.gp_commit(r, d);
                self.mark_known_nonnull(r);
                self.mark_known_young(r);
            }
            Op::ArrayNewFixed { ty, elems } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let elem = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem,
                    _ => return Err("x64: ArrayNewFixed on non-array type".into()),
                };
                let elem_sz = elem.byte_size();
                let evals = self.ir.pool_slice(elems).to_vec();
                let byte_size = u32::try_from((8usize + evals.len() * (elem_sz as usize) + 7) & !7)
                    .map_err(|_| "x64: ArrayNewFixed byte size exceeds u32")?;
                self.emit_gc_alloc_fixed(byte_size)?;
                self.emit_write_gc_header(SCRATCH_GP2, gt, false);
                self.asm
                    .mov_mi32(false, Mem::base_disp(SCRATCH_GP2, 4), evals.len() as i32);
                let mut zero_in_sgp1 = false;
                for (i, &ev) in evals.iter().enumerate() {
                    let dst = Mem::base_disp(SCRATCH_GP2, 8 + (i as i32) * (elem_sz as i32));
                    match elem {
                        GcStorageKind::I8
                        | GcStorageKind::I16
                        | GcStorageKind::I32
                        | GcStorageKind::I64
                        | GcStorageKind::GcRef
                        | GcStorageKind::ExternRef
                        | GcStorageKind::OtherRef => {
                            let vr = if matches!(
                                self.loc(ev),
                                Loc::Remat(RematConst::I32(0) | RematConst::I64(0))
                            ) {
                                if !zero_in_sgp1 {
                                    self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                                    zero_in_sgp1 = true;
                                }
                                SCRATCH_GP1
                            } else {
                                let vr = self.gp_read(ev, SCRATCH_GP1);
                                if vr == SCRATCH_GP1 {
                                    zero_in_sgp1 = false;
                                }
                                vr
                            };
                            match elem {
                                GcStorageKind::I8 => self.asm.mov_mr8(dst, vr),
                                GcStorageKind::I16 => self.asm.mov_mr16(dst, vr),
                                GcStorageKind::I32 => self.asm.mov_mr(false, dst, vr),
                                _ => self.asm.mov_mr(true, dst, vr),
                            }
                        }
                        GcStorageKind::F32 => {
                            let fx = self.fp_read(ev, SCRATCH_FP1);
                            self.asm.movss_mx(dst, fx);
                        }
                        GcStorageKind::F64 => {
                            let fx = self.fp_read(ev, SCRATCH_FP1);
                            self.asm.movsd_mx(dst, fx);
                        }
                        GcStorageKind::V128 => {
                            let fx = self.fp_read(ev, SCRATCH_FP1);
                            self.asm.movdqu_mx(dst, fx);
                        }
                    }
                }
                let d = self.gp_write_reg(r);
                if d != SCRATCH_GP2 {
                    self.asm.mov_rr(true, d, SCRATCH_GP2);
                }
                self.gp_commit(r, d);
                self.mark_known_nonnull(r);
                self.mark_known_young(r);
                if matches!(self.loc(r), Loc::Spill(_)) {
                    self.sgp2_val = Some((r, self.asm.code.len()));
                }
            }
            Op::ArrayNewData { ty, data, src, len } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let elem = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem,
                    _ => return Err("x64: ArrayNewData on non-array type".into()),
                };
                let elem_sz = elem.byte_size();
                let drop_off = self
                    .layout
                    .data_dropped_off
                    .ok_or("x64: ArrayNewData missing data_dropped_off")?;
                let trap_oob = self.trap_oob_lbl();
                // Pre-alloc data segment bounds check (`src + len * elem_sz <= seg_len`) using ONLY R10/R11!
                let lr = self.gp_read(len, SCRATCH_GP1);
                self.asm.mov_rr(false, SCRATCH_GP2, lr);
                if elem_sz > 1 {
                    self.asm
                        .shl_imm(true, SCRATCH_GP2, elem_sz.trailing_zeros() as u8);
                }
                let sr = self.gp_read(src, SCRATCH_GP1);
                self.asm.mov_rr(false, SCRATCH_GP1, sr);
                self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                self.asm.jcc(Cond::B, trap_oob);
                let lbl_not_dropped = self.asm.new_label();
                self.asm.movzx_rm8(
                    false,
                    SCRATCH_GP1,
                    Mem::base_disp(Gp::R15, drop_off + data as i32),
                );
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::E, lbl_not_dropped);
                self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                let lbl_cmp_seg = self.asm.new_label();
                self.asm.jmp(lbl_cmp_seg);
                self.asm.bind(lbl_not_dropped);
                self.asm.lea_rip(
                    SCRATCH_GP1,
                    RelocTarget::Rodata(self.layout.passive_data_table_off),
                );
                self.asm.mov_rm(
                    false,
                    SCRATCH_GP1,
                    Mem::base_disp(SCRATCH_GP1, (data as i32) * 8 + 4),
                );
                self.asm.bind(lbl_cmp_seg);
                self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                self.asm.jcc(Cond::A, trap_oob);

                // Allocate array (with GC safepoint), then fill via `HELPER_GC_ARRAY_INIT_DATA`.
                self.emit_gc_alloc_array_dyn(len, elem_sz)?;
                let moves = [
                    (MoveLoc::Gp(Gp::Rdx), MoveLoc::from(self.loc(src)), Ty::I32),
                    (MoveLoc::Gp(Gp::Rcx), MoveLoc::from(self.loc(len)), Ty::I32),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                self.asm.movq_rx(Gp::Rdi, SCRATCH_FP2);
                self.emit_write_gc_header(Gp::Rdi, gt, false);
                self.asm.mov_mr(false, Mem::base_disp(Gp::Rdi, 4), Gp::Rcx);
                self.asm.xor_rr(false, Gp::Rsi, Gp::Rsi); // dst_elem_off = 0
                self.asm
                    .mov_ri64(Gp::R8, (u64::from(data) << 32) | u64::from(elem_sz));
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_GC_ARRAY_INIT_DATA));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
                let d = self.gp_write_reg(r);
                // The segment initializer is an integer-only leaf without a safepoint.
                self.asm.movq_rx(d, SCRATCH_FP2);
                self.gp_commit(r, d);
                self.mark_known_nonnull(r);
                self.mark_known_young(r);
            }
            Op::ArrayNewElem { ty, elem, src, len } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let elem_sz = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem.byte_size(),
                    _ => return Err("x64: ArrayNewElem on non-array type".into()),
                };
                let gc_elem_desc_ro = self
                    .layout
                    .gc
                    .as_ref()
                    .ok_or("x64: ArrayNewElem missing GcCtxLayout")?
                    .gc_elem_desc_ro_off;
                let drop_off = self
                    .layout
                    .elem_dropped_off
                    .ok_or("x64: ArrayNewElem missing elem_dropped_off")?;
                let trap_oob = self.trap_oob_lbl();
                // Pre-alloc elem segment bounds check (`src + len <= seg_len`) using ONLY R10/R11!
                let lr = self.gp_read(len, SCRATCH_GP1);
                self.asm.mov_rr(false, SCRATCH_GP2, lr);
                let sr = self.gp_read(src, SCRATCH_GP1);
                self.asm.mov_rr(false, SCRATCH_GP1, sr);
                self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                let lbl_not_dropped = self.asm.new_label();
                let lbl_cmp_seg = self.asm.new_label();
                self.asm.movzx_rm8(
                    false,
                    SCRATCH_GP1,
                    Mem::base_disp(Gp::R15, drop_off + elem as i32),
                );
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::E, lbl_not_dropped);
                self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jmp(lbl_cmp_seg);
                self.asm.bind(lbl_not_dropped);
                self.asm
                    .lea_rip(SCRATCH_GP1, RelocTarget::Rodata(gc_elem_desc_ro));
                self.asm.mov_rm(
                    false,
                    SCRATCH_GP1,
                    Mem::base_disp(SCRATCH_GP1, (elem as i32) * 16 + 4),
                );
                self.asm.bind(lbl_cmp_seg);
                self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                self.asm.jcc(Cond::A, trap_oob);

                // Allocate array (with GC safepoint), then fill via `HELPER_GC_ARRAY_INIT_ELEM`.
                self.emit_gc_alloc_array_dyn(len, elem_sz)?;
                let moves = [
                    (MoveLoc::Gp(Gp::Rdx), MoveLoc::from(self.loc(src)), Ty::I32),
                    (MoveLoc::Gp(Gp::Rcx), MoveLoc::from(self.loc(len)), Ty::I32),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                self.asm.movq_rx(Gp::Rdi, SCRATCH_FP2);
                self.emit_write_gc_header(Gp::Rdi, gt, false);
                self.asm.mov_mr(false, Mem::base_disp(Gp::Rdi, 4), Gp::Rcx);
                self.asm.xor_rr(false, Gp::Rsi, Gp::Rsi);
                self.asm.mov_ri32(Gp::R8, elem);
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_GC_ARRAY_INIT_ELEM));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
                let d = self.gp_write_reg(r);
                // The segment initializer is an integer-only leaf without a safepoint.
                self.asm.movq_rx(d, SCRATCH_FP2);
                self.gp_commit(r, d);
                self.mark_known_nonnull(r);
                self.mark_known_young(r);
            }
            Op::ArrayGet {
                arr,
                idx,
                ty,
                kind,
                checked,
            } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let elem_sz = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem.byte_size(),
                    _ => return Err("x64: ArrayGet on non-array type".into()),
                };
                let ar = self.gp_read(arr, SCRATCH_GP2);
                if !checked && !self.is_known_nonnull(arr) {
                    let trap_ci = self.trap_ci_lbl();
                    self.asm.test_rr(true, ar, ar);
                    self.asm.jcc(Cond::E, trap_ci);
                    self.mark_known_nonnull(arr);
                }
                let ir = self.gp_read(idx, SCRATCH_GP1);
                if !checked {
                    let trap_oob = self.trap_oob_lbl();
                    self.asm.cmp_rm(false, ir, Mem::base_disp(ar, 4));
                    self.asm.jcc(Cond::Ae, trap_oob);
                    self.emit_speculation_barrier();
                }
                self.asm.mov_rr(false, SCRATCH_GP1, ir); // zero-ext u32 -> u64
                let mem = if elem_sz == 16 {
                    self.asm.shl_imm(true, SCRATCH_GP1, 4);
                    Mem::indexed(ar, SCRATCH_GP1, 1, 8)
                } else {
                    Mem::indexed(ar, SCRATCH_GP1, elem_sz as u8, 8)
                };
                match kind {
                    GcFieldLoadKind::I8S => {
                        let d = self.gp_write_reg(r);
                        self.asm.movsx_rm8(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::I8U => {
                        let d = self.gp_write_reg(r);
                        self.asm.movzx_rm8(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::I16S => {
                        let d = self.gp_write_reg(r);
                        self.asm.movsx_rm16(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::I16U => {
                        let d = self.gp_write_reg(r);
                        self.asm.movzx_rm16(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::I32) => {
                        let d = self.gp_write_reg(r);
                        self.asm.mov_rm(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::I64) => {
                        let d = self.gp_write_reg(r);
                        self.asm.mov_rm(true, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::F32) => {
                        let d = self.fp_write_reg(r);
                        self.asm.movss_xm(d, mem);
                        self.fp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::F64) => {
                        let d = self.fp_write_reg(r);
                        self.asm.movsd_xm(d, mem);
                        self.fp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::V128) => {
                        let d = self.fp_write_reg(r);
                        self.asm.movdqu_xm(d, mem);
                        self.fp_commit(r, d);
                    }
                }
                if ar == SCRATCH_GP2 {
                    self.sgp2_val = Some((arr, self.asm.code.len()));
                }
            }
            Op::ArraySet {
                arr,
                idx,
                val,
                ty,
                checked,
            } => {
                let gt = self.module.gc_type(ty);
                let elem = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem,
                    _ => return Err("x64: ArraySet on non-array type".into()),
                };
                let elem_sz = elem.byte_size();
                let ar = self.gp_read(arr, SCRATCH_GP2);
                if !checked && !self.is_known_nonnull(arr) {
                    let trap_ci = self.trap_ci_lbl();
                    self.asm.test_rr(true, ar, ar);
                    self.asm.jcc(Cond::E, trap_ci);
                    self.mark_known_nonnull(arr);
                }
                let ir = self.gp_read(idx, SCRATCH_GP1);
                if !checked {
                    let trap_oob = self.trap_oob_lbl();
                    self.asm.cmp_rm(false, ir, Mem::base_disp(ar, 4));
                    self.asm.jcc(Cond::Ae, trap_oob);
                    self.emit_speculation_barrier();
                }
                self.asm.mov_rr(false, SCRATCH_GP1, ir);
                if elem_sz == 16 {
                    self.asm.shl_imm(true, SCRATCH_GP1, 4);
                    self.asm
                        .lea(true, SCRATCH_GP2, Mem::indexed(ar, SCRATCH_GP1, 1, 8));
                } else {
                    self.asm.lea(
                        true,
                        SCRATCH_GP2,
                        Mem::indexed(ar, SCRATCH_GP1, elem_sz as u8, 8),
                    );
                }
                let dst = Mem::base(SCRATCH_GP2);
                match elem {
                    GcStorageKind::I8 => {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        self.asm.mov_mr8(dst, vr);
                    }
                    GcStorageKind::I16 => {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        self.asm.mov_mr16(dst, vr);
                    }
                    GcStorageKind::I32 => {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        self.asm.mov_mr(false, dst, vr);
                    }
                    GcStorageKind::I64
                    | GcStorageKind::GcRef
                    | GcStorageKind::ExternRef
                    | GcStorageKind::OtherRef => {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        self.asm.mov_mr(true, dst, vr);
                        if self.layout.is_store
                            && matches!(elem, GcStorageKind::GcRef | GcStorageKind::ExternRef)
                            && !self.is_known_young(arr)
                            && self.val_needs_write_barrier(val)
                        {
                            let ar_wb = self.gp_read(arr, SCRATCH_GP2);
                            self.emit_store_gc_write_barrier(ar_wb, Some(vr), false);
                        }
                    }
                    GcStorageKind::F32 => {
                        let fx = self.fp_read(val, SCRATCH_FP1);
                        self.asm.movss_mx(dst, fx);
                    }
                    GcStorageKind::F64 => {
                        let fx = self.fp_read(val, SCRATCH_FP1);
                        self.asm.movsd_mx(dst, fx);
                    }
                    GcStorageKind::V128 => {
                        let fx = self.fp_read(val, SCRATCH_FP1);
                        self.asm.movdqu_mx(dst, fx);
                    }
                }
            }
            Op::ArrayLen(arr) => {
                let r = res.unwrap();
                let ar = self.gp_read(arr, SCRATCH_GP2);
                if !self.is_known_nonnull(arr) {
                    let trap = self.trap_ci_lbl();
                    self.asm.test_rr(true, ar, ar);
                    self.asm.jcc(Cond::E, trap);
                    self.mark_known_nonnull(arr);
                }
                let d = self.gp_write_reg(r);
                self.asm.mov_rm(false, d, Mem::base_disp(ar, 4));
                self.gp_commit(r, d);
                if ar == SCRATCH_GP2 {
                    self.sgp2_val = Some((arr, self.asm.code.len()));
                }
            }
            Op::ArrayFill {
                ty,
                arr,
                dst,
                val,
                len,
            } => {
                let gt = self.module.gc_type(ty);
                let elem = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem,
                    _ => return Err("x64: ArrayFill on non-array type".into()),
                };
                let elem_sz = elem.byte_size();
                match elem {
                    GcStorageKind::F32 | GcStorageKind::F64 | GcStorageKind::V128 => {
                        let moves = [
                            (MoveLoc::Gp(Gp::Rdi), MoveLoc::from(self.loc(arr)), Ty::I64),
                            (MoveLoc::Gp(Gp::Rsi), MoveLoc::from(self.loc(dst)), Ty::I32),
                            (MoveLoc::Gp(Gp::Rcx), MoveLoc::from(self.loc(len)), Ty::I32),
                        ];
                        emit_parallel_moves(&mut self.asm, &moves);
                        let fx = self.fp_read(val, SCRATCH_FP1);
                        match elem {
                            GcStorageKind::F32 => self.asm.movd_rx(Gp::Rdx, fx),
                            GcStorageKind::F64 => self.asm.movq_rx(Gp::Rdx, fx),
                            GcStorageKind::V128 => {
                                if fx != SCRATCH_FP1 {
                                    self.asm.movaps_rr(SCRATCH_FP1, fx);
                                }
                            }
                            _ => unreachable!(),
                        }
                    }
                    _ => {
                        let moves = [
                            (MoveLoc::Gp(Gp::Rdi), MoveLoc::from(self.loc(arr)), Ty::I64),
                            (MoveLoc::Gp(Gp::Rsi), MoveLoc::from(self.loc(dst)), Ty::I32),
                            (
                                MoveLoc::Gp(Gp::Rdx),
                                MoveLoc::from(self.loc(val)),
                                self.ty(val),
                            ),
                            (MoveLoc::Gp(Gp::Rcx), MoveLoc::from(self.loc(len)), Ty::I32),
                        ];
                        emit_parallel_moves(&mut self.asm, &moves);
                    }
                }
                if matches!(elem, GcStorageKind::GcRef | GcStorageKind::ExternRef)
                    && !self.is_known_young(arr)
                    && self.val_needs_write_barrier(val)
                {
                    self.emit_store_gc_write_barrier(Gp::Rdi, Some(Gp::Rdx), true);
                }
                self.asm.mov_ri32(Gp::R8, elem_sz);
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_GC_ARRAY_FILL));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
            }
            Op::ArrayCopy {
                dst_ty,
                dst,
                dst_off,
                src,
                src_off,
                len,
                ..
            } => {
                let gt = self.module.gc_type(dst_ty);
                let (elem, elem_sz) = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => (elem, elem.byte_size()),
                    _ => return Err("x64: ArrayCopy on non-array type".into()),
                };
                let moves = [
                    (MoveLoc::Gp(Gp::Rdi), MoveLoc::from(self.loc(dst)), Ty::I64),
                    (
                        MoveLoc::Gp(Gp::Rsi),
                        MoveLoc::from(self.loc(dst_off)),
                        Ty::I32,
                    ),
                    (MoveLoc::Gp(Gp::Rdx), MoveLoc::from(self.loc(src)), Ty::I64),
                    (
                        MoveLoc::Gp(Gp::Rcx),
                        MoveLoc::from(self.loc(src_off)),
                        Ty::I32,
                    ),
                    (MoveLoc::Gp(Gp::R8), MoveLoc::from(self.loc(len)), Ty::I32),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if matches!(elem, GcStorageKind::GcRef | GcStorageKind::ExternRef)
                    && !self.is_known_young(dst)
                {
                    self.emit_store_gc_write_barrier(Gp::Rdi, None, true);
                }
                self.asm.mov_ri32(Gp::R9, elem_sz);
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_GC_ARRAY_COPY));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
            }
            Op::ArrayInitData {
                ty,
                data,
                arr,
                dst,
                src,
                len,
            } => {
                let gt = self.module.gc_type(ty);
                let elem_sz = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem.byte_size(),
                    _ => return Err("x64: ArrayInitData on non-array type".into()),
                };
                let moves = [
                    (MoveLoc::Gp(Gp::Rdi), MoveLoc::from(self.loc(arr)), Ty::I64),
                    (MoveLoc::Gp(Gp::Rsi), MoveLoc::from(self.loc(dst)), Ty::I32),
                    (MoveLoc::Gp(Gp::Rdx), MoveLoc::from(self.loc(src)), Ty::I32),
                    (MoveLoc::Gp(Gp::Rcx), MoveLoc::from(self.loc(len)), Ty::I32),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                self.asm
                    .mov_ri64(Gp::R8, (u64::from(data) << 32) | u64::from(elem_sz));
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_GC_ARRAY_INIT_DATA));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
            }
            Op::ArrayInitElem {
                ty,
                elem,
                arr,
                dst,
                src,
                len,
            } => {
                let elem_storage = match self.module.gc_type(ty).composite {
                    GcCompositeInfo::Array { elem, .. } => elem,
                    _ => return Err("x64: ArrayInitElem on non-array type".into()),
                };
                let moves = [
                    (MoveLoc::Gp(Gp::Rdi), MoveLoc::from(self.loc(arr)), Ty::I64),
                    (MoveLoc::Gp(Gp::Rsi), MoveLoc::from(self.loc(dst)), Ty::I32),
                    (MoveLoc::Gp(Gp::Rdx), MoveLoc::from(self.loc(src)), Ty::I32),
                    (MoveLoc::Gp(Gp::Rcx), MoveLoc::from(self.loc(len)), Ty::I32),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if matches!(
                    elem_storage,
                    GcStorageKind::GcRef | GcStorageKind::ExternRef
                ) && !self.is_known_young(arr)
                {
                    self.emit_store_gc_write_barrier(Gp::Rdi, None, true);
                }
                self.asm.mov_ri32(Gp::R8, elem);
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_GC_ARRAY_INIT_ELEM));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
            }
            Op::RefTest {
                val,
                heap,
                nullable,
            } => {
                let r = res.unwrap();
                let lbl_true = self.asm.new_label();
                let lbl_false = self.asm.new_label();
                let lbl_done = self.asm.new_label();
                let vr = self.gp_read(val, SCRATCH_GP2);
                self.asm.test_rr(true, vr, vr);
                self.asm
                    .jcc(Cond::E, if nullable { lbl_true } else { lbl_false });
                self.emit_gc_nonnull_matches_target(vr, heap, lbl_false)?;
                self.asm.bind(lbl_true);
                let d = self.gp_write_reg(r);
                self.asm.mov_ri32(d, 1);
                self.asm.jmp(lbl_done);
                self.asm.bind(lbl_false);
                self.asm.xor_rr(false, d, d);
                self.asm.bind(lbl_done);
                self.gp_commit(r, d);
            }
            Op::RefCast {
                val,
                heap,
                nullable,
            } => {
                let r = res.unwrap();
                let trap = self.trap_ci_lbl();
                let lbl_ok = self.asm.new_label();
                let was_nonnull = self.is_known_nonnull(val);
                match (self.loc(val), self.loc(r)) {
                    (Loc::Gp(g), _) => {
                        if !was_nonnull {
                            self.asm.test_rr(true, g, g);
                            self.asm.jcc(Cond::E, if nullable { lbl_ok } else { trap });
                        }
                        self.emit_gc_nonnull_matches_target(g, heap, trap)?;
                        self.asm.bind(lbl_ok);
                        let d = self.gp_write_reg(r);
                        if d != g {
                            self.asm.mov_rr(true, d, g);
                        }
                        self.gp_commit(r, d);
                    }
                    (_, Loc::Gp(dg)) => {
                        let vr = self.gp_read(val, dg);
                        if vr != dg {
                            self.asm.mov_rr(true, dg, vr);
                        }
                        if !was_nonnull {
                            self.asm.test_rr(true, dg, dg);
                            self.asm.jcc(Cond::E, if nullable { lbl_ok } else { trap });
                        }
                        self.emit_gc_nonnull_matches_target(dg, heap, trap)?;
                        self.asm.bind(lbl_ok);
                        self.gp_commit(r, dg);
                    }
                    _ => {
                        let vr = self.gp_read(val, SCRATCH_GP2);
                        if !was_nonnull {
                            self.asm.test_rr(true, vr, vr);
                            self.asm.jcc(Cond::E, if nullable { lbl_ok } else { trap });
                        }
                        self.emit_gc_nonnull_matches_target(vr, heap, trap)?;
                        self.asm.bind(lbl_ok);
                        if self.loc(val) != self.loc(r) {
                            let vr2 = self.gp_read(val, SCRATCH_GP1);
                            self.gp_commit(r, vr2);
                        }
                    }
                }
                if !nullable || was_nonnull {
                    self.mark_known_nonnull(val);
                    self.mark_known_nonnull(r);
                }
                if self.is_known_young(val) {
                    self.mark_known_young(r);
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
            Op::Trap(code) => {
                let lbl = self.trap_label(code);
                self.asm.jmp(lbl);
            }
        }
        Ok(())
    }

    /// Returns `true` iff `emit_int_cmp_flags_reusing` will consume `prev_flags` instead of
    /// emitting a fresh `cmp`/`test` instruction.
    fn will_reuse_int_flags(
        &self,
        prev_flags: Option<LiveFlags>,
        kind: CmpBranchKind,
        a: Val,
        b: Val,
    ) -> bool {
        let Some(pf) = prev_flags else {
            return false;
        };
        match kind {
            CmpBranchKind::I32(cop) | CmpBranchKind::I64(cop) => {
                let is64 = matches!(kind, CmpBranchKind::I64(_));
                if pf == (LiveFlags::IntRR { is64, a, b })
                    || pf == (LiveFlags::IntRR { is64, a: b, b: a })
                {
                    return true;
                }
                if matches!(cop, CmpOp::Eq | CmpOp::Ne) {
                    let is_zero = |loc: Loc| {
                        matches!(
                            (is64, loc),
                            (false, Loc::Remat(RematConst::I32(0)))
                                | (true, Loc::Remat(RematConst::I64(0)))
                        )
                    };
                    if is_zero(self.loc(b)) && pf == (LiveFlags::IntZero { is64, val: a }) {
                        return true;
                    }
                    if is_zero(self.loc(a)) && pf == (LiveFlags::IntZero { is64, val: b }) {
                        return true;
                    }
                }
                false
            }
            CmpBranchKind::I32Imm(cop, imm) | CmpBranchKind::I64Imm(cop, imm) => {
                let is64 = matches!(kind, CmpBranchKind::I64Imm(..));
                pf == (LiveFlags::IntRI { is64, a, imm })
                    || (imm == 0
                        && matches!(cop, CmpOp::Eq | CmpOp::Ne)
                        && pf == (LiveFlags::IntZero { is64, val: a }))
            }
            _ => false,
        }
    }

    fn cmp_immediate(&self, is64: bool, v: Val) -> Option<i32> {
        match (is64, self.loc(v)) {
            (false, Loc::Remat(RematConst::I32(c))) => Some(c),
            (true, Loc::Remat(RematConst::I64(c))) => i32::try_from(c).ok(),
            _ => None,
        }
    }

    fn emit_cmp_vals(&mut self, is64: bool, a: Val, b: Val) {
        if let Some(imm) = self.cmp_immediate(is64, b) {
            self.emit_cmp_imm(is64, a, imm);
            return;
        }
        let ar = self.gp_read(a, SCRATCH_GP1);
        let br = if let Loc::Spill(off) = self.loc(b) {
            let Some(reg) = self.spill_cache.lookup(b, self.asm.code.len()) else {
                self.asm.cmp_rm(is64, ar, Mem::base_disp(Gp::Rsp, off));
                return;
            };
            reg
        } else {
            self.gp_read(b, SCRATCH_GP2)
        };
        self.asm.cmp_rr(is64, ar, br);
    }

    fn emit_cmp_imm(&mut self, is64: bool, val: Val, imm: i32) {
        let reg = if let Loc::Spill(off) = self.loc(val) {
            let Some(reg) = self.spill_cache.lookup(val, self.asm.code.len()) else {
                self.asm.cmp_mi(is64, Mem::base_disp(Gp::Rsp, off), imm);
                return;
            };
            reg
        } else {
            self.gp_read(val, SCRATCH_GP1)
        };
        if imm == 0 {
            self.asm.test_rr(is64, reg, reg);
        } else {
            self.asm.cmp_ri(is64, reg, imm);
        }
    }

    /// Emits integer comparison flags for `kind` (`I32`/`I32Imm`/`I64`/`I64Imm`), reusing
    /// `prev_flags` when the exact (or swapped) operands are already live in `RFLAGS`.
    fn emit_int_cmp_flags_reusing(
        &mut self,
        prev_flags: Option<LiveFlags>,
        kind: CmpBranchKind,
        a: Val,
        b: Val,
    ) -> Cond {
        match kind {
            CmpBranchKind::I32(cop) | CmpBranchKind::I64(cop) => {
                let is64 = matches!(kind, CmpBranchKind::I64(_));
                if prev_flags == Some(LiveFlags::IntRR { is64, a, b }) {
                    return cmp_to_cond(cop);
                }
                if prev_flags == Some(LiveFlags::IntRR { is64, a: b, b: a }) {
                    return cmp_to_cond(cop.swap());
                }
                if let Some(imm) = self.cmp_immediate(is64, b) {
                    if imm == 0
                        && matches!(cop, CmpOp::Eq | CmpOp::Ne)
                        && prev_flags == Some(LiveFlags::IntZero { is64, val: a })
                    {
                        return cmp_to_cond(cop);
                    }
                    self.emit_cmp_imm(is64, a, imm);
                    return cmp_to_cond(cop);
                }
                if let Some(imm) = self.cmp_immediate(is64, a) {
                    if imm == 0
                        && matches!(cop, CmpOp::Eq | CmpOp::Ne)
                        && prev_flags == Some(LiveFlags::IntZero { is64, val: b })
                    {
                        return cmp_to_cond(cop.swap());
                    }
                    self.emit_cmp_imm(is64, b, imm);
                    return cmp_to_cond(cop.swap());
                }
                self.emit_cmp_vals(is64, a, b);
                cmp_to_cond(cop)
            }
            CmpBranchKind::I32Imm(cop, imm) | CmpBranchKind::I64Imm(cop, imm) => {
                let is64 = matches!(kind, CmpBranchKind::I64Imm(..));
                if prev_flags == Some(LiveFlags::IntRI { is64, a, imm }) {
                    return cmp_to_cond(cop);
                }
                if imm == 0
                    && matches!(cop, CmpOp::Eq | CmpOp::Ne)
                    && prev_flags == Some(LiveFlags::IntZero { is64, val: a })
                {
                    return cmp_to_cond(cop);
                }
                self.emit_cmp_imm(is64, a, imm);
                cmp_to_cond(cop)
            }
            _ => unreachable!("expected integer CmpBranchKind"),
        }
    }

    /// If `op` is a non-bounds-checked (or guard-covered) scalar `Load`/`LoadScaled` whose
    /// address resides in a GP register, returns `(ty, addr_gp, mem)` for direct x86-64
    /// memory-operand folding into an immediately adjacent single-use ALU/FP/Cmp consumer.
    fn foldable_mem_load(&self, op: Op) -> Option<(Ty, Gp, Mem)> {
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
    fn try_fuse_load_into_inst(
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
    fn try_fuse_load_into_term(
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

    /// Emits `Op::SimdOuterLoop`: outer-vectorized pure `f32` nested loop with lane masking and
    /// wrapping `i32` sum reduction across 16-wide AVX-512 (`zmm` + `k1`), 8-wide AVX2 (`ymm`),
    /// or 4-wide SSE2 (`xmm`).
    fn emit_simd_outer_loop(&mut self, desc_idx: u32, args: ValRange, res: Val) {
        use super::ir::{CmpOp, FloatBinOp, FloatUnOp, OuterSimdStep};
        const VREGS: [Xmm; 16] = [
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
            Xmm::Xmm14,
            Xmm::Xmm15,
        ];
        const V_IT: Xmm = Xmm::Xmm12;
        const V_CTRL: Xmm = Xmm::Xmm13; // v_ones on AVX-512; v_active on AVX2/SSE2
        const V_S1: Xmm = Xmm::Xmm14;
        const V_S2: Xmm = Xmm::Xmm15;

        let desc = self.ir.outer_simd_loops[desc_idx as usize].clone();
        let arg_vals: Vec<Val> = self.ir.pool_slice(args).to_vec();
        let has_avx512 = self.isa.has_avx512;
        let has_avx2 = self.isa.has_avx2;
        let lanes: u32 = if has_avx512 {
            16
        } else if has_avx2 {
            8
        } else {
            4
        };

        // 1. Parallel-move `start_px -> Rdi`, `end_px -> Rsi`, and runtime `f32_args -> Xmm0..`.
        let gp_moves = [
            (
                MoveLoc::Gp(Gp::Rdi),
                MoveLoc::from(self.loc(arg_vals[0])),
                Ty::I32,
            ),
            (
                MoveLoc::Gp(Gp::Rsi),
                MoveLoc::from(self.loc(arg_vals[1])),
                Ty::I32,
            ),
        ];
        emit_parallel_moves(&mut self.asm, &gp_moves);
        let mut fp_moves: Vec<(MoveLoc, MoveLoc, Ty)> =
            Vec::with_capacity(desc.n_f32_args as usize);
        for k in 0..desc.n_f32_args as usize {
            fp_moves.push((
                MoveLoc::Xmm(VREGS[k]),
                MoveLoc::from(self.loc(arg_vals[2 + k])),
                Ty::F32,
            ));
        }
        emit_parallel_moves(&mut self.asm, &fp_moves);

        let lbl_done = self.asm.new_label();
        let lbl_outer = self.asm.new_label();
        let lbl_inner = self.asm.new_label();
        let lbl_inner_done = self.asm.new_label();

        // Empty-range guard (`start_px >=u end_px` -> return 0).
        self.asm.xor_rr(false, Gp::Rax, Gp::Rax);
        self.asm.cmp_rr(false, Gp::Rdi, Gp::Rsi);
        self.asm.jcc(Cond::Ae, lbl_done);
        self.asm.sub_rr(false, Gp::Rsi, Gp::Rdi); // Rsi = rem_outer = end_px - start_px >= 1

        // Helper closures for width-polymorphic vector primitives.
        let bcast_u32 = |asm: &mut Asm, dst: Xmm, bits: u32| {
            if bits == 0 {
                if has_avx512 {
                    asm.vpxord_zzz(dst, dst, dst);
                } else if has_avx2 {
                    asm.vpxor_yyy(dst, dst, dst);
                } else {
                    asm.pxor(dst, dst);
                }
                return;
            }
            asm.mov_ri32(SCRATCH_GP1, bits);
            if has_avx512 {
                asm.vmovd_xr(dst, SCRATCH_GP1);
                asm.vpbroadcastd_zx(dst, dst);
            } else if has_avx2 {
                asm.vmovd_xr(dst, SCRATCH_GP1);
                asm.vpbroadcastd_yx(dst, dst);
            } else {
                asm.movd_xr(dst, SCRATCH_GP1);
                asm.pshufd(dst, dst, 0x00);
            }
        };
        let vmove = |asm: &mut Asm, dst: Xmm, src: Xmm| {
            if dst == src {
                return;
            }
            if has_avx512 {
                asm.vmovaps_zz(dst, src);
            } else if has_avx2 {
                asm.vmovaps_yy(dst, src);
            } else {
                asm.movaps_rr(dst, src);
            }
        };

        // 2. Broadcast runtime F32 args once before the outer loop.
        for &r in VREGS.iter().take(desc.n_f32_args as usize) {
            if has_avx512 {
                self.asm.vbroadcastss_zx(r, r);
            } else if has_avx2 {
                self.asm.vbroadcastss_yx(r, r);
            } else {
                self.asm.pshufd(r, r, 0x00);
            }
        }
        if has_avx512 {
            bcast_u32(&mut self.asm, V_CTRL, 1);
        }

        // Intern `[0, 1, ..., W-1]` ramp in local rodata (16-byte aligned).
        let mut ramp_bytes = Vec::with_capacity((lanes as usize) * 4);
        for i in 0..lanes {
            ramp_bytes.extend_from_slice(&i.to_le_bytes());
        }
        let ramp_off = self.asm.add_local_rodata(16, &ramp_bytes);

        let load_ramp = |asm: &mut Asm, dst: Xmm| {
            asm.lea_rip(SCRATCH_GP1, RelocTarget::LocalRodata(ramp_off));
            if has_avx512 {
                asm.vmovdqu32_zm(dst, Mem::base(SCRATCH_GP1));
            } else if has_avx2 {
                asm.vmovdqu_ym(dst, Mem::base(SCRATCH_GP1));
            } else {
                asm.movdqu_xm(dst, Mem::base(SCRATCH_GP1));
            }
        };

        let emit_step = |asm: &mut Asm, st: OuterSimdStep| match st {
            OuterSimdStep::BcastConst { dst, const_idx } => {
                bcast_u32(
                    asm,
                    VREGS[dst as usize],
                    desc.const_f32s[const_idx as usize],
                );
            }
            OuterSimdStep::CvtPxToF32 { dst, .. } => {
                let d = VREGS[dst as usize];
                if has_avx512 {
                    asm.vmovd_xr(V_S1, Gp::Rdi);
                    asm.vpbroadcastd_zx(V_S1, V_S1);
                    load_ramp(asm, V_S2);
                    asm.vpaddd_zzz(V_S1, V_S1, V_S2);
                    asm.vcvtdq2ps_zz(d, V_S1);
                } else if has_avx2 {
                    asm.vmovd_xr(V_S1, Gp::Rdi);
                    asm.vpbroadcastd_yx(V_S1, V_S1);
                    load_ramp(asm, V_S2);
                    asm.vpaddd_yyy(V_S1, V_S1, V_S2);
                    asm.vcvtdq2ps_yy(d, V_S1);
                } else {
                    asm.movd_xr(V_S1, Gp::Rdi);
                    asm.pshufd(V_S1, V_S1, 0x00);
                    load_ramp(asm, V_S2);
                    asm.paddd(V_S1, V_S2);
                    asm.cvtdq2ps(d, V_S1);
                }
            }
            OuterSimdStep::Move { dst, src } => {
                vmove(asm, VREGS[dst as usize], VREGS[src as usize]);
            }
            OuterSimdStep::F32Bin { op, dst, lhs, rhs } => {
                let (d, l, r) = (
                    VREGS[dst as usize],
                    VREGS[lhs as usize],
                    VREGS[rhs as usize],
                );
                if has_avx512 {
                    match op {
                        FloatBinOp::Add => asm.vaddps_zzz(d, l, r),
                        FloatBinOp::Sub => asm.vsubps_zzz(d, l, r),
                        FloatBinOp::Mul => asm.vmulps_zzz(d, l, r),
                        FloatBinOp::Div => asm.vdivps_zzz(d, l, r),
                        _ => unreachable!(),
                    }
                } else if has_avx2 {
                    match op {
                        FloatBinOp::Add => asm.vaddps_yyy(d, l, r),
                        FloatBinOp::Sub => asm.vsubps_yyy(d, l, r),
                        FloatBinOp::Mul => asm.vmulps_yyy(d, l, r),
                        FloatBinOp::Div => asm.vdivps_yyy(d, l, r),
                        _ => unreachable!(),
                    }
                } else {
                    let sse_op = |asm: &mut Asm, a: Xmm, b: Xmm| match op {
                        FloatBinOp::Add => asm.addps(a, b),
                        FloatBinOp::Sub => asm.subps(a, b),
                        FloatBinOp::Mul => asm.mulps(a, b),
                        FloatBinOp::Div => asm.divps(a, b),
                        _ => unreachable!(),
                    };
                    if d == l {
                        sse_op(asm, d, r);
                    } else if d == r && matches!(op, FloatBinOp::Add | FloatBinOp::Mul) {
                        sse_op(asm, d, l);
                    } else if d == r {
                        asm.movaps_rr(V_S1, l);
                        sse_op(asm, V_S1, r);
                        asm.movaps_rr(d, V_S1);
                    } else {
                        asm.movaps_rr(d, l);
                        sse_op(asm, d, r);
                    }
                }
            }
            OuterSimdStep::F32Un { op, dst, src } => {
                let (d, s) = (VREGS[dst as usize], VREGS[src as usize]);
                match op {
                    FloatUnOp::Sqrt => {
                        if has_avx512 {
                            asm.vsqrtps_zz(d, s);
                        } else if has_avx2 {
                            asm.vsqrtps_yy(d, s);
                        } else {
                            asm.sqrtps(d, s);
                        }
                    }
                    FloatUnOp::Neg => {
                        bcast_u32(asm, V_S1, 0x8000_0000);
                        if has_avx512 {
                            asm.vpxord_zzz(d, s, V_S1);
                        } else if has_avx2 {
                            asm.vpxor_yyy(d, s, V_S1);
                        } else {
                            asm.movaps_rr(d, s);
                            asm.pxor(d, V_S1);
                        }
                    }
                    FloatUnOp::Abs => {
                        bcast_u32(asm, V_S1, 0x7fff_ffff);
                        if has_avx512 {
                            asm.vpandd_zzz(d, s, V_S1);
                        } else if has_avx2 {
                            asm.vpand_yyy(d, s, V_S1);
                        } else {
                            asm.movaps_rr(d, s);
                            asm.pand(d, V_S1);
                        }
                    }
                    _ => unreachable!(),
                }
            }
            OuterSimdStep::BreakIf {
                cop,
                break_on_true,
                lhs,
                rhs,
                delta_after,
            } => {
                let (l, r) = (VREGS[lhs as usize], VREGS[rhs as usize]);
                let (ca, cb, pred_avx, pred_sse) = if break_on_true {
                    match cop {
                        CmpOp::GtS => (r, l, 0x15, 5), // !(l > r)  == !(r < l)  (NLT_UQ / NLT_US)
                        CmpOp::GeS => (r, l, 0x16, 6), // !(l >= r) == !(r <= l) (NLE_UQ / NLE_US)
                        CmpOp::LtS => (l, r, 0x15, 5), // !(l < r)               (NLT_UQ / NLT_US)
                        CmpOp::LeS => (l, r, 0x16, 6), // !(l <= r)              (NLE_UQ / NLE_US)
                        CmpOp::Eq => (l, r, 0x04, 4),  // !(l == r)              (NEQ_UQ)
                        CmpOp::Ne => (l, r, 0x00, 0),  // !(l != r)              (EQ_OQ)
                        _ => unreachable!(),
                    }
                } else {
                    match cop {
                        CmpOp::GtS => (r, l, 0x11, 1), // l > r  == r < l  (LT_OQ / LT_OS)
                        CmpOp::GeS => (r, l, 0x12, 2), // l >= r == r <= l (LE_OQ / LE_OS)
                        CmpOp::LtS => (l, r, 0x11, 1), // l < r            (LT_OQ / LT_OS)
                        CmpOp::LeS => (l, r, 0x12, 2), // l <= r           (LE_OQ / LE_OS)
                        CmpOp::Eq => (l, r, 0x00, 0),  // l == r           (EQ_OQ)
                        CmpOp::Ne => (l, r, 0x04, 4),  // l != r           (NEQ_UQ)
                        _ => unreachable!(),
                    }
                };
                if has_avx512 {
                    asm.vcmpps_k1_k1_z(ca, cb, pred_avx);
                    asm.kortestw_k1_k1();
                    asm.jcc(Cond::E, lbl_inner_done);
                    if delta_after == 1 {
                        asm.vpaddd_zzz_k1(V_IT, V_IT, V_CTRL);
                    } else if delta_after != 0 {
                        bcast_u32(asm, V_S1, delta_after as u32);
                        asm.vpaddd_zzz_k1(V_IT, V_IT, V_S1);
                    }
                } else if has_avx2 {
                    asm.vcmpps_yyyi(V_S1, ca, cb, pred_avx);
                    asm.vpand_yyy(V_CTRL, V_CTRL, V_S1);
                    asm.vptest_yy(V_CTRL, V_CTRL);
                    asm.jcc(Cond::E, lbl_inner_done);
                    if delta_after == 1 {
                        asm.vpsubd_yyy(V_IT, V_IT, V_CTRL);
                    } else if delta_after == -1 {
                        asm.vpaddd_yyy(V_IT, V_IT, V_CTRL);
                    } else if delta_after != 0 {
                        bcast_u32(asm, V_S1, delta_after as u32);
                        asm.vpand_yyy(V_S1, V_S1, V_CTRL);
                        asm.vpaddd_yyy(V_IT, V_IT, V_S1);
                    }
                } else {
                    asm.movaps_rr(V_S1, ca);
                    asm.cmpps(V_S1, cb, pred_sse);
                    asm.pand(V_CTRL, V_S1);
                    asm.movmskps(SCRATCH_GP1, V_CTRL);
                    asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                    asm.jcc(Cond::E, lbl_inner_done);
                    if delta_after == 1 {
                        asm.psubd(V_IT, V_CTRL);
                    } else if delta_after == -1 {
                        asm.paddd(V_IT, V_CTRL);
                    } else if delta_after != 0 {
                        bcast_u32(asm, V_S1, delta_after as u32);
                        asm.pand(V_S1, V_CTRL);
                        asm.paddd(V_IT, V_S1);
                    }
                }
            }
        };

        // 3. One-time outer-invariant init steps.
        for &st in &desc.init_steps {
            emit_step(&mut self.asm, st);
        }

        // 4. Outer chunk loop (`W` lanes per trip; tail lanes naturally masked off).
        self.asm.mark_align16(lbl_outer);
        self.asm.bind(lbl_outer);
        self.asm.mov_ri32(Gp::Rdx, lanes);
        self.asm.cmp_ri(false, Gp::Rsi, lanes as i32);
        self.asm.cmovcc(Cond::B, false, Gp::Rdx, Gp::Rsi); // Rdx = chunk_lanes in 1..=W

        // Initialize active mask for `chunk_lanes` and `V_IT`.
        if has_avx512 {
            self.asm.mov_ri32(SCRATCH_GP1, 1);
            self.asm.mov_rr(false, Gp::Rcx, Gp::Rdx);
            self.asm.shl_cl(false, SCRATCH_GP1);
            self.asm.sub_ri(false, SCRATCH_GP1, 1);
            self.asm.kmovw_k1_r32(SCRATCH_GP1);
            self.asm.vpxord_zzz(V_IT, V_IT, V_IT);
            if desc.base_it != 0 {
                bcast_u32(&mut self.asm, V_S1, desc.base_it as u32);
                self.asm.vpaddd_zzz_k1(V_IT, V_IT, V_S1);
            }
        } else if has_avx2 {
            self.asm.vmovd_xr(V_S1, Gp::Rdx);
            self.asm.vpbroadcastd_yx(V_S1, V_S1);
            load_ramp(&mut self.asm, V_S2);
            self.asm.vpcmpgtd_yyy(V_CTRL, V_S1, V_S2);
            self.asm.vpxor_yyy(V_IT, V_IT, V_IT);
            if desc.base_it != 0 {
                bcast_u32(&mut self.asm, V_S1, desc.base_it as u32);
                self.asm.vpand_yyy(V_S1, V_S1, V_CTRL);
                self.asm.vpaddd_yyy(V_IT, V_IT, V_S1);
            }
        } else {
            self.asm.movd_xr(V_S1, Gp::Rdx);
            self.asm.pshufd(V_S1, V_S1, 0x00);
            load_ramp(&mut self.asm, V_S2);
            self.asm.movaps_rr(V_CTRL, V_S1);
            self.asm.pcmpgtd(V_CTRL, V_S2);
            self.asm.pxor(V_IT, V_IT);
            if desc.base_it != 0 {
                bcast_u32(&mut self.asm, V_S1, desc.base_it as u32);
                self.asm.pand(V_S1, V_CTRL);
                self.asm.paddd(V_IT, V_S1);
            }
        }

        // Per-chunk pre-inner steps (e.g. `px -> cx`, `zr = 0`, `zi = 0`).
        for &st in &desc.pre_steps {
            emit_step(&mut self.asm, st);
        }

        // 5. Inner vector loop (`inner_trips` iterations, early-breaks when all lanes inactive).
        self.asm.mov_ri32(Gp::Rcx, desc.inner_trips);
        self.asm.mark_align16(lbl_inner);
        self.asm.bind(lbl_inner);
        for &st in &desc.inner_steps {
            emit_step(&mut self.asm, st);
        }

        // Emit parallel backedge state copies using `V_S1` as cycle breaker.
        let mut pending: Vec<(Xmm, Xmm)> = desc
            .backedge_copies
            .iter()
            .map(|&(d, s)| (VREGS[d as usize], VREGS[s as usize]))
            .filter(|&(d, s)| d != s)
            .collect();
        while !pending.is_empty() {
            if let Some(pos) = (0..pending.len()).find(|&i| {
                let d = pending[i].0;
                pending
                    .iter()
                    .enumerate()
                    .all(|(j, &(_, s))| j == i || s != d)
            }) {
                let (d, s) = pending.swap_remove(pos);
                vmove(&mut self.asm, d, s);
            } else {
                let d0 = pending[0].0;
                vmove(&mut self.asm, V_S1, d0);
                for (_, s) in &mut pending {
                    if *s == d0 {
                        *s = V_S1;
                    }
                }
            }
        }

        self.asm.sub_ri(false, Gp::Rcx, 1);
        self.asm.jcc(Cond::Ne, lbl_inner);

        // 6. Horizontal sum of `V_IT` (`i32` lanes) -> `Rax`.
        self.asm.bind(lbl_inner_done);
        if has_avx512 {
            self.asm.vextracti64x4_yz(V_S1, V_IT, 1);
            self.asm.vpaddd_yyy(V_IT, V_IT, V_S1);
            self.asm.vextracti128_xy(V_S1, V_IT, 1);
            self.asm.vpaddd_xxx(V_IT, V_IT, V_S1);
            self.asm.vpshufd(V_S1, V_IT, 0x0e);
            self.asm.vpaddd_xxx(V_IT, V_IT, V_S1);
            self.asm.vpshufd(V_S1, V_IT, 0x01);
            self.asm.vpaddd_xxx(V_IT, V_IT, V_S1);
            self.asm.vmovd_rx(SCRATCH_GP1, V_IT);
        } else if has_avx2 {
            self.asm.vextracti128_xy(V_S1, V_IT, 1);
            self.asm.vpaddd_xxx(V_IT, V_IT, V_S1);
            self.asm.vpshufd(V_S1, V_IT, 0x0e);
            self.asm.vpaddd_xxx(V_IT, V_IT, V_S1);
            self.asm.vpshufd(V_S1, V_IT, 0x01);
            self.asm.vpaddd_xxx(V_IT, V_IT, V_S1);
            self.asm.vmovd_rx(SCRATCH_GP1, V_IT);
        } else {
            self.asm.pshufd(V_S1, V_IT, 0x0e);
            self.asm.paddd(V_IT, V_S1);
            self.asm.pshufd(V_S1, V_IT, 0x01);
            self.asm.paddd(V_IT, V_S1);
            self.asm.movd_rx(SCRATCH_GP1, V_IT);
        }
        self.asm.add_rr(false, Gp::Rax, SCRATCH_GP1);
        self.asm.add_rr(false, Gp::Rdi, Gp::Rdx);
        self.asm.sub_rr(false, Gp::Rsi, Gp::Rdx);
        self.asm.jcc(Cond::Ne, lbl_outer);

        self.asm.bind(lbl_done);
        if has_avx2 {
            self.asm.vzeroupper();
        }
        let d = self.gp_write_reg(res);
        if d != Gp::Rax {
            self.asm.mov_rr(false, d, Gp::Rax);
        }
        self.gp_commit(res, d);
    }

    /// Emits the cold exact-order 128-bit VEX/EVEX fallback for `Op::SlpWideChain` when a
    /// runtime partial overlap between `dst` and a load stream is detected.
    fn emit_slp_wide_overlap_fallback(&mut self, desc_idx: u32, args: ValRange) {
        use super::ir::{WideStep, WideStepOp};
        let desc = self.ir.wide_chains[desc_idx as usize].clone();
        let arg_vals: Vec<Val> = self.ir.pool_slice(args).to_vec();
        let dst_val = arg_vals[0];
        let load_vals = &arg_vals[1..1 + desc.n_loads as usize];
        let bcast_vals = &arg_vals[1 + desc.n_loads as usize..];
        let slot_reg = |s: u8| if s == 0 { SCRATCH_FP1 } else { SCRATCH_FP2 };
        let mem_at = |this: &mut Self, addr_v: Val, off: u32| -> Mem {
            if let Loc::Gp(g) = this.loc(addr_v)
                && (this.ir.memory64 || this.is_upper32_zero(addr_v))
            {
                return Mem::indexed(Gp::R14, g, 1, off as i32);
            }
            let ar = this.gp_read(addr_v, SCRATCH_GP1);
            if ar != SCRATCH_GP1 {
                this.asm.mov_rr(this.ir.memory64, SCRATCH_GP1, ar);
            } else if !this.ir.memory64 {
                this.asm.mov_rr(false, SCRATCH_GP1, SCRATCH_GP1);
            }
            Mem::indexed(Gp::R14, SCRATCH_GP1, 1, off as i32)
        };
        for j in 0..u32::from(desc.chunks) {
            let c = if desc.descending {
                u32::from(desc.chunks) - 1 - j
            } else {
                j
            };
            let delta = c * 16;
            for &step in &desc.steps {
                match step {
                    WideStep::Load {
                        dst_slot,
                        load_idx,
                        offset,
                    } => {
                        let m = mem_at(self, load_vals[load_idx as usize], offset + delta);
                        self.asm.vmovdqu_xm(slot_reg(dst_slot), m);
                    }
                    WideStep::Broadcast {
                        dst_slot,
                        bcast_idx,
                    } => {
                        let d = slot_reg(dst_slot);
                        let br = self.fp_read(bcast_vals[bcast_idx as usize], d);
                        if br != d {
                            self.asm.movaps_rr(d, br);
                        }
                    }
                    WideStep::Bin {
                        op,
                        dst_slot,
                        lhs_slot,
                        rhs_slot,
                    } => {
                        let d = slot_reg(dst_slot);
                        let l = slot_reg(lhs_slot);
                        let r = slot_reg(rhs_slot);
                        match op {
                            WideStepOp::F32Add => self.asm.vaddps_xxx(d, l, r),
                            WideStepOp::F32Sub => self.asm.vsubps_xxx(d, l, r),
                            WideStepOp::F32Mul => self.asm.vmulps_xxx(d, l, r),
                            WideStepOp::F32Div => self.asm.vdivps_xxx(d, l, r),
                            WideStepOp::F64Add => self.asm.vaddpd_xxx(d, l, r),
                            WideStepOp::F64Sub => self.asm.vsubpd_xxx(d, l, r),
                            WideStepOp::F64Mul => self.asm.vmulpd_xxx(d, l, r),
                            WideStepOp::F64Div => self.asm.vdivpd_xxx(d, l, r),
                            WideStepOp::I32Add => self.asm.vpaddd_xxx(d, l, r),
                            WideStepOp::I32Sub => self.asm.vpsubd_xxx(d, l, r),
                            WideStepOp::I32Mul => self.asm.vpmulld_xxx(d, l, r),
                            WideStepOp::I64Add => self.asm.vpaddq_xxx(d, l, r),
                            WideStepOp::I64Sub => self.asm.vpsubq_xxx(d, l, r),
                            WideStepOp::VAnd => self.asm.vpand_xxx(d, l, r),
                            WideStepOp::VOr => self.asm.vpor_xxx(d, l, r),
                            WideStepOp::VXor => self.asm.vpxor_xxx(d, l, r),
                            WideStepOp::F32CanonNan => {
                                if self.isa.has_avx512 {
                                    self.asm.vcmpps_k1_evex(0, l, l, 3);
                                    self.asm.vmovaps_k1_evex(0, d, r);
                                } else {
                                    self.asm.vcmpps_xxxi(Xmm::Xmm0, l, l, 0);
                                    self.asm.vblendvps_xxxx(d, r, l, Xmm::Xmm0);
                                }
                            }
                            WideStepOp::F64CanonNan => {
                                if self.isa.has_avx512 {
                                    self.asm.vcmppd_k1_evex(0, l, l, 3);
                                    self.asm.vmovapd_k1_evex(0, d, r);
                                } else {
                                    self.asm.vcmppd_xxxi(Xmm::Xmm0, l, l, 0);
                                    self.asm.vblendvpd_xxxx(d, r, l, Xmm::Xmm0);
                                }
                            }
                            _ => unreachable!(),
                        }
                    }
                    WideStep::BinMem {
                        op,
                        dst_slot,
                        lhs_slot,
                        load_idx,
                        offset,
                    } => {
                        let d = slot_reg(dst_slot);
                        let l = slot_reg(lhs_slot);
                        let m = mem_at(self, load_vals[load_idx as usize], offset + delta);
                        match op {
                            WideStepOp::F32Add => self.asm.vaddps_xxm(d, l, m),
                            WideStepOp::F32Sub => self.asm.vsubps_xxm(d, l, m),
                            WideStepOp::F32Mul => self.asm.vmulps_xxm(d, l, m),
                            WideStepOp::F32Div => self.asm.vdivps_xxm(d, l, m),
                            WideStepOp::F64Add => self.asm.vaddpd_xxm(d, l, m),
                            WideStepOp::F64Sub => self.asm.vsubpd_xxm(d, l, m),
                            WideStepOp::F64Mul => self.asm.vmulpd_xxm(d, l, m),
                            WideStepOp::F64Div => self.asm.vdivpd_xxm(d, l, m),
                            WideStepOp::I32Add => self.asm.vpaddd_xxm(d, l, m),
                            WideStepOp::I32Sub => self.asm.vpsubd_xxm(d, l, m),
                            WideStepOp::I32Mul => self.asm.vpmulld_xxm(d, l, m),
                            WideStepOp::I64Add => self.asm.vpaddq_xxm(d, l, m),
                            WideStepOp::I64Sub => self.asm.vpsubq_xxm(d, l, m),
                            WideStepOp::VAnd => self.asm.vpand_xxm(d, l, m),
                            WideStepOp::VOr => self.asm.vpor_xxm(d, l, m),
                            WideStepOp::VXor => self.asm.vpxor_xxm(d, l, m),
                            _ => unreachable!(),
                        }
                    }
                    WideStep::TerMem {
                        op,
                        acc_slot,
                        a_slot,
                        load_idx,
                        offset,
                    } => {
                        let acc = slot_reg(acc_slot);
                        let a = slot_reg(a_slot);
                        let m = mem_at(self, load_vals[load_idx as usize], offset + delta);
                        match op {
                            WideStepOp::F32Madd => self.asm.vfmadd231ps_xxm(acc, a, m),
                            WideStepOp::F32Nmadd => self.asm.vfnmadd231ps_xxm(acc, a, m),
                            WideStepOp::F64Madd => self.asm.vfmadd231pd_xxm(acc, a, m),
                            WideStepOp::F64Nmadd => self.asm.vfnmadd231pd_xxm(acc, a, m),
                            _ => unreachable!(),
                        }
                    }
                }
            }
            let m = mem_at(self, dst_val, desc.dst_off + c * 16);
            self.asm.vmovdqu_mx(m, slot_reg(desc.result_slot));
        }
    }

    /// The wrapped sum is smaller than either addend exactly when ADD sets CF.
    fn try_fuse_add_carry(&mut self, first: super::ir::Inst, second: super::ir::Inst) -> bool {
        let (Op::I64Bin(IntBinOp::Add, a, b), Op::I64Cmp(op, lhs, rhs)) = (first.op, second.op)
        else {
            return false;
        };
        let sum = first.res.unwrap();
        let (wrapped, addend) = match op {
            CmpOp::LtU => (lhs, rhs),
            CmpOp::GtU => (rhs, lhs),
            _ => return false,
        };
        if wrapped != sum || (addend != a && addend != b) {
            return false;
        }
        let (Loc::Gp(left), Loc::Gp(right), Loc::Gp(dst)) =
            (self.loc(a), self.loc(b), self.loc(sum))
        else {
            return false;
        };
        if dst == right {
            self.asm.add_rr(true, dst, left);
        } else {
            self.asm.mov_rr(true, dst, left);
            self.asm.add_rr(true, dst, right);
        }
        let carry = second.res.unwrap();
        let reg = self.gp_write_reg(carry);
        self.asm.setcc(Cond::B, reg);
        self.asm.movzx_rr8(reg, reg);
        self.spill_cache.clear();
        self.gp_commit(carry, reg);
        self.live_flags = None;
        true
    }

    /// Evaluate both independent halves before writing either result. Xmm14 and
    /// Xmm15 are reserved, including when both inputs live in high EVEX registers.
    fn try_fuse_sqrt_pair(&mut self, first: super::ir::Inst, second: super::ir::Inst) -> bool {
        let Some((a, b)) = paired_root_inputs(first, second) else {
            return false;
        };
        if !self.isa.has_avx2 {
            return false;
        }
        let lo = self.fp_read_low16(a, SCRATCH_FP1);
        let hi = self.fp_read_low16(b, SCRATCH_FP2);
        self.asm.vinsertf128_yyx(SCRATCH_FP1, lo, hi, 1);
        self.asm.vsqrtpd_yy(SCRATCH_FP1, SCRATCH_FP1);
        self.asm.vextracti128_xy(SCRATCH_FP2, SCRATCH_FP1, 1);
        self.fp_commit(first.res.unwrap(), SCRATCH_FP1);
        self.fp_commit(second.res.unwrap(), SCRATCH_FP2);
        true
    }

    /// Fuses adjacent `(I64Bin(Mul, a, b), I64Bin(MulHiU|MulHiS, a, b))` (in either order,
    /// matching commutative operand pairs) into a single x86-64 `mul r10` / `imul r10` writing
    /// both `lo` (`RAX`) and `hi` (`RDX`).
    fn try_fuse_mul_wide(&mut self, i0: crate::x64::ir::Inst, i1: crate::x64::ir::Inst) -> bool {
        let (Some(r0), Some(r1)) = (i0.res, i1.res) else {
            return false;
        };
        let (lo, hi, signed, a, b) = match (i0.op, i1.op) {
            (
                Op::I64Bin(IntBinOp::Mul, a0, b0),
                Op::I64Bin(op @ (IntBinOp::MulHiU | IntBinOp::MulHiS), a1, b1),
            ) if (a0 == a1 && b0 == b1) || (a0 == b1 && b0 == a1) => {
                (r0, r1, op == IntBinOp::MulHiS, a0, b0)
            }
            (
                Op::I64Bin(op @ (IntBinOp::MulHiU | IntBinOp::MulHiS), a0, b0),
                Op::I64Bin(IntBinOp::Mul, a1, b1),
            ) if (a0 == a1 && b0 == b1) || (a0 == b1 && b0 == a1) => {
                (r1, r0, op == IntBinOp::MulHiS, a0, b0)
            }
            _ => return false,
        };
        if lo == hi || lo == a || lo == b || hi == a || hi == b {
            return false;
        }
        let lo_loc = self.loc(lo);
        let hi_loc = self.loc(hi);
        if lo_loc == hi_loc {
            return false;
        }
        self.live_flags = None;
        let br = self.gp_read(b, SCRATCH_GP2);
        if br != SCRATCH_GP2 {
            self.asm.mov_rr(true, SCRATCH_GP2, br);
        }
        self.spill_cache.scratch = [None, None];
        self.spill_cache.zero_gap = None;
        let ar = self.gp_read(a, Gp::Rax);
        if ar != Gp::Rax {
            self.asm.mov_rr(true, Gp::Rax, ar);
        }
        if signed {
            self.asm.imul1_r(true, SCRATCH_GP2);
        } else {
            self.asm.mul_r(true, SCRATCH_GP2);
        }
        self.spill_cache.clear();
        if lo_loc == Loc::Gp(Gp::Rdx) && hi_loc == Loc::Gp(Gp::Rax) {
            self.asm.mov_rr(true, SCRATCH_GP1, Gp::Rax);
            self.asm.mov_rr(true, Gp::Rax, Gp::Rdx);
            self.asm.mov_rr(true, Gp::Rdx, SCRATCH_GP1);
        } else if lo_loc == Loc::Gp(Gp::Rdx) {
            self.gp_commit(hi, Gp::Rdx);
            self.gp_commit(lo, Gp::Rax);
        } else {
            self.gp_commit(lo, Gp::Rax);
            self.gp_commit(hi, Gp::Rdx);
        }
        true
    }

    fn emit_term(
        &mut self,
        term: Term,
        next_bb: Option<u32>,
        epilogue_follows: bool,
        budget: Option<&CompileBudget>,
        charged_rodata: &mut usize,
    ) -> Result<(), String> {
        let prev_flags = self.live_flags.take();
        // ref.as_non_null is represented as a comparison and a trap edge.
        let term = match term {
            Term::CmpBranch {
                kind: CmpBranchKind::I64Imm(op @ (CmpOp::Eq | CmpOp::Ne), 0),
                a,
                then_bb,
                then_args,
                else_bb,
                else_args,
                ..
            } if self.is_known_nonnull(a) => {
                let (target, args) = if op == CmpOp::Ne {
                    (then_bb, then_args)
                } else {
                    (else_bb, else_args)
                };
                Term::Jump { target, args }
            }
            other => other,
        };
        match term {
            Term::Jump { target, args } => {
                self.emit_edge_moves(target.0, args);
                if next_bb != Some(target.0) {
                    self.asm.jmp(self.bb_labels[target.0 as usize]);
                }
            }
            Term::BranchIf {
                cond,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } => {
                let reuse_zero = prev_flags
                    == Some(LiveFlags::IntZero {
                        is64: false,
                        val: cond,
                    });
                let loop_backedge_inline = next_bb != Some(then_bb.0)
                    && self.ir.blocks[then_bb.0 as usize].is_loop_header
                    && self.edge_has_moves(then_bb.0, then_args);
                if loop_backedge_inline
                    && self
                        .can_hoist_flag_preserving_moves(then_bb.0, then_args, else_bb.0, else_args)
                {
                    if !reuse_zero && self.can_hoist_moves_before_cmp(then_bb.0, then_args, &[cond])
                    {
                        self.emit_edge_moves(then_bb.0, then_args);
                        let cr = self.gp_read(cond, SCRATCH_GP1);
                        self.asm.test_rr(false, cr, cr);
                    } else {
                        if !reuse_zero {
                            let cr = self.gp_read(cond, SCRATCH_GP1);
                            self.asm.test_rr(false, cr, cr);
                        }
                        self.emit_edge_moves(then_bb.0, then_args);
                    }
                    self.asm.jcc(Cond::Ne, self.bb_labels[then_bb.0 as usize]);
                    self.emit_edge_moves(else_bb.0, else_args);
                    if next_bb != Some(else_bb.0) {
                        self.asm.jmp(self.bb_labels[else_bb.0 as usize]);
                    }
                } else if next_bb == Some(then_bb.0) || loop_backedge_inline {
                    let else_lbl = self.edge_target_label(else_bb.0, else_args);
                    if !reuse_zero {
                        let cr = self.gp_read(cond, SCRATCH_GP1);
                        self.asm.test_rr(false, cr, cr);
                    }
                    self.asm.jcc(Cond::E, else_lbl);
                    self.emit_edge_moves(then_bb.0, then_args);
                    if next_bb != Some(then_bb.0) {
                        self.asm.jmp(self.bb_labels[then_bb.0 as usize]);
                    }
                } else {
                    let then_lbl = self.edge_target_label(then_bb.0, then_args);
                    if !reuse_zero {
                        let cr = self.gp_read(cond, SCRATCH_GP1);
                        self.asm.test_rr(false, cr, cr);
                    }
                    self.asm.jcc(Cond::Ne, then_lbl);
                    self.emit_edge_moves(else_bb.0, else_args);
                    if next_bb != Some(else_bb.0) {
                        self.asm.jmp(self.bb_labels[else_bb.0 as usize]);
                    }
                }
            }
            Term::CmpBranch {
                kind,
                a,
                b,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } => {
                // Fast fallthrough when `then_bb` is next, OR inline hot backedge moves when
                // targeting a rotated loop header whose backedge requires register moves (avoids
                // emitting a 2-jump cold trampoline per iteration).
                let fp_self_cond = match kind {
                    CmpBranchKind::F32(CmpOp::Eq) | CmpBranchKind::F64(CmpOp::Eq) if a == b => {
                        Some(Cond::Np)
                    }
                    CmpBranchKind::F32(CmpOp::Ne) | CmpBranchKind::F64(CmpOp::Ne) if a == b => {
                        Some(Cond::P)
                    }
                    _ => None,
                };
                let is_int_cmp = matches!(
                    kind,
                    CmpBranchKind::I32(_)
                        | CmpBranchKind::I32Imm(_, _)
                        | CmpBranchKind::I64(_)
                        | CmpBranchKind::I64Imm(_, _)
                );
                let can_invert = fp_self_cond.is_some() || is_int_cmp;
                let loop_backedge_inline = next_bb != Some(then_bb.0)
                    && can_invert
                    && self.ir.blocks[then_bb.0 as usize].is_loop_header
                    && self.edge_has_moves(then_bb.0, then_args);
                if loop_backedge_inline
                    && is_int_cmp
                    && self
                        .can_hoist_flag_preserving_moves(then_bb.0, then_args, else_bb.0, else_args)
                {
                    let cmp_vals: &[Val] = match kind {
                        CmpBranchKind::I32Imm(..) | CmpBranchKind::I64Imm(..) => &[a],
                        _ => &[a, b],
                    };
                    let cond = if !self.will_reuse_int_flags(prev_flags, kind, a, b)
                        && self.can_hoist_moves_before_cmp(then_bb.0, then_args, cmp_vals)
                    {
                        self.emit_edge_moves(then_bb.0, then_args);
                        self.emit_int_cmp_flags_reusing(None, kind, a, b)
                    } else {
                        let c = self.emit_int_cmp_flags_reusing(prev_flags, kind, a, b);
                        self.emit_edge_moves(then_bb.0, then_args);
                        c
                    };
                    self.asm.jcc(cond, self.bb_labels[then_bb.0 as usize]);
                    self.emit_edge_moves(else_bb.0, else_args);
                    if next_bb != Some(else_bb.0) {
                        self.asm.jmp(self.bb_labels[else_bb.0 as usize]);
                    }
                    return Ok(());
                }
                let invert_to_else =
                    (next_bb == Some(then_bb.0) && can_invert) || loop_backedge_inline;
                if invert_to_else {
                    let else_lbl = self.edge_target_label(else_bb.0, else_args);
                    match kind {
                        CmpBranchKind::I32(_)
                        | CmpBranchKind::I32Imm(..)
                        | CmpBranchKind::I64(_)
                        | CmpBranchKind::I64Imm(..) => {
                            let cond = self.emit_int_cmp_flags_reusing(prev_flags, kind, a, b);
                            self.asm.jcc(cond.invert(), else_lbl);
                        }
                        CmpBranchKind::F32(_) | CmpBranchKind::F64(_) => {
                            let is64 = matches!(kind, CmpBranchKind::F64(_));
                            let ar = self.fp_read(a, SCRATCH_FP1);
                            if is64 {
                                self.asm.ucomisd(ar, ar);
                            } else {
                                self.asm.ucomiss(ar, ar);
                            }
                            self.asm.jcc(fp_self_cond.unwrap().invert(), else_lbl);
                        }
                    }
                    self.emit_edge_moves(then_bb.0, then_args);
                    if next_bb != Some(then_bb.0) {
                        self.asm.jmp(self.bb_labels[then_bb.0 as usize]);
                    }
                    return Ok(());
                }
                let then_lbl = self.edge_target_label(then_bb.0, then_args);
                match kind {
                    CmpBranchKind::I32(_)
                    | CmpBranchKind::I32Imm(..)
                    | CmpBranchKind::I64(_)
                    | CmpBranchKind::I64Imm(..) => {
                        let cond = self.emit_int_cmp_flags_reusing(prev_flags, kind, a, b);
                        self.asm.jcc(cond, then_lbl);
                    }
                    CmpBranchKind::F32(cop) | CmpBranchKind::F64(cop) => {
                        let is64 = matches!(kind, CmpBranchKind::F64(_));
                        match cop {
                            CmpOp::Eq if a == b => {
                                let ar = self.fp_read(a, SCRATCH_FP1);
                                if is64 {
                                    self.asm.ucomisd(ar, ar);
                                } else {
                                    self.asm.ucomiss(ar, ar);
                                }
                                self.asm.jcc(Cond::Np, then_lbl);
                            }
                            CmpOp::Ne if a == b => {
                                let ar = self.fp_read(a, SCRATCH_FP1);
                                if is64 {
                                    self.asm.ucomisd(ar, ar);
                                } else {
                                    self.asm.ucomiss(ar, ar);
                                }
                                self.asm.jcc(Cond::P, then_lbl);
                            }
                            CmpOp::Eq => {
                                let fall = self.asm.new_label();
                                let ar = self.fp_read(a, SCRATCH_FP1);
                                self.emit_ucomi_rhs(is64, ar, b);
                                self.asm.jcc(Cond::P, fall);
                                self.asm.jcc(Cond::E, then_lbl);
                                self.asm.bind(fall);
                            }
                            CmpOp::Ne => {
                                let ar = self.fp_read(a, SCRATCH_FP1);
                                self.emit_ucomi_rhs(is64, ar, b);
                                self.asm.jcc(Cond::P, then_lbl);
                                self.asm.jcc(Cond::Ne, then_lbl);
                            }
                            CmpOp::GtS => {
                                let ar = self.fp_read(a, SCRATCH_FP1);
                                self.emit_ucomi_rhs(is64, ar, b);
                                self.asm.jcc(Cond::A, then_lbl);
                            }
                            CmpOp::GeS => {
                                let ar = self.fp_read(a, SCRATCH_FP1);
                                self.emit_ucomi_rhs(is64, ar, b);
                                self.asm.jcc(Cond::Ae, then_lbl);
                            }
                            CmpOp::LtS => {
                                let br = self.fp_read(b, SCRATCH_FP1);
                                self.emit_ucomi_rhs(is64, br, a);
                                self.asm.jcc(Cond::A, then_lbl);
                            }
                            CmpOp::LeS => {
                                let br = self.fp_read(b, SCRATCH_FP1);
                                self.emit_ucomi_rhs(is64, br, a);
                                self.asm.jcc(Cond::Ae, then_lbl);
                            }
                            _ => unreachable!(),
                        }
                    }
                }
                self.emit_edge_moves(else_bb.0, else_args);
                if next_bb != Some(else_bb.0) {
                    self.asm.jmp(self.bb_labels[else_bb.0 as usize]);
                }
            }
            Term::BrTable { idx, table_idx } => {
                let bt = &self.ir.br_tables[table_idx as usize];
                let n_targets = bt.targets.len();
                let default = bt.default;
                // Tiny switches can dispatch with direct branches, saving
                // the range check and dependent load from the jump table.
                if n_targets <= 4 {
                    if n_targets != 0 {
                        let index = self.gp_read(idx, SCRATCH_GP2);
                        for case in 0..n_targets {
                            let (bb, args) = bt.targets[case];
                            if (bb, args) == default {
                                continue;
                            }
                            let label = self.edge_target_label(bb.0, args);
                            if case == 0 {
                                self.asm.test_rr(false, index, index);
                            } else {
                                self.asm.cmp_ri(false, index, case as i32);
                            }
                            self.asm.jcc(Cond::E, label);
                        }
                    }
                    self.emit_edge_moves(default.0.0, default.1);
                    if next_bb != Some(default.0.0) {
                        self.asm.jmp(self.bb_labels[default.0.0 as usize]);
                    }
                    return Ok(());
                }
                // Pre-reserve jump-table rodata against BOTH per-function and cross-worker caps
                // BEFORE cloning targets or allocating jump-table labels/bytes.
                let est_rodata = n_targets.saturating_mul(4).saturating_add(4);
                let projected_rodata = self.asm.local_rodata.len().saturating_add(est_rodata);
                if projected_rodata > MAX_FN_LOCAL_RODATA_BYTES {
                    return Err(format!(
                        "x64: function {} local_rodata ({projected_rodata} B) exceeds cap {MAX_FN_LOCAL_RODATA_BYTES} B",
                        self.ir.func_index
                    ));
                }
                if let Some(b) = budget {
                    let dr = projected_rodata.saturating_sub(*charged_rodata);
                    if dr > 0 {
                        b.charge_rodata(dr)?;
                        *charged_rodata = projected_rodata;
                    }
                }
                let targets = bt.targets.clone();
                let ir = self.gp_read(idx, SCRATCH_GP2);
                if ir != SCRATCH_GP2 {
                    self.asm.mov_rr(false, SCRATCH_GP2, ir);
                }
                let def_lbl = self.edge_target_label(default.0.0, default.1);
                let mut tbl_lbls = Vec::with_capacity(targets.len());
                for (bb, args) in targets {
                    tbl_lbls.push(self.edge_target_label(bb.0, args));
                }
                self.asm.cmp_ri(false, SCRATCH_GP2, tbl_lbls.len() as i32);
                self.asm.jcc(Cond::Ae, def_lbl);
                self.emit_speculation_barrier();
                let jt_off = self.asm.add_jump_table(&tbl_lbls);
                self.asm
                    .lea_rip(SCRATCH_GP1, RelocTarget::LocalRodata(jt_off));
                self.asm
                    .movsxd_rm(SCRATCH_GP2, Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 4, 0));
                self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                self.asm.jmp_reg(SCRATCH_GP1);
            }
            Term::Return { vals } => {
                let ret_vals = self.ir.pool_slice(vals);
                if !ret_vals.is_empty() {
                    let ret_tys: Vec<Ty> = ret_vals.iter().map(|&v| self.ty(v)).collect();
                    let ret_layout = layout_rets(&ret_tys)?;
                    // First store any overflow return values into the caller-owned return buffer
                    // BEFORE `emit_parallel_moves` modifies return registers!
                    if ret_layout.stack_bytes > 0 {
                        let ptr_slot = self
                            .alloc
                            .saved_ret_ptr_off
                            .expect("saved_ret_ptr_off missing");
                        self.asm
                            .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::Rsp, ptr_slot));
                        for ((&rv, &ty), &slot) in
                            ret_vals.iter().zip(&ret_tys).zip(&ret_layout.slots)
                        {
                            if let AbiSlot::Stack(buf_off) = slot {
                                let mem = Mem::base_disp(SCRATCH_GP1, buf_off);
                                match self.loc(rv) {
                                    Loc::Remat(RematConst::I32(c)) => {
                                        self.asm.mov_mi32(false, mem, c)
                                    }
                                    Loc::Remat(RematConst::I64(c)) if i32::try_from(c).is_ok() => {
                                        self.asm.mov_mi32(true, mem, c as i32);
                                    }
                                    Loc::Remat(RematConst::F32(bits)) => {
                                        self.asm.mov_mi32(false, mem, bits as i32);
                                    }
                                    Loc::Remat(RematConst::F64(bits))
                                        if i32::try_from(bits as i64).is_ok() =>
                                    {
                                        self.asm.mov_mi32(true, mem, bits as i64 as i32);
                                    }
                                    _ if ty.is_fp() => {
                                        let xr = self.fp_read(rv, SCRATCH_FP2);
                                        emit_fp_store(&mut self.asm, mem, xr, ty);
                                    }
                                    _ => {
                                        let gr = self.gp_read(rv, SCRATCH_GP2);
                                        self.asm.mov_mr(ty == Ty::I64, mem, gr);
                                    }
                                }
                            }
                        }
                    }
                    let mut moves = Vec::with_capacity(ret_vals.len());
                    for ((&rv, &ty), slot) in ret_vals.iter().zip(&ret_tys).zip(ret_layout.slots) {
                        match slot {
                            AbiSlot::Gp(r) => {
                                moves.push((MoveLoc::Gp(r), MoveLoc::from(self.loc(rv)), ty))
                            }
                            AbiSlot::Xmm(x) => {
                                moves.push((MoveLoc::Xmm(x), MoveLoc::from(self.loc(rv)), ty))
                            }
                            AbiSlot::Stack(_) => {}
                        }
                    }
                    emit_parallel_moves(&mut self.asm, &moves);
                }
                self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                if self.alloc.frame_size == 0
                    && self.alloc.used_callee_gp.is_empty()
                    && self.alloc.used_callee_xmm.is_empty()
                {
                    self.asm.ret();
                } else {
                    let ep = *self.epilogue_ok.get_or_insert_with(|| self.asm.new_label());
                    // The last emitted block can fall straight into `epilogue_ok`.
                    if !epilogue_follows {
                        self.asm.jmp(ep);
                    }
                }
            }
            Term::ReturnCall { func, args } => {
                self.emit_tail_call(args, None, Some(func), epilogue_follows)?;
            }
            Term::ReturnCallIndirect { ci_id, idx, args } => {
                self.emit_tail_call(args, Some((ci_id, idx)), None, epilogue_follows)?;
            }
            Term::CallCatch {
                func,
                args,
                ok_bb,
                catch_bb,
                catch_args,
            } => {
                self.emit_call_catch_abi(
                    args,
                    ok_bb,
                    catch_bb,
                    catch_args,
                    None,
                    Some(func),
                    next_bb,
                )?;
            }
            Term::CallIndirectCatch {
                ci_id,
                idx,
                args,
                ok_bb,
                catch_bb,
                catch_args,
            } => {
                self.emit_call_catch_abi(
                    args,
                    ok_bb,
                    catch_bb,
                    catch_args,
                    Some((ci_id, idx)),
                    None,
                    next_bb,
                )?;
            }
            Term::ThrowActive => {
                self.asm
                    .mov_ri32(SCRATCH_GP1, u32::from(super::INTERNAL_EXN_SIGNAL));
                let ep = self.epilogue_trap_lbl();
                self.asm.jmp(ep);
            }
            Term::Unreachable => {
                let lbl = self.trap_unreach_lbl();
                self.asm.jmp(lbl);
            }
        }
        Ok(())
    }
}

/// Lowers `ir` + `alloc` into position-independent x86-64 machine code (`Asm`).
#[allow(dead_code)]
pub fn lower_ir_to_x64(
    ir: &IrFunc,
    alloc: &AllocResult,
    module: &X64Module,
    layout: &CtxLayout,
    ro: &RodataConsts,
    isa: TargetIsa,
) -> Result<Asm, String> {
    lower_ir_to_x64_with_budget(ir, alloc, module, layout, ro, isa, None, None)
}

/// Lowers `ir` + `alloc` into position-independent x86-64 machine code (`Asm`) while enforcing
/// per-function caps, aggregate cross-worker code/rodata budgets, and cooperative deadlines.
#[allow(clippy::too_many_arguments)]
pub fn lower_ir_to_x64_with_budget(
    ir: &IrFunc,
    alloc: &AllocResult,
    module: &X64Module,
    layout: &CtxLayout,
    ro: &RodataConsts,
    isa: TargetIsa,
    fn_can_trap: Option<&[bool]>,
    budget: Option<&CompileBudget>,
) -> Result<Asm, String> {
    lower_ir_to_x64_with_outline(
        ir,
        alloc,
        module,
        layout,
        ro,
        isa,
        fn_can_trap,
        budget,
        None,
        None,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn lower_ir_to_x64_with_outline(
    ir: &IrFunc,
    alloc: &AllocResult,
    module: &X64Module,
    layout: &CtxLayout,
    ro: &RodataConsts,
    isa: TargetIsa,
    fn_can_trap: Option<&[bool]>,
    budget: Option<&CompileBudget>,
    outline: Option<(&super::outline::FunctionPlan, u32)>,
    placement: Option<&super::NativeStartupFunction>,
    capture_blocks: bool,
) -> Result<Asm, String> {
    if ir.blocks.len() > MAX_BLOCKS_PER_FN {
        return Err(format!(
            "x64: function {} block count ({}) exceeds cap {MAX_BLOCKS_PER_FN}",
            ir.func_index,
            ir.blocks.len()
        ));
    }
    if let Some(b) = budget {
        b.check_deadline()?;
    }
    let init_cap = ir
        .blocks
        .len()
        .saturating_mul(64)
        .saturating_add(128)
        .min(MAX_FN_CODE_BYTES);
    let mut asm = Asm::with_capacity(init_cap);
    asm.use_vex = isa.has_avx2;
    asm.guard_legacy_sse_vzeroupper = isa.has_avx2
        && ir.blocks.iter().any(|bb| {
            bb.insts
                .windows(2)
                .any(|pair| paired_root_inputs(pair[0], pair[1]).is_some())
                || bb.insts.iter().any(|ins| {
                    matches!(
                        ins.op,
                        Op::SlpWideChain { .. }
                            | Op::SimdOuterLoop { .. }
                            | Op::F64x4BinMem { .. }
                            | Op::Avx2ByteMask32 { .. }
                    )
                })
        });
    let bb_labels: Vec<Label> = (0..ir.blocks.len()).map(|_| asm.new_label()).collect();

    let mut l = Lower {
        ir,
        alloc,
        module,
        layout,
        ro,
        isa,
        fn_can_trap,
        asm,
        bb_labels,
        trap_oob: None,
        trap_table_oob: None,
        trap_ci: None,
        trap_div0: None,
        trap_int_ovf: None,
        trap_unreach: None,
        trap_alloc: None,
        trap_unaligned: None,
        extra_traps: Vec::new(),
        aliased_trap: vec![false; ir.blocks.len()],
        trap_interrupt: None,
        trap_prop: None,
        restore_ctx: None,
        epilogue_ok: None,
        epilogue_trap: None,
        cur_bb: 0,
        cur_inst: 0,
        edge_tramps: Vec::new(),
        edge_tramp_cache: HashMap::new(),
        wide_slow_tramps: Vec::new(),
        gc_alloc_stubs: Vec::new(),
        bump_helpers: HashMap::new(),
        outline_fixed_alloc: false,
        cur_gc_alloc_action: GcAllocBatchAction::Normal,
        global_nonnull: Vec::new(),
        known_nonnull: if ir.uses_gc {
            vec![false; ir.val_tys.len()]
        } else {
            Vec::new()
        },
        nonnull_trail: Vec::new(),
        known_young: if ir.uses_gc && layout.is_store {
            vec![false; ir.val_tys.len()]
        } else {
            Vec::new()
        },
        young_trail: Vec::new(),
        val_is_i31: if ir.uses_gc && layout.is_store {
            let mut flags = vec![false; ir.val_tys.len()];
            for bb in &ir.blocks {
                for inst in &bb.insts {
                    if let Some(r) = inst.res {
                        match inst.op {
                            Op::RefI31(_) => flags[r.0 as usize] = true,
                            Op::Copy(src) if flags[src.0 as usize] => flags[r.0 as usize] = true,
                            _ => {}
                        }
                    }
                }
            }
            flags
        } else {
            Vec::new()
        },
        sgp2_val: None,
        fp_nz_consts: None,
        val_upper32_zero: None,
        live_flags: None,
        spill_cache: SpillRegCache::default(),
        entry_call_args: None,
    };

    let bb_nonnull_in = if ir.uses_gc {
        let (gnn, bnn) = compute_gc_nonnull_info(ir, module, alloc);
        l.global_nonnull = gnn;
        bnn
    } else {
        Vec::new()
    };

    // ---- Wrap-Proof Prospective Stack Check BEFORE Any Push or Frame Allocation ----
    // Computes `r11 = ctx->stack_floor + total_push_and_frame` (cannot wrap: user-space addr < 2^47,
    // total <= MAX_FRAME_BYTES + ELIDE_MAX_SUBTREE_STACK_BYTES + 48), then `cmp rsp, r11; jb early_stack_trap`.
    let early_stack_trap = if ir.needs_stack_check {
        let lbl = l.asm.new_label();
        let push_bytes =
            i32::try_from(alloc.used_callee_gp.len() * 8).map_err(|_| "callee save overflow")?;
        let max_cold_gc_spill: i32 = if ir.uses_gc {
            let base = alloc
                .safepoints
                .iter()
                .map(|sp| (((sp.gc_regs.len() + sp.ext_regs.len()) * 8) + 15) & !15)
                .max()
                .unwrap_or(0) as i32;
            // Account for optional shared cold GC helper return address + 16B stack alignment pad.
            if layout.is_store { base + 16 } else { base }
        } else {
            0
        };
        let total_push_and_frame = alloc
            .frame_size
            .checked_add(push_bytes)
            .and_then(|v| v.checked_add(max_cold_gc_spill))
            .and_then(|v| v.checked_add(ir.elided_callee_stack_bytes))
            .ok_or("x64: stack check frame size overflow")?;
        l.asm
            .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STACK_FLOOR));
        if total_push_and_frame > 0 {
            l.asm.add_ri(true, SCRATCH_GP1, total_push_and_frame);
        }
        l.asm.cmp_rr(true, Gp::Rsp, SCRATCH_GP1);
        l.asm.jcc(Cond::B, lbl);
        Some(lbl)
    } else {
        None
    };

    // ---- Prologue ----
    for &g in &alloc.used_callee_gp {
        l.asm.push(g);
    }
    if alloc.frame_size > 0 {
        l.asm.sub_ri(true, Gp::Rsp, alloc.frame_size);
    }
    if layout.store_context_restore == super::StoreContextRestore::Shared
        && let Some(slot) = alloc.store_saved_r15_off
    {
        l.asm.mov_mr(true, Mem::base_disp(Gp::Rsp, slot), Gp::R15);
    }
    for (i, &x) in alloc.used_callee_xmm.iter().enumerate() {
        l.asm.movdqu_mx(
            Mem::base_disp(Gp::Rsp, alloc.saved_xmm_base + (i as i32) * 16),
            x,
        );
    }
    if let Some(ptr_slot) = alloc.saved_ret_ptr_off {
        if layout.is_store {
            l.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
            l.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(SCRATCH_GP1, STORE_OFF_RET_SPILL_PTR),
            );
        } else {
            l.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(Gp::R15, OFF_RET_SPILL_PTR),
            );
        }
        l.asm
            .mov_mr(true, Mem::base_disp(Gp::Rsp, ptr_slot), SCRATCH_GP1);
    }

    // Move incoming Wasm parameters using the unified typed ABI layout shared with `regalloc`.
    if !ir.params.is_empty() {
        let incoming_stack_base = alloc
            .frame_size
            .checked_add((alloc.used_callee_gp.len() as i32 + 1) * 8)
            .ok_or("x64: incoming stack base overflow")?;
        let param_tys: Vec<Ty> = ir
            .params
            .iter()
            .map(|&pv| ir.val_tys[pv.0 as usize])
            .collect();
        let arg_layout = layout_args(&param_tys)?;
        let mut overflow = Vec::new();
        let mut moves = Vec::with_capacity(ir.params.len());
        for ((&pv, &ty), slot) in ir.params.iter().zip(&param_tys).zip(arg_layout.slots) {
            let src = match slot {
                AbiSlot::Gp(r) => MoveLoc::Gp(r),
                AbiSlot::Xmm(x) => MoveLoc::Xmm(x),
                AbiSlot::Stack(off) if l.layout.is_store => {
                    overflow.push((pv, ty, off));
                    continue;
                }
                AbiSlot::Stack(off) => {
                    let s = incoming_stack_base
                        .checked_add(off)
                        .ok_or("x64: incoming stack arg overflow")?;
                    MoveLoc::Stack(s)
                }
            };
            moves.push((MoveLoc::from(alloc.locs[pv.0 as usize]), src, ty));
        }
        emit_parallel_moves(&mut l.asm, &moves);
        if !overflow.is_empty() {
            l.asm
                .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
            l.asm.mov_rm(
                true,
                SCRATCH_GP2,
                Mem::base_disp(SCRATCH_GP2, crate::x64::STORE_OFF_ARG_SPILL_PTR),
            );
            for (pv, ty, off) in overflow {
                let src = Mem::base_disp(SCRATCH_GP2, off);
                if ty.is_gp() {
                    l.asm.mov_rm(ty == Ty::I64, SCRATCH_GP1, src);
                    l.gp_commit(pv, SCRATCH_GP1);
                } else {
                    emit_fp_load(&mut l.asm, SCRATCH_FP1, src, ty);
                    l.fp_commit(pv, SCRATCH_FP1);
                }
            }
        } else {
            // The parallel moves use dedicated scratch registers. An incoming
            // register survives unless another prologue move writes it.
            let overwritten = moves.iter().fold(0u16, |mask, &(dst, src, _)| match dst {
                MoveLoc::Gp(reg) if dst != src => mask | (1 << reg.id()),
                _ => mask,
            });
            let mut retained = [None; CALL_GP_ARGS.len()];
            for (&param, &(dst, src, _)) in ir.params.iter().zip(&moves) {
                if let (MoveLoc::Stack(_), MoveLoc::Gp(reg)) = (dst, src)
                    && (overwritten & (1 << reg.id())) == 0
                    && let Some(index) = CALL_GP_ARGS.iter().position(|&arg_reg| arg_reg == reg)
                {
                    retained[index] = Some(param);
                }
            }
            if retained.iter().any(Option::is_some) {
                // On a backedge to bb0, only the allocated homes are valid.
                let mut has_entry_edge = false;
                for block in &ir.blocks {
                    block.term.for_each_succ(&ir.br_tables, |successor| {
                        has_entry_edge |= successor.0 == 0;
                    });
                }
                if !has_entry_edge {
                    l.entry_call_args = Some((l.asm.code.len(), retained));
                }
            }
        }
    }

    let mut charged_code = 0usize;
    let mut charged_rodata = 0usize;
    let check_limits = |asm: &Asm,
                        charged_code: &mut usize,
                        charged_rodata: &mut usize|
     -> Result<(), String> {
        if asm.code.len() > MAX_FN_CODE_BYTES {
            return Err(format!(
                "x64: function {} code ({} B) exceeds cap {MAX_FN_CODE_BYTES} B",
                ir.func_index,
                asm.code.len()
            ));
        }
        if asm.local_rodata.len() > MAX_FN_LOCAL_RODATA_BYTES {
            return Err(format!(
                "x64: function {} local_rodata ({} B) exceeds cap {MAX_FN_LOCAL_RODATA_BYTES} B",
                ir.func_index,
                asm.local_rodata.len()
            ));
        }
        if let Some(b) = budget {
            let dc = asm.code.len().saturating_sub(*charged_code);
            if dc > 0 {
                b.charge_code(dc)?;
                *charged_code = asm.code.len();
            }
            let dr = asm.local_rodata.len().saturating_sub(*charged_rodata);
            if dr > 0 {
                b.charge_rodata(dr)?;
                *charged_rodata = asm.local_rodata.len();
            }
        }
        Ok(())
    };

    // Count SSA uses once so adjacent single-use checked scalar loads can fold directly into
    // x86-64 memory-source ALU/FP/Cmp instructions (skipped under `--spectre-mitigations`).
    let mut use_cnt = if !layout.spectre_mitigations {
        let mut counts = vec![0u32; ir.val_tys.len()];
        for &bid in &alloc.block_order {
            let bb = &ir.blocks[bid as usize];
            for inst in &bb.insts {
                inst.op.for_each_use(&ir.val_pool, |v| {
                    counts[v.0 as usize] = counts[v.0 as usize].saturating_add(1);
                });
            }
            bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                counts[v.0 as usize] = counts[v.0 as usize].saturating_add(1);
            });
        }
        counts
    } else {
        Vec::new()
    };

    let hoisted_int_reg = pick_hoisted_interrupt_ptr_reg(
        ir,
        layout,
        alloc,
        l.entry_call_args.as_ref().map(|(_, r)| r),
    );
    if let Some(reg) = hoisted_int_reg {
        l.asm.mov_rm(
            true,
            reg,
            Mem::base_disp(Gp::R15, super::OFF_STORE_INTERRUPT_WORD),
        );
        if let Some((ref mut code_len, _)) = l.entry_call_args {
            *code_len = l.asm.code.len();
        }
    }

    if let Some((plan, _)) = outline {
        // A leaf CALL pushes precisely eight bytes. Reuse headroom already
        // included in the original prospective check. Stubs and teardown
        // never establish a frame boundary for outlining.
        let checked_headroom = ir.elided_callee_stack_bytes >= 8
            || (ir.uses_gc
                && alloc
                    .safepoints
                    .iter()
                    .any(|sp| !sp.gc_regs.is_empty() || !sp.ext_regs.is_empty()));
        if !layout.is_store
            || !ir.needs_stack_check
            || !checked_headroom
            || l.asm.guard_legacy_sse_vzeroupper
        {
            return Err(format!(
                "native outline definition {} lacks a checked stable frame",
                plan.ordinal
            ));
        }
        l.asm.begin_outlining(plan);
    }
    // ---- Basic Blocks ----
    let packed_blocks = placement.map(|f| f.order(&alloc.block_order)).transpose()?;
    l.asm.layout_profiled = placement.is_some();
    let split = packed_blocks
        .as_ref()
        .and_then(|(order, hot)| (*hot < order.len()).then_some(*hot));
    let emission_order = packed_blocks
        .as_ref()
        .map_or(alloc.block_order.as_slice(), |(order, _)| order.as_slice());
    let hot_helpers = split.is_some();
    // A terminal block has no live-out values. Pure computations and edge
    // copies into its params can disappear along with the block. Loop headers
    // retain their poll and entry retains the prologue fallthrough.
    for &bid in emission_order {
        let bb = &ir.blocks[bid as usize];
        if bid == 0 || bb.is_loop_header || !matches!(bb.term, Term::Unreachable) {
            continue;
        }
        let (prefix, code) = if let Some((last, prefix)) = bb.insts.split_last()
            && let Op::Trap(code) = last.op
        {
            (prefix, code)
        } else {
            (bb.insts.as_slice(), TRAP_UNREACHABLE)
        };
        if prefix.iter().all(|i| !i.op.has_side_effect()) {
            l.bb_labels[bid as usize] = l.trap_label(code);
            l.aliased_trap[bid as usize] = true;
        }
    }
    let mut end_for_block = Vec::new();
    if capture_blocks {
        end_for_block.resize(ir.blocks.len(), None);
        for &bid in &alloc.block_order {
            let end = l.asm.new_label();
            end_for_block[bid as usize] = Some(end);
            let start = if l.aliased_trap[bid as usize] {
                end
            } else {
                l.bb_labels[bid as usize]
            };
            l.asm.block_labels.push((start, end));
        }
    }
    let cold =
        layout.is_store && ir.uses_gc && module.is_squid_cold(ir.func_index - module.imports.len());
    let mut batches = Vec::new();
    let outline_blocks = if layout.is_store
        && ir.uses_gc
        && !cold
        && alloc.safepoints.len() >= MIN_NON_LOOP_FIXED_SITES
    {
        batches.resize_with(ir.blocks.len(), Vec::new);
        for (i, &bid) in emission_order.iter().enumerate() {
            if let Some(b) = budget
                && i.is_multiple_of(64)
            {
                b.check_deadline()?;
            }
            batches[bid as usize] =
                compute_gc_alloc_batches(&ir.blocks[bid as usize], bid, ir, module, alloc);
        }
        non_loop_alloc_blocks(ir, module, alloc, &batches)
    } else {
        Vec::new()
    };
    for (oi, &bid) in emission_order.iter().enumerate() {
        if split == Some(oi) {
            let ep = *l.epilogue_ok.get_or_insert_with(|| l.asm.new_label());
            l.asm.bind(ep);
            l.emit_epilogue_body();
            if layout.store_context_restore == super::StoreContextRestore::Shared
                && alloc.store_saved_r15_off.is_some()
            {
                l.restore_ctx.get_or_insert_with(|| l.asm.new_label());
                l.emit_store_restore_ctx_stub();
            }
            l.asm.mark_fragment_split();
        }
        if let Some(b) = budget
            && (oi & 63) == 0
        {
            b.check_deadline()?;
        }
        if l.aliased_trap[bid as usize] {
            if let Some(Some(end)) = end_for_block.get(bid as usize) {
                l.asm.bind(*end);
            }
            continue;
        }
        let bb = &ir.blocks[bid as usize];
        if bb.is_loop_header && oi > 0 {
            l.asm.mark_align16(l.bb_labels[bid as usize]);
        }
        l.asm.bind(l.bb_labels[bid as usize]);
        if layout.is_store && bb.is_loop_header && !is_small_bounded_leaf_loop(ir, bid) {
            let trap_int = l.trap_interrupt_lbl();
            if let Some(reg) = hoisted_int_reg {
                l.asm.cmp_mi8(false, Mem::base(reg), 0);
            } else {
                l.asm.mov_rm(
                    true,
                    SCRATCH_GP1,
                    Mem::base_disp(Gp::R15, super::OFF_STORE_INTERRUPT_WORD),
                );
                l.asm.cmp_mi8(false, Mem::base(SCRATCH_GP1), 0);
            }
            l.asm.jcc(Cond::Ne, trap_int);
        }
        let gc_alloc_batch = if let Some(batch) = batches.get_mut(bid as usize) {
            std::mem::take(batch)
        } else if ir.uses_gc {
            compute_gc_alloc_batches(bb, bid, ir, module, alloc)
        } else {
            Vec::new()
        };
        l.outline_fixed_alloc = cold || outline_blocks.get(bid as usize) == Some(&true);
        l.cur_bb = bid;
        l.live_flags = None;
        l.spill_cache.clear();
        l.sgp2_val = None;
        l.clear_known_nonnull();
        l.clear_known_young();
        if let Some(in_nn) = bb_nonnull_in.get(bid as usize) {
            for &vid in in_nn {
                l.mark_known_nonnull(Val(vid));
            }
        }
        let fragment_end = split
            .filter(|&cut| oi < cut)
            .unwrap_or(emission_order.len());
        let next_bb = emission_order[oi + 1..fragment_end]
            .iter()
            .copied()
            .find(|&next| !l.aliased_trap[next as usize]);
        let epilogue_follows = next_bb.is_none() && (!hot_helpers || split == Some(fragment_end));
        let mut term_fused = false;
        let mut ii = 0usize;
        while ii < bb.insts.len() {
            if outline.is_some() {
                l.asm.outline_frame_boundary();
            }
            let inst = bb.insts[ii];
            if ii + 1 < bb.insts.len() {
                l.spill_cache.populate_scratch = [false, false];
                if l.try_fuse_mul_wide(inst, bb.insts[ii + 1])
                    || l.try_fuse_add_carry(inst, bb.insts[ii + 1])
                    || l.try_fuse_sqrt_pair(inst, bb.insts[ii + 1])
                {
                    ii += 2;
                    if (ii & 255) == 0 {
                        if let Some(b) = budget {
                            b.check_deadline()?;
                        }
                        check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
                    } else if l.asm.code.len() > MAX_FN_CODE_BYTES {
                        return Err(format!(
                            "x64: function {} code ({} B) exceeds cap {MAX_FN_CODE_BYTES} B",
                            ir.func_index,
                            l.asm.code.len()
                        ));
                    }
                    continue;
                }
            }
            if !use_cnt.is_empty()
                && ii + 1 == bb.insts.len()
                && let Some(ev) = inst.res
                && use_cnt[ev.0 as usize] == 1
                && let Term::BranchIf {
                    cond,
                    then_bb,
                    then_args,
                    else_bb,
                    else_args,
                } = bb.term
                && cond == ev
            {
                let fused = match inst.op {
                    Op::I32Eqz(a) => Some((CmpBranchKind::I32Imm(CmpOp::Eq, 0), a, a)),
                    Op::I64Eqz(a) => Some((CmpBranchKind::I64Imm(CmpOp::Eq, 0), a, a)),
                    Op::RefEq(a, b) => Some((CmpBranchKind::I64(CmpOp::Eq), a, b)),
                    _ => None,
                };
                if let Some((kind, a, b)) = fused {
                    l.cur_inst = u32::MAX;
                    l.emit_term(
                        Term::CmpBranch {
                            kind,
                            a,
                            b,
                            then_bb,
                            then_args,
                            else_bb,
                            else_args,
                        },
                        next_bb,
                        epilogue_follows,
                        budget,
                        &mut charged_rodata,
                    )?;
                    term_fused = true;
                    break;
                }
            }
            if !use_cnt.is_empty()
                && let Some(lv) = inst.res
                && use_cnt[lv.0 as usize] == 1
                && let Some((lty, ag, mem)) = l.foldable_mem_load(inst.op)
            {
                if ii + 1 < bb.insts.len() {
                    let next_inst = bb.insts[ii + 1];
                    l.spill_cache.committed_scratch = None;
                    l.spill_cache.populate_scratch = [false, false];
                    if l.try_fuse_load_into_inst(lv, lty, ag, mem, next_inst.res, next_inst.op) {
                        if l.spill_cache.committed_scratch != Some(0) {
                            l.spill_cache.scratch[0] = None;
                        }
                        l.spill_cache.scratch[1] = None;
                        ii += 2;
                        if (ii & 255) == 0 {
                            if let Some(b) = budget {
                                b.check_deadline()?;
                            }
                            check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
                        } else if l.asm.code.len() > MAX_FN_CODE_BYTES {
                            return Err(format!(
                                "x64: function {} code ({} B) exceeds cap {MAX_FN_CODE_BYTES} B",
                                ir.func_index,
                                l.asm.code.len()
                            ));
                        }
                        continue;
                    }
                } else {
                    l.spill_cache.populate_scratch = [false, false];
                    if l.try_fuse_load_into_term(lv, lty, mem, bb.term, next_bb) {
                        term_fused = true;
                        break;
                    }
                }
            }
            let bc_guard_covered = match inst.op {
                Op::BoundsCheck {
                    addr,
                    end_off,
                    for_bulk: false,
                } if layout.use_guard_pages && !layout.memory64 => {
                    bounds_check_covered_by_subsequent_mem_op(&bb.insts, ii + 1, addr, end_off)
                }
                _ => false,
            };
            let (keep_sgp1, keep_sgp2) =
                l.op_preserves_scratch_gp(inst.res, inst.op, bc_guard_covered);
            if !keep_sgp1 {
                l.spill_cache.scratch[0] = None;
            }
            if !keep_sgp2 {
                l.spill_cache.scratch[1] = None;
            }
            l.spill_cache.populate_scratch = [keep_sgp1, keep_sgp2];
            l.spill_cache.committed_scratch = None;
            l.cur_inst = ii as u32;
            l.cur_gc_alloc_action = gc_alloc_batch
                .get(ii)
                .copied()
                .unwrap_or(GcAllocBatchAction::Normal);
            l.emit_inst(inst.res, inst.op, bc_guard_covered)?;
            l.cur_gc_alloc_action = GcAllocBatchAction::Normal;
            if !keep_sgp1 && l.spill_cache.committed_scratch != Some(0) {
                l.spill_cache.scratch[0] = None;
            }
            if !keep_sgp2 && l.spill_cache.committed_scratch != Some(1) {
                l.spill_cache.scratch[1] = None;
            }
            if (ii & 255) == 255 {
                if let Some(b) = budget {
                    b.check_deadline()?;
                }
                check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
            } else if l.asm.code.len() > MAX_FN_CODE_BYTES {
                return Err(format!(
                    "x64: function {} code ({} B) exceeds cap {MAX_FN_CODE_BYTES} B",
                    ir.func_index,
                    l.asm.code.len()
                ));
            }
            ii += 1;
        }
        if !term_fused && !bb.insts.last().is_some_and(|i| matches!(i.op, Op::Trap(_))) {
            let term_keeps_scratch = matches!(
                bb.term,
                Term::BranchIf { .. }
                    | Term::CmpBranch {
                        kind: CmpBranchKind::I32(_)
                            | CmpBranchKind::I32Imm(..)
                            | CmpBranchKind::I64(_)
                            | CmpBranchKind::I64Imm(..),
                        ..
                    }
            );
            if !term_keeps_scratch {
                l.spill_cache.scratch = [None, None];
            }
            l.spill_cache.populate_scratch = [false, false];
            l.cur_inst = u32::MAX;
            if outline.is_some() {
                l.asm.outline_frame_boundary();
            }
            l.emit_term(
                bb.term,
                next_bb,
                epilogue_follows,
                budget,
                &mut charged_rodata,
            )?;
        }
        if capture_blocks {
            l.asm
                .bind(end_for_block[bid as usize].expect("reachable block has end label"));
        }
        check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
    }
    let _ = &mut use_cnt;
    if outline.is_some() {
        l.asm.end_outline_frame();
    }

    // ---- Shared Normal Epilogue (placed immediately after basic blocks for zero-jump fallthrough) ----
    if !hot_helpers && let Some(ep) = l.epilogue_ok {
        l.asm.bind(ep);
        l.emit_epilogue_body();
    }

    // ---- Edge-copy trampolines ----
    let tramps = std::mem::take(&mut l.edge_tramps);
    for (ti, (lbl, target_bb, args)) in tramps.into_iter().enumerate() {
        if let Some(b) = budget
            && (ti & 63) == 0
        {
            b.check_deadline()?;
        }
        l.asm.bind(lbl);
        l.emit_edge_moves(target_bb, args);
        l.asm.jmp(l.bb_labels[target_bb as usize]);
        check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
    }

    // ---- Cold out-of-line 128-bit overlap fallbacks for `Op::SlpWideChain` ----
    let wide_tramps = std::mem::take(&mut l.wide_slow_tramps);
    for (ti, (slow_lbl, resume_lbl, desc_idx, args)) in wide_tramps.into_iter().enumerate() {
        if let Some(b) = budget
            && (ti & 15) == 0
        {
            b.check_deadline()?;
        }
        l.asm.bind(slow_lbl);
        l.emit_slp_wide_overlap_fallback(desc_idx, args);
        l.asm.jmp(resume_lbl);
        check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
    }

    if !hot_helpers && l.restore_ctx.is_some() {
        l.emit_store_restore_ctx_stub();
        check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
    }

    // ---- Cold out-of-line `HELPER_GC_COLLECT` slow-path stubs ----
    let gc_stubs = std::mem::take(&mut l.gc_alloc_stubs);
    if !gc_stubs.is_empty() || !l.bump_helpers.is_empty() {
        let gc_off = l
            .layout
            .gc
            .as_ref()
            .ok_or("x64: cold GC alloc stub without GcCtxLayout")?
            .gc_state_off;
        let trap_alloc = l.trap_alloc_lbl();
        let pushed_callee_mask = l.pushed_callee_mask();
        let caller_ret_off = l.frame_caller_ret_off();

        // Pre-count StoreCdylib stub keys so repeated root sets (>= 2 sites) share one cold helper
        // and one SafepointRecord instead of duplicating spill/reload/safepoint code per site.
        let mut store_key_counts: HashMap<SharedGcKey, usize> = HashMap::new();
        let mut store_stub_keys: Vec<Option<SharedGcKey>> = Vec::with_capacity(gc_stubs.len());
        if l.layout.is_store {
            for stub in &gc_stubs {
                let plan = l.alloc.safepoint_for(stub.bb, stub.inst).ok_or_else(|| {
                    format!(
                        "x64: missing SafepointPlan for cold GC stub fn {} bb{} inst {}",
                        l.ir.func_index, stub.bb, stub.inst
                    )
                })?;
                let key = store_gc_key(plan);
                *store_key_counts.entry(key.clone()).or_insert(0) += 1;
                store_stub_keys.push(Some(key));
            }
        }
        let mut shared_helpers: HashMap<SharedGcKey, Label> = HashMap::new();
        let mut shared_helper_list: Vec<(SharedGcKey, Label)> = Vec::new();
        if l.layout.is_store {
            for key in store_stub_keys.iter().flatten() {
                if store_key_counts.get(key).copied().unwrap_or(0) >= 2
                    && !shared_helpers.contains_key(key)
                {
                    let lbl = l.asm.new_label();
                    shared_helpers.insert(key.clone(), lbl);
                    shared_helper_list.push((key.clone(), lbl));
                }
            }
        }

        for (si, stub) in gc_stubs.into_iter().enumerate() {
            if let Some(b) = budget
                && (si & 63) == 0
            {
                b.check_deadline()?;
            }
            l.asm.bind(stub.slow_lbl);
            l.cur_bb = stub.bb;
            l.cur_inst = stub.inst;

            if l.layout.is_store {
                let key = store_stub_keys[si].as_ref().unwrap();
                if let Some(&helper_lbl) = shared_helpers.get(key) {
                    match stub.kind {
                        ColdGcAllocKind::FixedStore(sz_i32) => {
                            if sz_i32 >= 0 {
                                l.asm.mov_ri32(SCRATCH_GP2, sz_i32 as u32);
                            } else {
                                l.asm.mov_ri64(SCRATCH_GP2, sz_i32 as u64);
                            }
                            l.asm.call_label(helper_lbl);
                            l.asm.add_ri(true, SCRATCH_GP2, sz_i32);
                            l.asm.jmp(stub.ret_lbl);
                        }
                        ColdGcAllocKind::DynStore => {
                            // The shared fixed/dynamic helper returns the new
                            // nursery cursor in R10. Save the size only on a miss.
                            l.asm.sub_rm(
                                true,
                                SCRATCH_GP2,
                                Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_PTR),
                            );
                            l.asm.mov_mr(
                                true,
                                Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP),
                                SCRATCH_GP2,
                            );
                            l.asm.call_label(helper_lbl);
                            l.asm.add_rm(
                                true,
                                SCRATCH_GP2,
                                Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP),
                            );
                            l.asm.jmp(stub.ret_lbl);
                        }
                        ColdGcAllocKind::FixedStandalone(_) | ColdGcAllocKind::DynStandalone => {
                            unreachable!("standalone GC stub in StoreCdylib")
                        }
                    }
                    check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
                    continue;
                }

                // Unique StoreCdylib site: emit inline, keeping callee-saved GC regs in
                // `live_callee_mask` (zero temporary stack spills for Rbx..R14!).
                let n_regs = key.spill_gc_regs.len() + key.spill_ext_regs.len();
                let pad = if n_regs > 0 {
                    (((n_regs * 8) + 15) & !15) as i32
                } else {
                    0
                };
                let (stub_gc_slots, stub_ext_slots) = if pad > 0 {
                    l.asm.sub_ri(true, Gp::Rsp, pad);
                    let mut slot_i = 0i32;
                    let mut gslots =
                        Vec::with_capacity(key.spill_gc_regs.len() + key.gc_slots.len());
                    let mut eslots =
                        Vec::with_capacity(key.spill_ext_regs.len() + key.ext_slots.len());
                    for &g in &key.spill_gc_regs {
                        l.asm.mov_mr(true, Mem::base_disp(Gp::Rsp, slot_i), g);
                        gslots.push(slot_i);
                        slot_i += 8;
                    }
                    for &g in &key.spill_ext_regs {
                        l.asm.mov_mr(true, Mem::base_disp(Gp::Rsp, slot_i), g);
                        eslots.push(slot_i);
                        slot_i += 8;
                    }
                    for &off in &key.gc_slots {
                        gslots.push(off + pad);
                    }
                    for &off in &key.ext_slots {
                        eslots.push(off + pad);
                    }
                    (gslots, eslots)
                } else {
                    (key.gc_slots.clone(), key.ext_slots.clone())
                };
                match stub.kind {
                    ColdGcAllocKind::FixedStore(sz_i32) => {
                        if sz_i32 >= 0 {
                            l.asm.mov_ri32(SCRATCH_GP2, sz_i32 as u32);
                        } else {
                            l.asm.mov_ri64(SCRATCH_GP2, sz_i32 as u64);
                        }
                    }
                    ColdGcAllocKind::DynStore => {
                        l.asm.sub_rm(
                            true,
                            SCRATCH_GP2,
                            Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_PTR),
                        );
                    }
                    ColdGcAllocKind::FixedStandalone(_) | ColdGcAllocKind::DynStandalone => {
                        unreachable!("standalone GC stub in StoreCdylib")
                    }
                }
                l.asm.call_reloc(RelocTarget::Helper(HELPER_GC_COLLECT));
                l.asm.record_safepoint_with_callee_masks(
                    caller_ret_off + (pad as u32),
                    stub_gc_slots,
                    stub_ext_slots,
                    key.live_callee_mask,
                    pushed_callee_mask,
                );
                if pad > 0 {
                    let mut reload_i = 0i32;
                    for &g in &key.spill_gc_regs {
                        l.asm.mov_rm(true, g, Mem::base_disp(Gp::Rsp, reload_i));
                        reload_i += 8;
                    }
                    for &g in &key.spill_ext_regs {
                        l.asm.mov_rm(true, g, Mem::base_disp(Gp::Rsp, reload_i));
                        reload_i += 8;
                    }
                    l.asm.add_ri(true, Gp::Rsp, pad);
                }
                l.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                l.asm.jcc(Cond::Ne, trap_alloc);
                l.asm
                    .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                let cursor = Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_PTR);
                if let ColdGcAllocKind::FixedStore(size) = stub.kind {
                    l.asm.mov_rm(true, SCRATCH_GP2, cursor);
                    l.asm.add_ri(true, SCRATCH_GP2, size);
                } else {
                    // HELPER_GC_COLLECT preserves the requested size in R10.
                    l.asm.add_rm(true, SCRATCH_GP2, cursor);
                }
                l.asm.jmp(stub.ret_lbl);
                check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
                continue;
            }

            let plan = l.alloc.safepoint_for(stub.bb, stub.inst).ok_or_else(|| {
                format!(
                    "x64: missing SafepointPlan for cold GC stub fn {} bb{} inst {}",
                    l.ir.func_index, stub.bb, stub.inst
                )
            })?;
            let n_regs = plan.gc_regs.len() + plan.ext_regs.len();
            let pad = if n_regs > 0 {
                (((n_regs * 8) + 15) & !15) as i32
            } else {
                0
            };
            let (stub_gc_slots, stub_ext_slots) = if pad > 0 {
                l.asm.sub_ri(true, Gp::Rsp, pad);
                let mut slot_i = 0i32;
                let mut gslots = Vec::with_capacity(plan.gc_regs.len() + plan.gc_slots.len());
                let mut eslots = Vec::with_capacity(plan.ext_regs.len() + plan.ext_slots.len());
                for &g in &plan.gc_regs {
                    l.asm.mov_mr(true, Mem::base_disp(Gp::Rsp, slot_i), g);
                    gslots.push(slot_i);
                    slot_i += 8;
                }
                for &g in &plan.ext_regs {
                    l.asm.mov_mr(true, Mem::base_disp(Gp::Rsp, slot_i), g);
                    eslots.push(slot_i);
                    slot_i += 8;
                }
                for &off in &plan.gc_slots {
                    gslots.push(off + pad);
                }
                for &off in &plan.ext_slots {
                    eslots.push(off + pad);
                }
                (gslots, eslots)
            } else {
                (plan.gc_slots.clone(), plan.ext_slots.clone())
            };
            match stub.kind {
                ColdGcAllocKind::FixedStandalone(size_bytes) => {
                    l.asm.mov_ri32(SCRATCH_GP2, size_bytes);
                }
                ColdGcAllocKind::DynStandalone => {}
                ColdGcAllocKind::FixedStore(_) | ColdGcAllocKind::DynStore => {
                    unreachable!("StoreCdylib stub handled above")
                }
            }
            l.asm.call_reloc(RelocTarget::Helper(HELPER_GC_COLLECT));
            l.asm.record_safepoint_with_callee_masks(
                caller_ret_off + (pad as u32),
                stub_gc_slots,
                stub_ext_slots,
                0,
                pushed_callee_mask,
            );
            if pad > 0 {
                let mut reload_i = 0i32;
                for &g in &plan.gc_regs {
                    l.asm.mov_rm(true, g, Mem::base_disp(Gp::Rsp, reload_i));
                    reload_i += 8;
                }
                for &g in &plan.ext_regs {
                    l.asm.mov_rm(true, g, Mem::base_disp(Gp::Rsp, reload_i));
                    reload_i += 8;
                }
                l.asm.add_ri(true, Gp::Rsp, pad);
            }
            l.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
            l.asm.jcc(Cond::Ne, trap_alloc);
            match stub.kind {
                ColdGcAllocKind::FixedStandalone(size_bytes) => {
                    l.asm.mov_rm(
                        true,
                        SCRATCH_GP2,
                        Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_ALLOC_PTR),
                    );
                    if let Ok(sz_i32) = i32::try_from(size_bytes) {
                        l.asm
                            .lea(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP2, sz_i32));
                    } else {
                        l.asm.mov_ri64(SCRATCH_GP1, u64::from(size_bytes));
                        l.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    }
                    l.asm.jmp(stub.ret_lbl);
                }
                ColdGcAllocKind::DynStandalone => {
                    l.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_ALLOC_PTR),
                    );
                    l.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    l.asm.jmp(stub.ret_lbl);
                }
                ColdGcAllocKind::FixedStore(_) | ColdGcAllocKind::DynStore => unreachable!(),
            }
            check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
        }

        // Emit deduplicated per-function StoreCdylib cold GC helpers.
        // Entry: `R10 = req_bytes`, `[rsp]` = return address in the allocating function (`rsp % 16 == 8`).
        // The slow-only variant returns the refreshed cursor. The bump variant
        // commits the allocation and returns the old cursor in R10 and Xmm14.
        let mut bump_helpers: Vec<_> = l.bump_helpers.drain().collect();
        bump_helpers.sort_unstable_by_key(|(_, label)| label.0);
        for ((key, helper_lbl), bump) in shared_helper_list
            .into_iter()
            .map(|h| (h, false))
            .chain(bump_helpers.into_iter().map(|h| (h, true)))
        {
            l.asm.bind(helper_lbl);
            let cursor = Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_PTR);
            let commit = bump.then(|| l.asm.new_label());
            if let Some(commit) = commit {
                let miss = l.asm.new_label();
                let overflow = l.asm.new_label();
                l.asm
                    .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                l.asm.add_rm(true, SCRATCH_GP2, cursor);
                l.asm.jcc(Cond::B, overflow);
                l.asm.cmp_rm(
                    true,
                    SCRATCH_GP2,
                    Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_LIMIT),
                );
                l.asm.jcc(Cond::A, miss);
                l.asm.bind(commit);
                l.asm.movsd_xm(SCRATCH_FP2, cursor);
                l.asm.mov_mr(true, cursor, SCRATCH_GP2);
                l.asm.movq_rx(SCRATCH_GP2, SCRATCH_FP2);
                l.asm.ret();
                l.asm.bind(overflow);
                l.asm.add_ri(true, Gp::Rsp, 8);
                l.asm.jmp(trap_alloc);
                l.asm.bind(miss);
                l.asm.sub_rm(true, SCRATCH_GP2, cursor);
            }
            let n_regs = key.spill_gc_regs.len() + key.spill_ext_regs.len();
            // After caller's `call helper_lbl` (-8B), subtract `pad` so `(pad + 8) % 16 == 0`
            // (keeping `rsp % 16 == 0` at `call HELPER_GC_COLLECT`, with `pad >= 8`).
            let pad = ((((n_regs * 8) + 8 + 15) & !15) - 8) as i32;
            l.asm.sub_ri(true, Gp::Rsp, pad);
            let mut slot_i = 0i32;
            let mut gslots = Vec::with_capacity(key.spill_gc_regs.len() + key.gc_slots.len());
            let mut eslots = Vec::with_capacity(key.spill_ext_regs.len() + key.ext_slots.len());
            for &g in &key.spill_gc_regs {
                l.asm.mov_mr(true, Mem::base_disp(Gp::Rsp, slot_i), g);
                gslots.push(slot_i);
                slot_i += 8;
            }
            for &g in &key.spill_ext_regs {
                l.asm.mov_mr(true, Mem::base_disp(Gp::Rsp, slot_i), g);
                eslots.push(slot_i);
                slot_i += 8;
            }
            let frame_shift = pad + 8;
            for &off in &key.gc_slots {
                gslots.push(off + frame_shift);
            }
            for &off in &key.ext_slots {
                eslots.push(off + frame_shift);
            }
            l.asm.call_reloc(RelocTarget::Helper(HELPER_GC_COLLECT));
            l.asm.record_safepoint_with_callee_masks(
                caller_ret_off + (frame_shift as u32),
                gslots,
                eslots,
                key.live_callee_mask,
                pushed_callee_mask,
            );
            let mut reload_i = 0i32;
            for &g in &key.spill_gc_regs {
                l.asm.mov_rm(true, g, Mem::base_disp(Gp::Rsp, reload_i));
                reload_i += 8;
            }
            for &g in &key.spill_ext_regs {
                l.asm.mov_rm(true, g, Mem::base_disp(Gp::Rsp, reload_i));
                reload_i += 8;
            }
            let lbl_oom = l.asm.new_label();
            l.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
            l.asm.jcc(Cond::Ne, lbl_oom);
            l.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
            l.asm.add_ri(true, Gp::Rsp, pad);
            if let Some(commit) = commit {
                // HELPER_GC_COLLECT preserves the request in R10.
                l.asm.add_rm(true, SCRATCH_GP2, cursor);
                l.asm.jmp(commit);
            } else {
                l.asm.mov_rm(true, SCRATCH_GP2, cursor);
                l.asm.ret();
            }
            l.asm.bind(lbl_oom);
            l.asm.add_ri(true, Gp::Rsp, frame_shift);
            l.asm.jmp(trap_alloc);
            check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
        }
    }

    // ---- Shared Cold Trap Stubs ----
    let has_any_trap = l.trap_oob.is_some()
        || l.trap_table_oob.is_some()
        || l.trap_ci.is_some()
        || l.trap_div0.is_some()
        || l.trap_int_ovf.is_some()
        || l.trap_unreach.is_some()
        || l.trap_alloc.is_some()
        || l.trap_unaligned.is_some()
        || l.trap_interrupt.is_some()
        || !l.extra_traps.is_empty()
        || l.trap_prop.is_some()
        || l.epilogue_trap.is_some();

    if has_any_trap {
        let ep_trap = l.epilogue_trap_lbl();
        let stubs: [(Option<Label>, u8); 8] = [
            (l.trap_oob, TRAP_OOB),
            (l.trap_table_oob, TRAP_TABLE_OOB),
            (l.trap_ci, TRAP_INDIRECT_CALL),
            (l.trap_div0, TRAP_DIV_ZERO),
            (l.trap_int_ovf, TRAP_INT_OVERFLOW),
            (l.trap_unreach, TRAP_UNREACHABLE),
            (l.trap_alloc, TRAP_ALLOC_FAILED),
            (l.trap_unaligned, TRAP_UNALIGNED_ATOMIC),
        ];
        let active_stubs: Vec<(Label, u8)> = stubs
            .into_iter()
            .filter_map(|(o, c)| o.map(|lbl| (lbl, c)))
            .chain(l.extra_traps.iter().copied())
            .collect();
        for (idx, (lbl, code)) in active_stubs.iter().copied().enumerate() {
            l.asm.bind(lbl);
            l.asm.mov_ri32(SCRATCH_GP1, u32::from(code));
            if idx + 1 < active_stubs.len() || l.trap_interrupt.is_some() {
                l.asm.jmp(ep_trap);
            }
        }
        if let Some(int_lbl) = l.trap_interrupt {
            l.asm.bind(int_lbl);
            l.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(Gp::R15, super::OFF_STORE_INTERRUPT_WORD),
            );
            l.asm.mov_rm(false, SCRATCH_GP1, Mem::base(SCRATCH_GP1));
        }
        if let Some(prop) = l.trap_prop {
            l.asm.bind(prop);
        }
        l.asm.bind(ep_trap);
        l.emit_epilogue_body();
    }

    // Early pre-prologue stack trap returns directly without popping callee-saved regs.
    if let Some(early) = early_stack_trap {
        l.asm.bind(early);
        l.asm.mov_ri32(SCRATCH_GP1, u32::from(TRAP_CALL_STACK));
        l.asm.ret();
    }

    check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
    if let Some((plan, first_helper)) = outline {
        l.asm.finish_outlining(plan, first_helper)?;
    }
    if layout.is_store && layout.store_context_restore == super::StoreContextRestore::Shared {
        l.asm.share_trap_branches(&[
            l.trap_oob,
            l.trap_table_oob,
            l.trap_ci,
            l.trap_div0,
            l.trap_int_ovf,
            l.trap_unreach,
            l.trap_alloc,
            l.trap_unaligned,
            l.trap_prop,
            l.epilogue_trap,
        ]);
    }
    l.asm.finish_labels()?;
    check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
    Ok(l.asm)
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

/// Computes static non-nullable Wasm-GC SSA values and sound forward RPO cross-block
/// non-null facts (`bb_nonnull_in[bid]`) to eliminate redundant `test r, r; je trap`
/// checks across `br_on_null`, `br_on_non_null`, `ref.is_null`, and dominating dereferences.
fn compute_gc_nonnull_info(
    ir: &IrFunc,
    module: &X64Module,
    alloc: &AllocResult,
) -> (Vec<bool>, Vec<Vec<u32>>) {
    const MAX_TRACKED_NN: usize = 32;
    let n_vals = ir.val_tys.len();
    let n_blocks = ir.blocks.len();
    let mut global_nn = vec![false; n_vals];

    let is_nonnull_vt =
        |vt: wtime_types::ValType| matches!(vt, wtime_types::ValType::Ref(rt) if !rt.nullable);

    if let Some(fty) = module.func_type(ir.func_index) {
        for (&pv, &vt) in ir.params.iter().zip(&fty.params) {
            if is_nonnull_vt(vt) {
                global_nn[pv.0 as usize] = true;
            }
        }
    }

    for &bid in &alloc.block_order {
        let bb = &ir.blocks[bid as usize];
        for inst in &bb.insts {
            let Some(res) = inst.res else {
                match inst.op {
                    Op::Call { func, rets, .. } => {
                        if let Some(fty) = module.func_type(func as usize) {
                            for (&rv, &vt) in ir.pool_slice(rets).iter().zip(&fty.results) {
                                if is_nonnull_vt(vt) {
                                    global_nn[rv.0 as usize] = true;
                                }
                            }
                        }
                    }
                    Op::CallIndirect { ci_id, rets, .. } => {
                        if let Some(ci) = module.ci_sigs.get(ci_id as usize)
                            && let Some(fty) = module.module_types.get(ci.type_idx as usize)
                        {
                            for (&rv, &vt) in ir.pool_slice(rets).iter().zip(&fty.results) {
                                if is_nonnull_vt(vt) {
                                    global_nn[rv.0 as usize] = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
                continue;
            };
            let nn = match inst.op {
                Op::FuncRef(_)
                | Op::GcConstI31(_)
                | Op::ExternConstI31(_)
                | Op::RefI31(_)
                | Op::StructNew { .. }
                | Op::StructNewDefault(_)
                | Op::ArrayNew { .. }
                | Op::ArrayNewDefault { .. }
                | Op::ArrayNewFixed { .. }
                | Op::ArrayNewData { .. }
                | Op::ArrayNewElem { .. }
                | Op::RefCast {
                    nullable: false, ..
                } => true,
                // Late live-range splitting and select fusion preserve a proven
                // non-null reference when every possible source is non-null.
                Op::Copy(v)
                | Op::AnyConvertExtern(v)
                | Op::ExternConvertAny(v)
                | Op::RefCast {
                    val: v,
                    nullable: true,
                    ..
                } => global_nn[v.0 as usize],
                Op::Select { a, b, .. } | Op::CmpSelect { tv: a, fv: b, .. } => {
                    global_nn[a.0 as usize] && global_nn[b.0 as usize]
                }
                Op::StructGet { ty, field, .. } => {
                    matches!(
                        &module.gc_type(ty).composite,
                        GcCompositeInfo::Struct { fields, .. }
                            if fields.get(field as usize).is_some_and(|f| f.non_null)
                    )
                }
                Op::ArrayGet { ty, .. } => {
                    matches!(
                        module.gc_type(ty).composite,
                        GcCompositeInfo::Array {
                            elem_non_null: true,
                            ..
                        }
                    )
                }
                Op::GlobalGet(g) => module
                    .globals
                    .get(g as usize)
                    .is_some_and(|&(vt, _)| is_nonnull_vt(vt)),
                _ => false,
            };
            if nn {
                global_nn[res.0 as usize] = true;
            }
        }
        match bb.term {
            Term::CallCatch { func, ok_bb, .. } => {
                if let Some(fty) = module.func_type(func as usize) {
                    for (&pv, &vt) in ir.blocks[ok_bb.0 as usize].params.iter().zip(&fty.results) {
                        if is_nonnull_vt(vt) {
                            global_nn[pv.0 as usize] = true;
                        }
                    }
                }
            }
            Term::CallIndirectCatch { ci_id, ok_bb, .. } => {
                if let Some(ci) = module.ci_sigs.get(ci_id as usize)
                    && let Some(fty) = module.module_types.get(ci.type_idx as usize)
                {
                    for (&pv, &vt) in ir.blocks[ok_bb.0 as usize].params.iter().zip(&fty.results) {
                        if is_nonnull_vt(vt) {
                            global_nn[pv.0 as usize] = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut pred_count = vec![0u32; n_blocks];
    for &bid in &alloc.block_order {
        let bb = &ir.blocks[bid as usize];
        match bb.term {
            Term::Jump { target, .. } => pred_count[target.0 as usize] += 1,
            Term::BranchIf {
                then_bb, else_bb, ..
            }
            | Term::CmpBranch {
                then_bb, else_bb, ..
            } => {
                pred_count[then_bb.0 as usize] += 1;
                pred_count[else_bb.0 as usize] += 1;
            }
            Term::BrTable { table_idx, .. } => {
                let bt = &ir.br_tables[table_idx as usize];
                pred_count[bt.default.0.0 as usize] += 1;
                for &(tbb, _) in &bt.targets {
                    pred_count[tbb.0 as usize] += 1;
                }
            }
            Term::CallCatch {
                ok_bb, catch_bb, ..
            }
            | Term::CallIndirectCatch {
                ok_bb, catch_bb, ..
            } => {
                pred_count[ok_bb.0 as usize] += 1;
                pred_count[catch_bb.0 as usize] += 1;
            }
            Term::Return { .. }
            | Term::ReturnCall { .. }
            | Term::ReturnCallIndirect { .. }
            | Term::ThrowActive
            | Term::Unreachable => {}
        }
    }

    let is_nn = |set: &[u32], gnn: &[bool], v: Val| -> bool {
        let idx = v.0 as usize;
        gnn.get(idx).copied().unwrap_or(false) || set.binary_search(&v.0).is_ok()
    };
    let insert_nn = |set: &mut Vec<u32>, gnn: &[bool], v: Val| {
        if gnn.get(v.0 as usize).copied().unwrap_or(false) || set.len() >= MAX_TRACKED_NN {
            return;
        }
        if let Err(pos) = set.binary_search(&v.0) {
            set.insert(pos, v.0);
        }
    };

    let mut pred_seen = vec![0u32; n_blocks];
    let mut bb_in: Vec<Option<Vec<u32>>> = vec![None; n_blocks];
    let mut bb_entry_out = vec![Vec::new(); n_blocks];

    for &bid in &alloc.block_order {
        let mut cur = if pred_count[bid as usize] > 0
            && pred_seen[bid as usize] == pred_count[bid as usize]
        {
            bb_in[bid as usize].take().unwrap_or_default()
        } else {
            Vec::new()
        };
        bb_entry_out[bid as usize] = cur.clone();

        let bb = &ir.blocks[bid as usize];
        for inst in &bb.insts {
            match inst.op {
                Op::StructGet { obj, .. } | Op::StructSet { obj, .. } => {
                    insert_nn(&mut cur, &global_nn, obj);
                }
                Op::ArrayGet { arr, .. } | Op::ArraySet { arr, .. } | Op::ArrayLen(arr) => {
                    insert_nn(&mut cur, &global_nn, arr);
                }
                Op::I31GetS(v) | Op::I31GetU(v) => {
                    insert_nn(&mut cur, &global_nn, v);
                }
                Op::RefCast {
                    val,
                    nullable: false,
                    ..
                } => {
                    insert_nn(&mut cur, &global_nn, val);
                }
                Op::RefCast {
                    val,
                    nullable: true,
                    ..
                } => {
                    if is_nn(&cur, &global_nn, val)
                        && let Some(r) = inst.res
                    {
                        insert_nn(&mut cur, &global_nn, r);
                    }
                }
                _ => {}
            }
        }

        let mut contribute = |target: u32, args: ValRange, extra: Option<Val>, base: &[u32]| {
            pred_seen[target as usize] += 1;
            let mut edge_set = base.to_vec();
            if let Some(ev) = extra {
                insert_nn(&mut edge_set, &global_nn, ev);
            }
            if args.len > 0 {
                for (&param, &arg) in ir.blocks[target as usize]
                    .params
                    .iter()
                    .zip(ir.pool_slice(args))
                {
                    if is_nn(&edge_set, &global_nn, arg) {
                        insert_nn(&mut edge_set, &global_nn, param);
                    }
                }
            }
            match &mut bb_in[target as usize] {
                None => bb_in[target as usize] = Some(edge_set),
                Some(existing) => {
                    existing.retain(|v| edge_set.binary_search(v).is_ok());
                }
            }
        };

        match bb.term {
            Term::Jump { target, args } => contribute(target.0, args, None, &cur),
            Term::BranchIf {
                cond,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } => {
                let else_extra = bb.insts.last().and_then(|last| match last.op {
                    Op::I64Eqz(a) if last.res == Some(cond) => Some(a),
                    _ => None,
                });
                contribute(then_bb.0, then_args, None, &cur);
                contribute(else_bb.0, else_args, else_extra, &cur);
            }
            Term::CmpBranch {
                kind,
                a,
                then_bb,
                then_args,
                else_bb,
                else_args,
                ..
            } => {
                let (then_extra, else_extra) = match kind {
                    CmpBranchKind::I64Imm(CmpOp::Eq, 0) => (None, Some(a)),
                    CmpBranchKind::I64Imm(CmpOp::Ne, 0) => (Some(a), None),
                    _ => (None, None),
                };
                contribute(then_bb.0, then_args, then_extra, &cur);
                contribute(else_bb.0, else_args, else_extra, &cur);
            }
            Term::BrTable { table_idx, .. } => {
                let bt = &ir.br_tables[table_idx as usize];
                contribute(bt.default.0.0, bt.default.1, None, &cur);
                for &(tbb, targs) in &bt.targets {
                    contribute(tbb.0, targs, None, &cur);
                }
            }
            Term::CallCatch {
                ok_bb, catch_bb, ..
            }
            | Term::CallIndirectCatch {
                ok_bb, catch_bb, ..
            } => {
                contribute(ok_bb.0, ValRange::EMPTY, None, &cur);
                contribute(catch_bb.0, ValRange::EMPTY, None, &[]);
            }
            Term::Return { .. }
            | Term::ReturnCall { .. }
            | Term::ReturnCallIndirect { .. }
            | Term::ThrowActive
            | Term::Unreachable => {}
        }
    }

    (global_nn, bb_entry_out)
}

/// Returns the fixed 8-byte-aligned allocation size for a foldable fixed GC allocation op.
fn fixed_gc_alloc_bytes(op: Op, module: &X64Module) -> Option<u32> {
    match op {
        Op::StructNew { ty, .. } | Op::StructNewDefault(ty) => match module.gc_type(ty).composite {
            GcCompositeInfo::Struct { total_bytes, .. } => Some(total_bytes),
            _ => None,
        },
        Op::ArrayNewFixed { ty, elems } => match module.gc_type(ty).composite {
            GcCompositeInfo::Array { elem, .. } => {
                let sz = (8usize + (elems.len as usize) * (elem.byte_size() as usize) + 7) & !7;
                u32::try_from(sz).ok()
            }
            _ => None,
        },
        _ => None,
    }
}

fn constant_array_bytes(len: Loc, elem_size: u32) -> Option<u32> {
    let Loc::Remat(RematConst::I32(n)) = len else {
        return None;
    };
    let bytes = (n as u32).checked_mul(elem_size)?.checked_add(15)? & !7;
    (bytes <= 65536).then_some(bytes)
}

/// Count only unbatched fixed sites. SCC membership protects all loop body
/// blocks, including latches and conditionals without a loop-header marker.
fn non_loop_alloc_blocks(
    ir: &IrFunc,
    module: &X64Module,
    alloc: &AllocResult,
    batches: &[Vec<GcAllocBatchAction>],
) -> Vec<bool> {
    let mut counts = vec![0usize; ir.blocks.len()];
    for sp in &alloc.safepoints {
        let bb = sp.block_id as usize;
        let i = sp.inst_idx as usize;
        let Some(inst) = ir.blocks[bb].insts.get(i) else {
            continue;
        };
        if batches[bb]
            .get(i)
            .is_some_and(|&a| a != GcAllocBatchAction::Normal)
        {
            continue;
        }
        let fixed = match inst.op {
            Op::AnyConvertExtern(_) => true,
            Op::ArrayNew { ty, len, .. }
            | Op::ArrayNewDefault { ty, len }
            | Op::ArrayNewData { ty, len, .. }
            | Op::ArrayNewElem { ty, len, .. } => {
                matches!(module.gc_type(ty).composite, GcCompositeInfo::Array { elem, .. }
                    if constant_array_bytes(alloc.locs[len.0 as usize], elem.byte_size()).is_some())
            }
            op => fixed_gc_alloc_bytes(op, module).is_some(),
        };
        counts[bb] += usize::from(fixed);
    }
    if counts.iter().sum::<usize>() < MIN_NON_LOOP_FIXED_SITES {
        return Vec::new();
    }
    let edges: Vec<_> = ir
        .blocks
        .iter()
        .map(|bb| {
            let mut succ = Vec::new();
            bb.term
                .for_each_succ(&ir.br_tables, |s| succ.push(s.0 as usize));
            succ
        })
        .collect();
    let Some((cyclic, _)) = super::opt::try_call_graph_sccs_from_edges(&edges) else {
        return Vec::new();
    };
    if counts
        .iter()
        .zip(&cyclic)
        .filter(|(_, c)| !**c)
        .map(|(n, _)| n)
        .sum::<usize>()
        < MIN_NON_LOOP_FIXED_SITES
    {
        return Vec::new();
    }
    cyclic.into_iter().map(|c| !c).collect()
}

/// Precomputes bump-pointer allocation folding batches within one basic block: consecutive
/// fixed GC allocations separated only by pure (trap-free, side-effect-free) instructions and
/// totaling `<= 1024` bytes share a single `alloc_ptr + total <= alloc_limit` check, cold stub,
/// and bump-pointer store. Subsequent objects in the batch derive their pointers via a single
/// `lea [anchor_reg + delta]` from an earlier live in-register object in the batch (zero memory
/// traffic), or fall back to `gc_alloc_ptr - tail_offset` (zero stores).
fn compute_gc_alloc_batches(
    bb: &super::ir::Block,
    bid: u32,
    ir: &IrFunc,
    module: &X64Module,
    alloc: &AllocResult,
) -> Vec<GcAllocBatchAction> {
    const MAX_FOLDED_ALLOC_BYTES: u32 = 1024;
    let n = bb.insts.len();
    if n < 2 {
        return Vec::new();
    }
    let val_used_from = |target: Val, from_idx: usize| -> bool {
        let mut used = false;
        for inst in &bb.insts[from_idx..] {
            inst.op.for_each_use(&ir.val_pool, |u| {
                if u == target {
                    used = true;
                }
            });
            if used {
                return true;
            }
        }
        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |u| {
            if u == target {
                used = true;
            }
        });
        used
    };
    let mut actions: Vec<GcAllocBatchAction> = Vec::new();
    let mut i = 0usize;
    while i < n {
        let Some(first_sz) = fixed_gc_alloc_bytes(bb.insts[i].op, module) else {
            i += 1;
            continue;
        };
        if first_sz == 0 || first_sz > MAX_FOLDED_ALLOC_BYTES {
            i += 1;
            continue;
        }
        let mut total = first_sz;
        let mut batch: Vec<(usize, u32)> = vec![(i, 0)];
        let mut j = i + 1;
        while j < n {
            if let Some(sz) = fixed_gc_alloc_bytes(bb.insts[j].op, module) {
                if sz > 0 && total.saturating_add(sz) <= MAX_FOLDED_ALLOC_BYTES {
                    batch.push((j, total));
                    total += sz;
                    j += 1;
                    continue;
                }
                break;
            }
            if bb.insts[j].op.has_side_effect() || matches!(bb.insts[j].op, Op::MemByteSum { .. }) {
                break;
            }
            j += 1;
        }
        if batch.len() >= 2 {
            if actions.is_empty() {
                actions.resize(n, GcAllocBatchAction::Normal);
            }
            actions[i] = GcAllocBatchAction::ReserveAndAlloc(total);
            let last_idx = batch.last().unwrap().0;
            for m in 1..batch.len() {
                let (idx_m, off_m) = batch[m];
                let tail_offset = total - off_m;
                let sp_m = alloc.safepoint_for(bid, idx_m as u32);
                let mut anchor: Option<(Gp, u32)> = None;
                if let Some(sp) = sp_m {
                    for &(idx_p, off_p) in batch[..m].iter().rev() {
                        let Some(anchor_val) = bb.insts[idx_p].res else {
                            continue;
                        };
                        let Loc::Gp(anchor_reg) = alloc.locs[anchor_val.0 as usize] else {
                            continue;
                        };
                        if !sp.gc_regs.contains(&anchor_reg) {
                            continue;
                        }
                        if !val_used_from(anchor_val, idx_m) {
                            continue;
                        }
                        let clobbered = bb.insts[idx_p + 1..idx_m].iter().any(|mid| {
                            mid.res.is_some_and(|rv| {
                                matches!(alloc.locs[rv.0 as usize], Loc::Gp(g) if g == anchor_reg)
                            })
                        });
                        if !clobbered {
                            anchor = Some((anchor_reg, off_m - off_p));
                            break;
                        }
                    }
                }
                actions[idx_m] = GcAllocBatchAction::PreReserved {
                    tail_offset,
                    anchor,
                };
            }
            i = last_idx + 1;
        } else {
            i += 1;
        }
    }
    actions
}

/// Picks an unused caller-saved GP register (`R9` or `R8`) to hold `[R15 + OFF_STORE_INTERRUPT_WORD]`
/// across all loop headers in a call/helper/safepoint-free `StoreCdylib` function, reducing each
/// loop cancellation poll from two dependent memory loads to a single `cmp dword ptr [reg], 0`.
fn pick_hoisted_interrupt_ptr_reg(
    ir: &IrFunc,
    layout: &CtxLayout,
    alloc: &AllocResult,
    retained_entry_args: Option<&[Option<Val>; CALL_GP_ARGS.len()]>,
) -> Option<Gp> {
    if !layout.is_store
        || !alloc.safepoints.is_empty()
        || !ir
            .blocks
            .iter()
            .enumerate()
            .any(|(bi, bb)| bb.is_loop_header && !is_small_bounded_leaf_loop(ir, bi as u32))
    {
        return None;
    }
    let has_clobbering_call_or_helper = ir.blocks.iter().any(|bb| {
        matches!(
            bb.term,
            Term::CallCatch { .. } | Term::CallIndirectCatch { .. }
        ) || bb.insts.iter().any(|inst| {
            matches!(
                inst.op,
                Op::Call { .. }
                    | Op::CallIndirect { .. }
                    | Op::Trunc { .. }
                    | Op::MemGrow(_)
                    | Op::MemGrowIdx { .. }
                    | Op::MemCopy { .. }
                    | Op::MemCopyIdx { .. }
                    | Op::MemFill { .. }
                    | Op::MemFillIdx { .. }
                    | Op::MemInit { .. }
                    | Op::MemCopyConst { .. }
                    | Op::MemFillConst { .. }
                    | Op::MemByteSum { .. }
                    | Op::MemByteBlur3Div { .. }
                    | Op::F64AxpyLoop { .. }
                    | Op::VecElemLoop { .. }
                    | Op::VecReduceLoop { .. }
                    | Op::SlpWideChain { .. }
                    | Op::SimdOuterLoop { .. }
                    | Op::TableGrow { .. }
                    | Op::TableFill { .. }
                    | Op::TableCopy { .. }
                    | Op::TableInit { .. }
                    | Op::StructNew { .. }
                    | Op::StructNewDefault(_)
                    | Op::ArrayNewFixed { .. }
                    | Op::ArrayNew { .. }
                    | Op::ArrayNewDefault { .. }
                    | Op::ArrayNewData { .. }
                    | Op::ArrayNewElem { .. }
                    | Op::ArrayFill { .. }
                    | Op::ArrayCopy { .. }
                    | Op::ArrayInitData { .. }
                    | Op::ArrayInitElem { .. }
                    | Op::AnyConvertExtern(_)
                    | Op::ExnAlloc { .. }
                    | Op::AtomicWait { .. }
                    | Op::AtomicNotify { .. }
                    | Op::PgoFuncEnter(_)
                    | Op::PgoRecordCi { .. }
            )
        })
    });
    if has_clobbering_call_or_helper {
        return None;
    }
    let mut used_mask = 0u16;
    for loc in &alloc.locs {
        match *loc {
            Loc::Gp(g) => used_mask |= 1 << g.id(),
            Loc::RematAddr { base_reg, .. } => used_mask |= 1 << base_reg.id(),
            _ => {}
        }
    }
    if let Some(retained) = retained_entry_args {
        for (i, slot) in retained.iter().enumerate() {
            if slot.is_some() {
                used_mask |= 1 << CALL_GP_ARGS[i].id();
            }
        }
    }
    [Gp::R9, Gp::R8]
        .into_iter()
        .find(|&cand| (used_mask & (1 << cand.id())) == 0)
}

/// Returns `true` iff loop header `bid` is a provably terminating, call/atomic-free 1-block or
/// 2-block counted leaf loop whose exact worst-case trip count is `<= 256` (so per-iteration
/// cancellation polling can be elided without weakening hang preemption).
fn is_small_bounded_leaf_loop(ir: &IrFunc, bid: u32) -> bool {
    const MAX_ELIDED_TRIPS: i64 = 256;
    let hdr = &ir.blocks[bid as usize];
    if !hdr.is_loop_header || hdr.params.is_empty() {
        return false;
    }
    let has_blocking_op = |bb: &super::ir::Block| {
        bb.insts.iter().any(|inst| {
            matches!(
                inst.op,
                Op::Call { .. } | Op::CallIndirect { .. } | Op::AtomicWait { .. }
            )
        })
    };
    if has_blocking_op(hdr) {
        return false;
    }
    let Term::CmpBranch {
        kind,
        a,
        b,
        then_bb,
        then_args,
        else_bb,
        else_args,
    } = hdr.term
    else {
        return false;
    };

    // Identify either a 1-block self-loop (`hdr -> hdr`) or a 2-block top-tested loop
    // (`hdr -> body -> hdr` with `body` exclusively entered from `hdr`).
    let (body_bid, latch_args, cmp_on_then) = if then_bb.0 == bid && else_bb.0 != bid {
        (bid, then_args, true)
    } else if else_bb.0 == bid && then_bb.0 != bid {
        (bid, else_args, false)
    } else if then_bb.0 != bid && else_bb.0 != bid {
        let try_two_block = |cand_body: u32, on_then: bool| -> Option<(u32, ValRange, bool)> {
            let bbb = &ir.blocks[cand_body as usize];
            if bbb.is_loop_header || !bbb.params.is_empty() || has_blocking_op(bbb) {
                return None;
            }
            if let Term::Jump { target, args } = bbb.term
                && target.0 == bid
            {
                // Ensure `cand_body` has no other predecessors besides `hdr`.
                let mut preds = 0usize;
                for ob in &ir.blocks {
                    ob.term.for_each_succ(&ir.br_tables, |s| {
                        if s.0 == cand_body {
                            preds += 1;
                        }
                    });
                }
                if preds == 1 {
                    return Some((cand_body, args, on_then));
                }
            }
            None
        };
        if let Some(found) = try_two_block(then_bb.0, true) {
            found
        } else if let Some(found) = try_two_block(else_bb.0, false) {
            found
        } else {
            return false;
        }
    } else {
        return false;
    };

    // Collect constant i32 defs across the function and check external predecessors of `hdr`.
    let mut const_i32: HashMap<Val, i32> = HashMap::new();
    for bb in &ir.blocks {
        for inst in &bb.insts {
            if let (Some(r), Op::ConstI32(c)) = (inst.res, inst.op) {
                const_i32.insert(r, c);
            }
        }
    }

    // Extract normalized `(cmp_val, backedge_cmp_op, lim)` for the condition that stays in the loop.
    let (cmp_val, raw_op, lim) = match kind {
        CmpBranchKind::I32Imm(op, imm) => (a, op, imm),
        CmpBranchKind::I32(op) => {
            if let Some(&c) = const_i32.get(&b) {
                (a, op, c)
            } else if let Some(&c) = const_i32.get(&a) {
                let swapped = match op {
                    CmpOp::Eq => CmpOp::Eq,
                    CmpOp::Ne => CmpOp::Ne,
                    CmpOp::LtS => CmpOp::GtS,
                    CmpOp::LeS => CmpOp::GeS,
                    CmpOp::GtS => CmpOp::LtS,
                    CmpOp::GeS => CmpOp::LeS,
                    CmpOp::LtU => CmpOp::GtU,
                    CmpOp::LeU => CmpOp::GeU,
                    CmpOp::GtU => CmpOp::LtU,
                    CmpOp::GeU => CmpOp::LeU,
                };
                (b, swapped, c)
            } else {
                return false;
            }
        }
        _ => return false,
    };
    let stay_op = if cmp_on_then {
        raw_op
    } else {
        match raw_op {
            CmpOp::Eq => CmpOp::Ne,
            CmpOp::Ne => CmpOp::Eq,
            CmpOp::LtS => CmpOp::GeS,
            CmpOp::LeS => CmpOp::GtS,
            CmpOp::GtS => CmpOp::LeS,
            CmpOp::GeS => CmpOp::LtS,
            CmpOp::LtU => CmpOp::GeU,
            CmpOp::LeU => CmpOp::GtU,
            CmpOp::GtU => CmpOp::LeU,
            CmpOp::GeU => CmpOp::LtU,
        }
    };

    // Match inductive step `iv_next = iv + step` (including same-sign chains produced by
    // loop unrolling, e.g. `(((iv + 1) + 1) + 1) + 1`) on the latch block.
    let latch_slice = ir.pool_slice(latch_args);
    if latch_slice.len() != hdr.params.len() {
        return false;
    }
    let body_bb = &ir.blocks[body_bid as usize];
    let mut found_iv: Option<(usize, i32, u32, bool)> = None;
    for (pi, (&iv, &iv_next)) in hdr.params.iter().zip(latch_slice.iter()).enumerate() {
        if ir.val_tys[iv.0 as usize] != Ty::I32 {
            continue;
        }
        let mut cur = iv_next;
        let mut total_step: i32 = 0;
        let mut chain_len: u32 = 0;
        let mut step_sign: i32 = 0;
        let mut matched = false;
        for _ in 0..16 {
            let Some((prev, imm)) = body_bb.insts.iter().find_map(|inst| {
                if inst.res == Some(cur)
                    && let Op::I32BinImm(IntBinOp::Add, lhs, imm) = inst.op
                    && imm != 0
                {
                    Some((lhs, imm))
                } else {
                    None
                }
            }) else {
                break;
            };
            let sgn = imm.signum();
            if step_sign == 0 {
                step_sign = sgn;
            } else if step_sign != sgn {
                break;
            }
            let Some(next_total) = total_step.checked_add(imm) else {
                break;
            };
            if next_total.unsigned_abs() > 64 {
                break;
            }
            total_step = next_total;
            chain_len += 1;
            if prev == iv {
                matched = true;
                break;
            }
            cur = prev;
        }
        if !matched || total_step == 0 {
            continue;
        }
        if cmp_val == iv {
            found_iv = Some((pi, total_step, chain_len, false));
            break;
        }
        if cmp_val == iv_next && body_bid == bid {
            found_iv = Some((pi, total_step, chain_len, true));
            break;
        }
    }
    let Some((iv_param_idx, step, chain_len, cmp_is_post_step)) = found_iv else {
        return false;
    };

    // Gather min/max constant initial value of `hdr.params[iv_param_idx]` across ALL external edges
    // into `hdr`, rejecting any non-constant or `BrTable` predecessor.
    let mut ext_min = i32::MAX;
    let mut ext_max = i32::MIN;
    let mut saw_ext = false;
    for (obi, ob) in ir.blocks.iter().enumerate() {
        if obi as u32 == body_bid {
            continue;
        }
        let mut check_edge = |target: super::ir::BlockId, args: ValRange| -> bool {
            if target.0 != bid {
                return true;
            }
            let s = ir.pool_slice(args);
            let Some(&arg_v) = s.get(iv_param_idx) else {
                return false;
            };
            let Some(&c) = const_i32.get(&arg_v) else {
                return false;
            };
            ext_min = ext_min.min(c);
            ext_max = ext_max.max(c);
            saw_ext = true;
            true
        };
        match ob.term {
            Term::Jump { target, args } => {
                if !check_edge(target, args) {
                    return false;
                }
            }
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
                if !check_edge(then_bb, then_args) || !check_edge(else_bb, else_args) {
                    return false;
                }
            }
            Term::BrTable { table_idx, .. } => {
                let bt = &ir.br_tables[table_idx as usize];
                if bt.default.0.0 == bid || bt.targets.iter().any(|&(t, _)| t.0 == bid) {
                    return false;
                }
            }
            Term::CallCatch {
                ok_bb, catch_bb, ..
            }
            | Term::CallIndirectCatch {
                ok_bb, catch_bb, ..
            } => {
                if ok_bb.0 == bid || catch_bb.0 == bid {
                    return false;
                }
            }
            Term::Return { .. }
            | Term::ReturnCall { .. }
            | Term::ReturnCallIndirect { .. }
            | Term::ThrowActive
            | Term::Unreachable => {}
        }
    }
    if !saw_ext {
        return false;
    }

    // Compute exact worst-case trip count in `i64` with strict no-wraparound guards.
    let s = i64::from(step);
    let min0 = i64::from(ext_min) + if cmp_is_post_step { s } else { 0 };
    let max0 = i64::from(ext_max) + if cmp_is_post_step { s } else { 0 };
    if min0 < i64::from(i32::MIN) || max0 > i64::from(i32::MAX) {
        return false;
    }
    let lim_s = i64::from(lim);
    let max_trips: Option<i64> = if s > 0 {
        match stay_op {
            CmpOp::LtS | CmpOp::LeS => {
                let excl = if stay_op == CmpOp::LeS {
                    lim_s + 1
                } else {
                    lim_s
                };
                if min0 >= excl {
                    Some(0)
                } else {
                    let trips = (excl - min0 + s - 1) / s;
                    let end_hi = max0.saturating_add(trips.saturating_mul(s));
                    if end_hi <= i64::from(i32::MAX) {
                        Some(trips)
                    } else {
                        None
                    }
                }
            }
            CmpOp::LtU | CmpOp::LeU if min0 >= 0 && lim_s >= 0 => {
                let excl = if stay_op == CmpOp::LeU {
                    lim_s + 1
                } else {
                    lim_s
                };
                if min0 >= excl {
                    Some(0)
                } else {
                    let trips = (excl - min0 + s - 1) / s;
                    let end_hi = max0.saturating_add(trips.saturating_mul(s));
                    if end_hi <= i64::from(i32::MAX) {
                        Some(trips)
                    } else {
                        None
                    }
                }
            }
            CmpOp::Ne if ext_min == ext_max && lim_s >= min0 && (lim_s - min0) % s == 0 => {
                let trips = (lim_s - min0) / s;
                if min0 + trips * s <= i64::from(i32::MAX) {
                    Some(trips)
                } else {
                    None
                }
            }
            _ => None,
        }
    } else {
        let dec = -s;
        match stay_op {
            CmpOp::GtS | CmpOp::GeS => {
                let excl = if stay_op == CmpOp::GeS {
                    lim_s - 1
                } else {
                    lim_s
                };
                if max0 <= excl {
                    Some(0)
                } else {
                    let trips = (max0 - excl + dec - 1) / dec;
                    let end_lo = min0.saturating_sub(trips.saturating_mul(dec));
                    if end_lo >= i64::from(i32::MIN) {
                        Some(trips)
                    } else {
                        None
                    }
                }
            }
            CmpOp::Ne if ext_min == ext_max && lim_s <= max0 && (max0 - lim_s) % dec == 0 => {
                let trips = (max0 - lim_s) / dec;
                if max0 - trips * dec >= i64::from(i32::MIN) {
                    Some(trips)
                } else {
                    None
                }
            }
            _ => None,
        }
    };
    max_trips.is_some_and(|t| {
        t.saturating_add(i64::from(cmp_is_post_step))
            .saturating_mul(i64::from(chain_len))
            <= MAX_ELIDED_TRIPS
    })
}
