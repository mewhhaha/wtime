use super::super::{
    Block, BlockId, CmpOp, Inst, IntBinOp, IrFunc, Op, Res, Term, Ty, Val, ValRange,
};
use crate::x64::module::X64FunctionLimits;

#[derive(Clone, Copy)]
pub(super) enum KnownConst {
    I32(i32),
    I64(i64),
}

pub(super) struct Builder {
    pub(super) ir: IrFunc,
    pub(super) cur_bb: BlockId,
    pub(super) consts: Vec<Option<KnownConst>>,
    pub(super) const_fold: bool,
    pub(super) fn_limits: X64FunctionLimits,
}

impl Builder {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        func_index: usize,
        memory64: bool,
        uses_gc: bool,
        result_tys: Vec<Ty>,
        needs_stack_check: bool,
        const_fold: bool,
        wasm_insns_hint: usize,
        est_blocks_hint: usize,
        fn_limits: X64FunctionLimits,
    ) -> Self {
        let est_vals = wasm_insns_hint.clamp(16, 16_384);
        let mut blocks = Vec::with_capacity(est_blocks_hint.clamp(1, 4096));
        blocks.push(Block::new(false));
        let mut ir = IrFunc {
            func_index,
            memory64,
            context_switching_funcs: None,
            uses_gc,
            params: Vec::new(),
            result_tys,
            val_tys: Vec::with_capacity(est_vals),
            val_ref_kinds: if uses_gc {
                Vec::with_capacity(est_vals)
            } else {
                Vec::new()
            },
            blocks,
            val_pool: Vec::with_capacity(est_vals / 2),
            v128_consts: Vec::new(),
            br_tables: Vec::new(),
            cont_handlers: Vec::new(),
            wide_chains: Vec::new(),
            outer_simd_loops: Vec::new(),
            needs_stack_check,
            elided_callee_stack_bytes: 0,
            early_pruned: 0,
        };
        ir.blocks[0].preds = 1;
        Self {
            ir,
            cur_bb: BlockId(0),
            consts: Vec::with_capacity(est_vals),
            const_fold,
            fn_limits,
        }
    }

    pub(super) fn new_block(&mut self, is_loop_header: bool) -> Res<BlockId> {
        let max_blocks = self.fn_limits.max_blocks_per_fn;
        if self.ir.blocks.len() >= max_blocks {
            return Err(format!(
                "x64: function {} basic blocks exceed cap {max_blocks}",
                self.ir.func_index
            ));
        }
        let id = BlockId(self.ir.blocks.len() as u32);
        self.ir.blocks.push(Block::new(is_loop_header));
        Ok(id)
    }

    pub(super) fn push_pool(&mut self, vals: &[Val]) -> Res<ValRange> {
        self.ir
            .push_pool_with_cap(vals, self.fn_limits.max_val_pool_per_fn)
    }

    pub(super) fn add_block_param(&mut self, bb: BlockId, ty: Ty) -> Val {
        let v = self.ir.push_val(ty);
        self.consts.push(None);
        self.ir.blocks[bb.0 as usize].params.push(v);
        v
    }

    pub(super) fn emit(&mut self, ty: Ty, op: Op) -> Val {
        let k = match op {
            Op::ConstI32(c) => Some(KnownConst::I32(c)),
            Op::ConstI64(c) => Some(KnownConst::I64(c)),
            _ => None,
        };
        let v = self.ir.push_val(ty);
        self.consts.push(k);
        self.ir.blocks[self.cur_bb.0 as usize]
            .insts
            .push(Inst { res: Some(v), op });
        v
    }

    pub(super) fn emit_void(&mut self, op: Op) {
        self.ir.blocks[self.cur_bb.0 as usize]
            .insts
            .push(Inst { res: None, op });
    }

    pub(super) fn const_i32(&mut self, c: i32) -> Val {
        self.emit(Ty::I32, Op::ConstI32(c))
    }

    pub(super) fn const_i64(&mut self, c: i64) -> Val {
        self.emit(Ty::I64, Op::ConstI64(c))
    }

    pub(super) fn const_zero(&mut self, ty: Ty) -> Val {
        match ty {
            Ty::I32 => self.emit(Ty::I32, Op::ConstI32(0)),
            Ty::I64 => self.emit(Ty::I64, Op::ConstI64(0)),
            Ty::F32 => self.emit(Ty::F32, Op::ConstF32(0)),
            Ty::F64 => self.emit(Ty::F64, Op::ConstF64(0)),
            Ty::V128 => {
                let idx = self.ir.v128_consts.len() as u32;
                self.ir.v128_consts.push([0u8; 16]);
                self.emit(Ty::V128, Op::ConstV128(idx))
            }
        }
    }

    #[inline]
    pub(super) fn as_i32(&self, v: Val) -> Option<i32> {
        if !self.const_fold {
            return None;
        }
        match self.consts.get(v.0 as usize).copied().flatten() {
            Some(KnownConst::I32(c)) => Some(c),
            _ => None,
        }
    }

    #[inline]
    pub(super) fn as_i64(&self, v: Val) -> Option<i64> {
        if !self.const_fold {
            return None;
        }
        match self.consts.get(v.0 as usize).copied().flatten() {
            Some(KnownConst::I64(c)) => Some(c),
            _ => None,
        }
    }

    pub(super) fn emit_i32_bin(&mut self, mut op: IntBinOp, mut a: Val, mut b: Val) -> Val {
        // Canonicalize commutative constants to RHS.
        if matches!(
            op,
            IntBinOp::Add | IntBinOp::Mul | IntBinOp::And | IntBinOp::Or | IntBinOp::Xor
        ) && self.as_i32(a).is_some()
            && self.as_i32(b).is_none()
        {
            std::mem::swap(&mut a, &mut b);
        }
        // Full constant folding (except trapping div/rem).
        if let (Some(ca), Some(cb)) = (self.as_i32(a), self.as_i32(b)) {
            let folded = match op {
                IntBinOp::Add => Some(ca.wrapping_add(cb)),
                IntBinOp::Sub => Some(ca.wrapping_sub(cb)),
                IntBinOp::Mul => Some(ca.wrapping_mul(cb)),
                IntBinOp::DivS if cb != 0 && !(ca == i32::MIN && cb == -1) => {
                    Some(ca.wrapping_div(cb))
                }
                IntBinOp::DivU if cb != 0 => Some(((ca as u32) / (cb as u32)) as i32),
                IntBinOp::RemS if cb != 0 => Some(if ca == i32::MIN && cb == -1 {
                    0
                } else {
                    ca.wrapping_rem(cb)
                }),
                IntBinOp::RemU if cb != 0 => Some(((ca as u32) % (cb as u32)) as i32),
                IntBinOp::And => Some(ca & cb),
                IntBinOp::Or => Some(ca | cb),
                IntBinOp::Xor => Some(ca ^ cb),
                IntBinOp::Shl => Some(ca.wrapping_shl(cb as u32)),
                IntBinOp::ShrS => Some(ca.wrapping_shr(cb as u32)),
                IntBinOp::ShrU => Some(((ca as u32).wrapping_shr(cb as u32)) as i32),
                IntBinOp::Rotl => Some((ca as u32).rotate_left((cb as u32) & 31) as i32),
                IntBinOp::Rotr => Some((ca as u32).rotate_right((cb as u32) & 31) as i32),
                _ => None,
            };
            if let Some(v) = folded {
                return self.const_i32(v);
            }
        }
        if self.const_fold && a == b {
            match op {
                IntBinOp::Sub | IntBinOp::Xor => return self.const_i32(0),
                IntBinOp::And | IntBinOp::Or => return a,
                _ => {}
            }
        }
        if let Some(cb) = self.as_i32(b) {
            match op {
                IntBinOp::Add | IntBinOp::Sub | IntBinOp::Or | IntBinOp::Xor if cb == 0 => {
                    return a;
                }
                IntBinOp::And if cb == -1 => return a,
                IntBinOp::And | IntBinOp::Mul if cb == 0 => return self.const_i32(0),
                IntBinOp::Mul if cb == 1 => return a,
                IntBinOp::Mul if (cb as u32).is_power_of_two() => {
                    let sh = (cb as u32).trailing_zeros() as i32;
                    return self.emit(Ty::I32, Op::I32BinImm(IntBinOp::Shl, a, sh));
                }
                IntBinOp::DivS if cb == 1 => return a,
                IntBinOp::RemS if cb == 1 || cb == -1 => return self.const_i32(0),
                IntBinOp::DivU if cb == 1 => return a,
                IntBinOp::RemU if cb == 1 => return self.const_i32(0),
                IntBinOp::DivU if (cb as u32).is_power_of_two() => {
                    let sh = (cb as u32).trailing_zeros() as i32;
                    return self.emit(Ty::I32, Op::I32BinImm(IntBinOp::ShrU, a, sh));
                }
                IntBinOp::RemU if (cb as u32).is_power_of_two() => {
                    return self.emit(
                        Ty::I32,
                        Op::I32BinImm(IntBinOp::And, a, ((cb as u32) - 1) as i32),
                    );
                }
                IntBinOp::DivU | IntBinOp::RemU if cb != 0 => {
                    return self.emit(Ty::I32, Op::I32BinImm(op, a, cb));
                }
                IntBinOp::DivS | IntBinOp::RemS if cb != 0 && cb != -1 => {
                    return self.emit(Ty::I32, Op::I32BinImm(op, a, cb));
                }
                IntBinOp::Shl
                | IntBinOp::ShrS
                | IntBinOp::ShrU
                | IntBinOp::Rotl
                | IntBinOp::Rotr => {
                    let sh = (cb as u32) & 31;
                    if sh == 0 {
                        return a;
                    }
                    return self.emit(Ty::I32, Op::I32BinImm(op, a, sh as i32));
                }
                IntBinOp::Add
                | IntBinOp::Sub
                | IntBinOp::Mul
                | IntBinOp::And
                | IntBinOp::Or
                | IntBinOp::Xor => {
                    return self.emit(Ty::I32, Op::I32BinImm(op, a, cb));
                }
                _ => {}
            }
        }
        let _ = &mut op;
        self.emit(Ty::I32, Op::I32Bin(op, a, b))
    }

    pub(super) fn emit_i64_bin(&mut self, op: IntBinOp, mut a: Val, mut b: Val) -> Val {
        if matches!(
            op,
            IntBinOp::Add
                | IntBinOp::Mul
                | IntBinOp::MulHiS
                | IntBinOp::MulHiU
                | IntBinOp::And
                | IntBinOp::Or
                | IntBinOp::Xor
        ) && self.as_i64(a).is_some()
            && self.as_i64(b).is_none()
        {
            std::mem::swap(&mut a, &mut b);
        }
        if let (Some(ca), Some(cb)) = (self.as_i64(a), self.as_i64(b)) {
            let folded = match op {
                IntBinOp::Add => Some(ca.wrapping_add(cb)),
                IntBinOp::Sub => Some(ca.wrapping_sub(cb)),
                IntBinOp::Mul => Some(ca.wrapping_mul(cb)),
                IntBinOp::MulHiS => Some(((i128::from(ca) * i128::from(cb)) >> 64) as i64),
                IntBinOp::MulHiU => {
                    Some(((u128::from(ca as u64) * u128::from(cb as u64)) >> 64) as i64)
                }
                IntBinOp::DivS if cb != 0 && !(ca == i64::MIN && cb == -1) => {
                    Some(ca.wrapping_div(cb))
                }
                IntBinOp::DivU if cb != 0 => Some(((ca as u64) / (cb as u64)) as i64),
                IntBinOp::RemS if cb != 0 => Some(if ca == i64::MIN && cb == -1 {
                    0
                } else {
                    ca.wrapping_rem(cb)
                }),
                IntBinOp::RemU if cb != 0 => Some(((ca as u64) % (cb as u64)) as i64),
                IntBinOp::And => Some(ca & cb),
                IntBinOp::Or => Some(ca | cb),
                IntBinOp::Xor => Some(ca ^ cb),
                IntBinOp::Shl => Some(ca.wrapping_shl(cb as u32)),
                IntBinOp::ShrS => Some(ca.wrapping_shr(cb as u32)),
                IntBinOp::ShrU => Some(((ca as u64).wrapping_shr(cb as u32)) as i64),
                IntBinOp::Rotl => Some((ca as u64).rotate_left((cb as u32) & 63) as i64),
                IntBinOp::Rotr => Some((ca as u64).rotate_right((cb as u32) & 63) as i64),
                _ => None,
            };
            if let Some(v) = folded {
                return self.const_i64(v);
            }
        }
        if self.const_fold && a == b {
            match op {
                IntBinOp::Sub | IntBinOp::Xor => return self.const_i64(0),
                IntBinOp::And | IntBinOp::Or => return a,
                _ => {}
            }
        }
        if let Some(cb) = self.as_i64(b) {
            match op {
                IntBinOp::Add | IntBinOp::Sub | IntBinOp::Or | IntBinOp::Xor if cb == 0 => {
                    return a;
                }
                IntBinOp::And if cb == -1 => return a,
                IntBinOp::And | IntBinOp::Mul if cb == 0 => return self.const_i64(0),
                IntBinOp::Mul if cb == 1 => return a,
                IntBinOp::Mul if (cb as u64).is_power_of_two() => {
                    let sh = (cb as u64).trailing_zeros() as i32;
                    return self.emit(Ty::I64, Op::I64BinImm(IntBinOp::Shl, a, sh));
                }
                IntBinOp::DivS if cb == 1 => return a,
                IntBinOp::RemS if cb == 1 || cb == -1 => return self.const_i64(0),
                IntBinOp::DivU if cb == 1 => return a,
                IntBinOp::RemU if cb == 1 => return self.const_i64(0),
                IntBinOp::DivU if (cb as u64).is_power_of_two() => {
                    let sh = (cb as u64).trailing_zeros() as i32;
                    return self.emit(Ty::I64, Op::I64BinImm(IntBinOp::ShrU, a, sh));
                }
                IntBinOp::RemU
                    if (cb as u64).is_power_of_two() && ((cb as u64) - 1) <= i32::MAX as u64 =>
                {
                    return self.emit(
                        Ty::I64,
                        Op::I64BinImm(IntBinOp::And, a, ((cb as u64) - 1) as i32),
                    );
                }
                IntBinOp::DivU | IntBinOp::RemU if cb >= 2 && cb <= i32::MAX as i64 => {
                    return self.emit(Ty::I64, Op::I64BinImm(op, a, cb as i32));
                }
                IntBinOp::DivS | IntBinOp::RemS if cb != 0 && cb != -1 => {
                    if let Ok(imm32) = i32::try_from(cb) {
                        return self.emit(Ty::I64, Op::I64BinImm(op, a, imm32));
                    }
                }
                IntBinOp::Shl
                | IntBinOp::ShrS
                | IntBinOp::ShrU
                | IntBinOp::Rotl
                | IntBinOp::Rotr => {
                    let sh = (cb as u32) & 63;
                    if sh == 0 {
                        return a;
                    }
                    return self.emit(Ty::I64, Op::I64BinImm(op, a, sh as i32));
                }
                IntBinOp::Add
                | IntBinOp::Sub
                | IntBinOp::Mul
                | IntBinOp::And
                | IntBinOp::Or
                | IntBinOp::Xor => {
                    if let Ok(imm32) = i32::try_from(cb) {
                        return self.emit(Ty::I64, Op::I64BinImm(op, a, imm32));
                    }
                }
                _ => {}
            }
        }
        self.emit(Ty::I64, Op::I64Bin(op, a, b))
    }

    pub(super) fn emit_i32_cmp(&mut self, mut op: CmpOp, mut a: Val, mut b: Val) -> Val {
        if let (Some(ca), Some(cb)) = (self.as_i32(a), self.as_i32(b)) {
            let r = match op {
                CmpOp::Eq => ca == cb,
                CmpOp::Ne => ca != cb,
                CmpOp::LtS => ca < cb,
                CmpOp::LtU => (ca as u32) < (cb as u32),
                CmpOp::GtS => ca > cb,
                CmpOp::GtU => (ca as u32) > (cb as u32),
                CmpOp::LeS => ca <= cb,
                CmpOp::LeU => (ca as u32) <= (cb as u32),
                CmpOp::GeS => ca >= cb,
                CmpOp::GeU => (ca as u32) >= (cb as u32),
            };
            return self.const_i32(i32::from(r));
        }
        if a == b {
            let r = matches!(
                op,
                CmpOp::Eq | CmpOp::LeS | CmpOp::LeU | CmpOp::GeS | CmpOp::GeU
            );
            return self.const_i32(i32::from(r));
        }
        if self.as_i32(a).is_some() && self.as_i32(b).is_none() {
            std::mem::swap(&mut a, &mut b);
            op = op.swap();
        }
        if let Some(cb) = self.as_i32(b) {
            let taut = match (op, cb) {
                (CmpOp::LtU, 0)
                | (CmpOp::GtU, -1)
                | (CmpOp::LtS, i32::MIN)
                | (CmpOp::GtS, i32::MAX) => Some(false),
                (CmpOp::GeU, 0)
                | (CmpOp::LeU, -1)
                | (CmpOp::GeS, i32::MIN)
                | (CmpOp::LeS, i32::MAX) => Some(true),
                _ => None,
            };
            if let Some(r) = taut {
                return self.const_i32(i32::from(r));
            }
            return self.emit(Ty::I32, Op::I32CmpImm(op, a, cb));
        }
        self.emit(Ty::I32, Op::I32Cmp(op, a, b))
    }

    pub(super) fn emit_i64_cmp(&mut self, mut op: CmpOp, mut a: Val, mut b: Val) -> Val {
        if let (Some(ca), Some(cb)) = (self.as_i64(a), self.as_i64(b)) {
            let r = match op {
                CmpOp::Eq => ca == cb,
                CmpOp::Ne => ca != cb,
                CmpOp::LtS => ca < cb,
                CmpOp::LtU => (ca as u64) < (cb as u64),
                CmpOp::GtS => ca > cb,
                CmpOp::GtU => (ca as u64) > (cb as u64),
                CmpOp::LeS => ca <= cb,
                CmpOp::LeU => (ca as u64) <= (cb as u64),
                CmpOp::GeS => ca >= cb,
                CmpOp::GeU => (ca as u64) >= (cb as u64),
            };
            return self.const_i32(i32::from(r));
        }
        if a == b {
            let r = matches!(
                op,
                CmpOp::Eq | CmpOp::LeS | CmpOp::LeU | CmpOp::GeS | CmpOp::GeU
            );
            return self.const_i32(i32::from(r));
        }
        if self.as_i64(a).is_some() && self.as_i64(b).is_none() {
            std::mem::swap(&mut a, &mut b);
            op = op.swap();
        }
        if let Some(cb) = self.as_i64(b) {
            let taut = match (op, cb) {
                (CmpOp::LtU, 0)
                | (CmpOp::GtU, -1)
                | (CmpOp::LtS, i64::MIN)
                | (CmpOp::GtS, i64::MAX) => Some(false),
                (CmpOp::GeU, 0)
                | (CmpOp::LeU, -1)
                | (CmpOp::GeS, i64::MIN)
                | (CmpOp::LeS, i64::MAX) => Some(true),
                _ => None,
            };
            if let Some(r) = taut {
                return self.const_i32(i32::from(r));
            }
            if let Ok(imm32) = i32::try_from(cb) {
                return self.emit(Ty::I32, Op::I64CmpImm(op, a, imm32));
            }
        }
        self.emit(Ty::I32, Op::I64Cmp(op, a, b))
    }

    pub(super) fn terminate(&mut self, term: Term) {
        self.ir.blocks[self.cur_bb.0 as usize].term = term;
    }

    pub(super) fn add_pred(&mut self, bb: BlockId) {
        self.ir.blocks[bb.0 as usize].preds += 1;
    }
}
