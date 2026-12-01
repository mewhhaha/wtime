//! Register and spill-slot access, rematerialization, and parallel moves.

use super::{Lower, SCRATCH_FP1, SCRATCH_FP2, SCRATCH_GP1, SCRATCH_GP2, SpillRegCache};
use crate::x64::asm::{Asm, Gp, Mem, RelocTarget, Xmm};
use crate::x64::ir::{CmpBranchKind, IntBinOp, LoadKind, Op, Ty, Val};
use crate::x64::regalloc::{Loc, RematConst};
use std::collections::HashMap;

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
pub(super) fn emit_single_move(asm: &mut Asm, dst: MoveLoc, src: MoveLoc, ty: Ty) {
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

pub(super) fn emit_fp_load(asm: &mut Asm, dst: Xmm, mem: Mem, ty: Ty) {
    match ty {
        Ty::F32 => asm.movss_xm(dst, mem),
        Ty::F64 => asm.movsd_xm(dst, mem),
        Ty::V128 => asm.movdqu_xm(dst, mem),
        _ => unreachable!(),
    }
}

pub(super) fn emit_fp_store(asm: &mut Asm, mem: Mem, src: Xmm, ty: Ty) {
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

impl<'a> Lower<'a> {
    #[inline]
    pub(super) fn loc(&self, v: Val) -> Loc {
        self.alloc.locs[v.0 as usize]
    }

    #[inline]
    pub(super) fn ty(&self, v: Val) -> Ty {
        self.ir.val_tys[v.0 as usize]
    }

    pub(super) fn gp_read(&mut self, v: Val, scratch: Gp) -> Gp {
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
    pub(super) fn gp_read_preserve_flags(&mut self, v: Val, scratch: Gp) -> Gp {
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

    pub(super) fn fp_read(&mut self, v: Val, scratch: Xmm) -> Xmm {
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

    pub(super) fn gp_write_reg(&self, v: Val) -> Gp {
        match self.loc(v) {
            Loc::Gp(g) => g,
            Loc::Spill(_) => SCRATCH_GP1,
            Loc::Xmm(_) | Loc::Remat(_) | Loc::RematAddr { .. } => unreachable!(),
        }
    }

    pub(super) fn gp_commit(&mut self, v: Val, reg: Gp) {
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
    pub(super) fn op_preserves_scratch_gp(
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

    pub(super) fn fp_read_low16(&mut self, v: Val, scratch: Xmm) -> Xmm {
        let r = self.fp_read(v, scratch);
        if r.id() >= 16 {
            self.asm.movaps_rr(scratch, r);
            scratch
        } else {
            r
        }
    }

    pub(super) fn fp_write_low16(&self, v: Val) -> Xmm {
        match self.loc(v) {
            Loc::Xmm(x) if x.id() < 16 => x,
            Loc::Xmm(_) | Loc::Spill(_) => SCRATCH_FP1,
            Loc::Gp(_) | Loc::Remat(_) | Loc::RematAddr { .. } => unreachable!(),
        }
    }

    pub(super) fn fp_write_reg(&self, v: Val) -> Xmm {
        match self.loc(v) {
            Loc::Xmm(x) => x,
            Loc::Spill(_) => SCRATCH_FP1,
            Loc::Gp(_) | Loc::Remat(_) | Loc::RematAddr { .. } => unreachable!(),
        }
    }

    pub(super) fn fp_commit(&mut self, v: Val, reg: Xmm) {
        let ty = self.ty(v);
        match self.loc(v) {
            Loc::Xmm(d) => self.asm.movaps_rr(d, reg),
            Loc::Spill(off) => emit_fp_store(&mut self.asm, Mem::base_disp(Gp::Rsp, off), reg, ty),
            Loc::Gp(_) | Loc::Remat(_) | Loc::RematAddr { .. } => unreachable!(),
        }
    }
}
