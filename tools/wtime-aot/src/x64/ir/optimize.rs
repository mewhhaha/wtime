use super::{BlockId, CmpBranchKind, CmpOp, Inst, IrFunc, Op, Res, Term};
use crate::x64::module::CompileBudget;

/// Reusable worker-local scratch buffers for `optimize_ir_with_budget_and_scratch`.
#[derive(Default)]
pub struct OptIrScratch {
    def_stamp: Vec<(u32, u32)>,
    checked_stamp: Vec<(u32, u64)>,
    out_buf: Vec<Inst>,
    uses: Vec<u32>,
    keep: Vec<bool>,
}

/// Fast O(N) SSA optimizations:
/// 1. Compare + `BranchIf` fusion (`CmpBranch`) + `i32.eqz` inversion + constant branch folding.
/// 2. Within-block redundant bounds-check elimination + pure load-run check hoisting.
/// 3. Dead-instruction elimination (reverse use-count pass).
pub fn optimize_ir(ir: &mut IrFunc) {
    let _ = optimize_ir_with_budget(ir, None);
}

/// Runs `optimize_ir` while cooperatively polling `budget`'s deadline across blocks.
pub fn optimize_ir_with_budget(ir: &mut IrFunc, budget: Option<&CompileBudget>) -> Res<()> {
    let mut scratch = OptIrScratch::default();
    optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch)
}

/// Same as `optimize_ir_with_budget`, reusing worker-local `OptIrScratch` buffers.
pub fn optimize_ir_with_budget_and_scratch(
    ir: &mut IrFunc,
    budget: Option<&CompileBudget>,
    scratch: &mut OptIrScratch,
) -> Res<()> {
    // Pass 1: Fuse `Select` -> `CmpSelect` and `BranchIf` -> `CmpBranch` (without crossing Call/CallIndirect!).
    // Uses an O(1) epoch-stamped `(epoch, inst_idx)` lookup table (`def_stamp`) where `epoch`
    // bumps at every block start and every `Call`/`CallIndirect` barrier.
    let n_vals = ir.val_tys.len();
    scratch.def_stamp.clear();
    if scratch.def_stamp.capacity() > 16_384 && n_vals <= 4096 {
        scratch.def_stamp.shrink_to(4096);
    }
    scratch.def_stamp.resize(n_vals, (0, 0));
    let def_stamp = &mut scratch.def_stamp;
    let mut cur_epoch: u32 = 0;

    let mut dropped_preds: Vec<BlockId> = Vec::new();
    let mut any_mem_op = false;
    for (bi, bb) in ir.blocks.iter_mut().enumerate() {
        if let Some(bg) = budget
            && (bi & 255) == 0
        {
            bg.check_deadline()?;
        }
        cur_epoch = cur_epoch.wrapping_add(1);
        if cur_epoch == 0 {
            def_stamp.fill((0, 0));
            cur_epoch = 1;
        }
        // Pass 1a: Fuse `Cmp` + optional `I32Eqz` + `Select` -> `Op::CmpSelect`.
        for idx in 0..bb.insts.len() {
            let op = bb.insts[idx].op;
            if op.is_gc_safepoint() {
                cur_epoch = cur_epoch.wrapping_add(1);
                if cur_epoch == 0 {
                    def_stamp.fill((0, 0));
                    cur_epoch = 1;
                }
            }
            match op {
                Op::Call { .. } | Op::CallIndirect { .. } => {}
                Op::BoundsCheck { .. } | Op::Load { .. } | Op::Store { .. } => {
                    any_mem_op = true;
                }
                Op::Select {
                    mut cond,
                    a: mut tv,
                    b: mut fv,
                } => {
                    let (ep0, idx0) = def_stamp[cond.0 as usize];
                    if ep0 == cur_epoch
                        && let Op::I32Eqz(inner) = bb.insts[idx0 as usize].op
                    {
                        cond = inner;
                        std::mem::swap(&mut tv, &mut fv);
                    }
                    let (ep1, idx1) = def_stamp[cond.0 as usize];
                    let cond_is_bool = ep1 == cur_epoch
                        && matches!(
                            bb.insts[idx1 as usize].op,
                            Op::I32Cmp(..)
                                | Op::I32CmpImm(..)
                                | Op::I64Cmp(..)
                                | Op::I64CmpImm(..)
                                | Op::F32Cmp(..)
                                | Op::F64Cmp(..)
                                | Op::I32Eqz(_)
                                | Op::I64Eqz(_)
                        );
                    if cond_is_bool {
                        let (ept, idxt) = def_stamp[tv.0 as usize];
                        let (epf, idxf) = def_stamp[fv.0 as usize];
                        if ept == cur_epoch && epf == cur_epoch {
                            match (bb.insts[idxt as usize].op, bb.insts[idxf as usize].op) {
                                (Op::ConstI64(1), Op::ConstI64(0)) => {
                                    bb.insts[idx].op = Op::I64ExtendI32U(cond);
                                    if let Some(r) = bb.insts[idx].res {
                                        def_stamp[r.0 as usize] = (cur_epoch, idx as u32);
                                    }
                                    continue;
                                }
                                (Op::ConstI32(1), Op::ConstI32(0)) => {
                                    bb.insts[idx].op = Op::Copy(cond);
                                    if let Some(r) = bb.insts[idx].res {
                                        def_stamp[r.0 as usize] = (cur_epoch, idx as u32);
                                    }
                                    continue;
                                }
                                _ => {}
                            }
                        }
                    }
                    let fused_sel = if ep1 == cur_epoch {
                        match bb.insts[idx1 as usize].op {
                            Op::I32Cmp(op, a, b) => Some(Op::CmpSelect {
                                kind: CmpBranchKind::I32(op),
                                a,
                                b,
                                tv,
                                fv,
                            }),
                            Op::I32CmpImm(op, a, imm) => Some(Op::CmpSelect {
                                kind: CmpBranchKind::I32Imm(op, imm),
                                a,
                                b: a,
                                tv,
                                fv,
                            }),
                            Op::I64Cmp(op, a, b) => Some(Op::CmpSelect {
                                kind: CmpBranchKind::I64(op),
                                a,
                                b,
                                tv,
                                fv,
                            }),
                            Op::I64CmpImm(op, a, imm) => Some(Op::CmpSelect {
                                kind: CmpBranchKind::I64Imm(op, imm),
                                a,
                                b: a,
                                tv,
                                fv,
                            }),
                            Op::F32Cmp(op, a, b) => Some(Op::CmpSelect {
                                kind: CmpBranchKind::F32(op),
                                a,
                                b,
                                tv,
                                fv,
                            }),
                            Op::F64Cmp(op, a, b) => Some(Op::CmpSelect {
                                kind: CmpBranchKind::F64(op),
                                a,
                                b,
                                tv,
                                fv,
                            }),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    if let Some(new_op) = fused_sel {
                        bb.insts[idx].op = new_op;
                    }
                }
                _ => {}
            }
            if let Some(res) = bb.insts[idx].res {
                def_stamp[res.0 as usize] = (cur_epoch, idx as u32);
            }
        }
        // Pass 1b: Fuse `BranchIf` with defining `Cmp`/`Eqz`/`ConstI32` in the same block (not crossing Call/CallIndirect).
        if let Term::BranchIf {
            mut cond,
            mut then_bb,
            mut then_args,
            mut else_bb,
            mut else_args,
        } = bb.term
        {
            let mut fused: Option<Term> = None;
            let (ep0, idx0) = def_stamp[cond.0 as usize];
            if ep0 == cur_epoch
                && let Op::I32Eqz(inner) = bb.insts[idx0 as usize].op
            {
                cond = inner;
                std::mem::swap(&mut then_bb, &mut else_bb);
                std::mem::swap(&mut then_args, &mut else_args);
            }
            let (ep1, idx1) = def_stamp[cond.0 as usize];
            match (ep1 == cur_epoch).then(|| bb.insts[idx1 as usize].op) {
                Some(Op::ConstI32(c)) => {
                    fused = Some(if c != 0 {
                        dropped_preds.push(else_bb);
                        Term::Jump {
                            target: then_bb,
                            args: then_args,
                        }
                    } else {
                        dropped_preds.push(then_bb);
                        Term::Jump {
                            target: else_bb,
                            args: else_args,
                        }
                    });
                }
                Some(Op::I32Cmp(op, a, b)) => {
                    fused = Some(Term::CmpBranch {
                        kind: CmpBranchKind::I32(op),
                        a,
                        b,
                        then_bb,
                        then_args,
                        else_bb,
                        else_args,
                    });
                }
                Some(Op::I32CmpImm(op, a, imm)) => {
                    fused = Some(Term::CmpBranch {
                        kind: CmpBranchKind::I32Imm(op, imm),
                        a,
                        b: a,
                        then_bb,
                        then_args,
                        else_bb,
                        else_args,
                    });
                }
                Some(Op::I64Cmp(op, a, b)) => {
                    fused = Some(Term::CmpBranch {
                        kind: CmpBranchKind::I64(op),
                        a,
                        b,
                        then_bb,
                        then_args,
                        else_bb,
                        else_args,
                    });
                }
                Some(Op::I64CmpImm(op, a, imm)) => {
                    fused = Some(Term::CmpBranch {
                        kind: CmpBranchKind::I64Imm(op, imm),
                        a,
                        b: a,
                        then_bb,
                        then_args,
                        else_bb,
                        else_args,
                    });
                }
                Some(Op::F32Cmp(op, a, b)) => {
                    fused = Some(Term::CmpBranch {
                        kind: CmpBranchKind::F32(op),
                        a,
                        b,
                        then_bb,
                        then_args,
                        else_bb,
                        else_args,
                    });
                }
                Some(Op::F64Cmp(op, a, b)) => {
                    fused = Some(Term::CmpBranch {
                        kind: CmpBranchKind::F64(op),
                        a,
                        b,
                        then_bb,
                        then_args,
                        else_bb,
                        else_args,
                    });
                }
                _ => {
                    bb.term = Term::BranchIf {
                        cond,
                        then_bb,
                        then_args,
                        else_bb,
                        else_args,
                    };
                }
            }
            if let Some(t) = fused {
                bb.term = t;
            }
        }
        // Pass 1c: Fold constant `Term::CmpBranch` (e.g. rotated loop entry guard `cmp $-1, 2`) -> `Jump`.
        if let Term::CmpBranch {
            kind,
            a,
            b,
            then_bb,
            then_args,
            else_bb,
            else_args,
        } = bb.term
        {
            let (ep_a, idx_a) = def_stamp[a.0 as usize];
            let ca = (ep_a == cur_epoch).then(|| bb.insts[idx_a as usize].op);
            let eval_cmp_i32 = |op: CmpOp, x: i32, y: i32| match op {
                CmpOp::Eq => x == y,
                CmpOp::Ne => x != y,
                CmpOp::LtS => x < y,
                CmpOp::LtU => (x as u32) < (y as u32),
                CmpOp::GtS => x > y,
                CmpOp::GtU => (x as u32) > (y as u32),
                CmpOp::LeS => x <= y,
                CmpOp::LeU => (x as u32) <= (y as u32),
                CmpOp::GeS => x >= y,
                CmpOp::GeU => (x as u32) >= (y as u32),
            };
            let eval_cmp_i64 = |op: CmpOp, x: i64, y: i64| match op {
                CmpOp::Eq => x == y,
                CmpOp::Ne => x != y,
                CmpOp::LtS => x < y,
                CmpOp::LtU => (x as u64) < (y as u64),
                CmpOp::GtS => x > y,
                CmpOp::GtU => (x as u64) > (y as u64),
                CmpOp::LeS => x <= y,
                CmpOp::LeU => (x as u64) <= (y as u64),
                CmpOp::GeS => x >= y,
                CmpOp::GeU => (x as u64) >= (y as u64),
            };
            let known = match (kind, ca) {
                (CmpBranchKind::I32Imm(op, imm), Some(Op::ConstI32(x))) => {
                    Some(eval_cmp_i32(op, x, imm))
                }
                (CmpBranchKind::I64Imm(op, imm), Some(Op::ConstI64(x))) => {
                    Some(eval_cmp_i64(op, x, i64::from(imm)))
                }
                (CmpBranchKind::I32(op), Some(Op::ConstI32(x))) => {
                    let (ep_b, idx_b) = def_stamp[b.0 as usize];
                    if ep_b == cur_epoch
                        && let Op::ConstI32(y) = bb.insts[idx_b as usize].op
                    {
                        Some(eval_cmp_i32(op, x, y))
                    } else {
                        None
                    }
                }
                (CmpBranchKind::I64(op), Some(Op::ConstI64(x))) => {
                    let (ep_b, idx_b) = def_stamp[b.0 as usize];
                    if ep_b == cur_epoch
                        && let Op::ConstI64(y) = bb.insts[idx_b as usize].op
                    {
                        Some(eval_cmp_i64(op, x, y))
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(take_then) = known {
                bb.term = if take_then {
                    dropped_preds.push(else_bb);
                    Term::Jump {
                        target: then_bb,
                        args: then_args,
                    }
                } else {
                    dropped_preds.push(then_bb);
                    Term::Jump {
                        target: else_bb,
                        args: else_args,
                    }
                };
            }
        }
    }
    for dropped in dropped_preds {
        if let Some(bb) = ir.blocks.get_mut(dropped.0 as usize) {
            bb.preds = bb.preds.saturating_sub(1);
        }
    }

    // Pass 2: Within-block redundant bounds-check elimination + pure load-run check hoisting.
    // Uses a dense block-stamped array (O(1) indexing, zero SipHash) and in-place mutation when no
    // hoisted `BoundsCheck` is inserted into the block.
    let n_vals = ir.val_tys.len();
    if any_mem_op {
        scratch.checked_stamp.clear();
        if scratch.checked_stamp.capacity() > 16_384 && n_vals <= 4096 {
            scratch.checked_stamp.shrink_to(4096);
        }
        scratch.checked_stamp.resize(n_vals, (0, 0));
        let checked_stamp = &mut scratch.checked_stamp;
        let out_buf = &mut scratch.out_buf;
        for (bi, bb) in ir.blocks.iter_mut().enumerate() {
            if let Some(bg) = budget
                && (bi & 255) == 0
            {
                bg.check_deadline()?;
            }
            let stamp = (bi as u32) + 1;
            let mut need_rewrite = false;
            let mut i = 0;
            while i < bb.insts.len() {
                if let Some(bg) = budget
                    && (i & 4095) == 4095
                {
                    bg.check_deadline()?;
                }
                match bb.insts[i].op {
                    Op::BoundsCheck { addr, end_off, .. } => {
                        let slot = &mut checked_stamp[addr.0 as usize];
                        if slot.0 != stamp || end_off > slot.1 {
                            *slot = (stamp, end_off);
                        }
                        if need_rewrite {
                            out_buf.push(bb.insts[i]);
                        }
                    }
                    Op::Load {
                        kind,
                        addr,
                        offset,
                        checked,
                    } => {
                        let end = offset.saturating_add(kind.bytes());
                        let slot = &mut checked_stamp[addr.0 as usize];
                        let prev_max = if slot.0 == stamp { slot.1 } else { 0 };
                        if checked || (slot.0 == stamp && prev_max >= end) {
                            if !checked
                                && let Op::Load {
                                    checked: ref mut c, ..
                                } = bb.insts[i].op
                            {
                                *c = true;
                            }
                            if slot.0 != stamp || end > prev_max {
                                *slot = (stamp, end);
                            }
                            if need_rewrite {
                                out_buf.push(bb.insts[i]);
                            }
                            i += 1;
                            continue;
                        }
                        let mut max_end = end;
                        let mut run_ops = 1usize;
                        let mut j = i + 1;
                        while j < bb.insts.len() {
                            if let Some(bg) = budget
                                && (j & 4095) == 4095
                            {
                                bg.check_deadline()?;
                            }
                            match bb.insts[j].op {
                                Op::Load {
                                    kind: lk,
                                    addr: la,
                                    offset: lo,
                                    ..
                                } if la == addr => {
                                    let Some(e) = lo.checked_add(lk.bytes()) else {
                                        break;
                                    };
                                    if e > max_end {
                                        max_end = e;
                                    }
                                    run_ops += 1;
                                }
                                Op::Store {
                                    kind: sk,
                                    addr: sa,
                                    offset: so,
                                    ..
                                } if sa == addr => {
                                    let Some(e) = so.checked_add(sk.bytes()) else {
                                        break;
                                    };
                                    if e > max_end {
                                        max_end = e;
                                    }
                                    run_ops += 1;
                                    break;
                                }
                                ref other if !other.has_side_effect() => {}
                                _ => break,
                            }
                            j += 1;
                        }
                        if run_ops >= 2 && max_end > end {
                            if !need_rewrite {
                                out_buf.clear();
                                out_buf.reserve(bb.insts.len() + 4);
                                out_buf.extend_from_slice(&bb.insts[..i]);
                                need_rewrite = true;
                            }
                            out_buf.push(Inst {
                                res: None,
                                op: Op::BoundsCheck {
                                    addr,
                                    end_off: max_end,
                                    for_bulk: false,
                                },
                            });
                            checked_stamp[addr.0 as usize] = (stamp, max_end);
                            let mut inst = bb.insts[i];
                            if let Op::Load {
                                checked: ref mut c, ..
                            } = inst.op
                            {
                                *c = true;
                            }
                            out_buf.push(inst);
                        } else {
                            checked_stamp[addr.0 as usize] = (stamp, end);
                            if need_rewrite {
                                out_buf.push(bb.insts[i]);
                            }
                        }
                    }
                    Op::Store {
                        kind,
                        addr,
                        offset,
                        checked,
                        ..
                    } => {
                        let end = offset.saturating_add(kind.bytes());
                        let slot = &mut checked_stamp[addr.0 as usize];
                        let prev_max = if slot.0 == stamp { slot.1 } else { 0 };
                        if !checked
                            && slot.0 == stamp
                            && prev_max >= end
                            && let Op::Store {
                                checked: ref mut c, ..
                            } = bb.insts[i].op
                        {
                            *c = true;
                        }
                        if slot.0 != stamp || end > prev_max {
                            *slot = (stamp, end);
                        }
                        if need_rewrite {
                            out_buf.push(bb.insts[i]);
                        }
                    }
                    _ => {
                        if need_rewrite {
                            out_buf.push(bb.insts[i]);
                        }
                    }
                }
                i += 1;
            }
            if need_rewrite {
                bb.insts.clear();
                bb.insts.extend_from_slice(out_buf);
            }
        }
    }

    // Pass 3: Dead-code elimination (single reverse use-count pass with saturating u32 counts).
    scratch.uses.clear();
    if scratch.uses.capacity() > 16_384 && n_vals <= 4096 {
        scratch.uses.shrink_to(4096);
    }
    scratch.uses.resize(n_vals, 0u32);
    let uses = &mut scratch.uses;
    for (bi, bb) in ir.blocks.iter().enumerate() {
        if let Some(bg) = budget
            && (bi & 255) == 0
        {
            bg.check_deadline()?;
        }
        for (ii, inst) in bb.insts.iter().enumerate() {
            if let Some(bg) = budget
                && (ii & 4095) == 4095
            {
                bg.check_deadline()?;
            }
            inst.op.for_each_use(&ir.val_pool, |v| {
                uses[v.0 as usize] = uses[v.0 as usize].saturating_add(1);
            });
        }
        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
            uses[v.0 as usize] = uses[v.0 as usize].saturating_add(1);
        });
    }
    let keep = &mut scratch.keep;
    for (bi, bb) in ir.blocks.iter_mut().rev().enumerate() {
        if let Some(bg) = budget
            && (bi & 255) == 0
        {
            bg.check_deadline()?;
        }
        keep.clear();
        keep.resize(bb.insts.len(), true);
        let mut any_dropped = false;
        for (step, (idx, inst)) in bb.insts.iter().enumerate().rev().enumerate() {
            if let Some(bg) = budget
                && (step & 4095) == 4095
            {
                bg.check_deadline()?;
            }
            if let Some(res) = inst.res
                && uses[res.0 as usize] == 0
                && !inst.op.has_side_effect()
            {
                keep[idx] = false;
                any_dropped = true;
                inst.op.for_each_use(&ir.val_pool, |v| {
                    uses[v.0 as usize] = uses[v.0 as usize].saturating_sub(1);
                });
            }
        }
        if any_dropped {
            let mut k = 0;
            bb.insts.retain(|_| {
                let r = keep[k];
                k += 1;
                r
            });
        }
    }
    Ok(())
}
