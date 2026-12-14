namespace wrt;

import std;
import runtime.register_ir;

// Exact Rust 64-bit layout constants verified on rust-2fe6f48.
let REG_SIZE_MOVE_PLAN: i64 = 48;
let REG_SIZE_PENDING: i64 = 16;
let REG_SIZE_MOVE_STEP: i64 = 16;

struct RegEdgeMove {
    from: u32 = 0,
    to: u32 = 0,
    ty: RegNumericType = RegNumericType.I32,
}

struct RegMoveStep {
    is_save: bool = false,
    from_scratch: bool = false,
    from: u32 = 0,
    to: u32 = 0,
    ty: RegNumericType = RegNumericType.I32,
}

struct RegPendingMove {
    from_scratch: bool = false,
    from: u32 = 0,
    to: u32 = 0,
    ty: RegNumericType = RegNumericType.I32,
}

root struct RegMovePlan {
    steps: RegMoveStep[>..<] = [],
    scratch: bool = false,
    work: i64 = 0,
    retained_bytes: i64 = 0,
}

fn reg_clear_move_plan(plan: RegMovePlan&) {
    plan.steps.clear();
    plan.scratch = false;
    plan.work = 0;
    plan.retained_bytes = 0;
}

fn reg_sort_pending(pending: RegPendingMove[:]) {
    // Deterministic insertion sort by destination slot (all destinations are unique).
    for i in 1..pending.len {
        let key = pending[i];
        var j = i - 1;
        while j >= 0 && pending[j].to > key.to {
            pending[j + 1] = pending[j];
            j -= 1;
        }
        pending[j + 1] = key;
    }
}

fn reg_prepare_move_plan(requests: const RegEdgeMove[:], slots: u32, budget: RegBudget&, out: RegMovePlan&) -> RegDeclined {
    reg_clear_move_plan(out);
    let n = requests.len;
    let sq, oksq = reg_mul(n, n);
    if !oksq { return RegDeclined.Budget; }
    let sq2, ok2 = reg_mul(2, sq);
    if !ok2 { return RegDeclined.Budget; }
    let cube2, okc = reg_mul(sq2, n);
    if !okc { return RegDeclined.Budget; }
    let sq3, ok3 = reg_mul(3, sq);
    if !ok3 { return RegDeclined.Budget; }
    let n8, ok8 = reg_mul(8, n);
    if !ok8 { return RegDeclined.Budget; }
    let t0, okt0 = reg_add(sq3, n8);
    if !okt0 { return RegDeclined.Budget; }
    let t1, okt1 = reg_add(cube2, t0);
    if !okt1 { return RegDeclined.Budget; }
    let work, okw = reg_add(1, t1);
    if !okw { return RegDeclined.Budget; }

    let max_steps, okms = reg_mul(2, n);
    if !okms { return RegDeclined.Budget; }
    let pend_bytes, okpb = reg_mul(n, REG_SIZE_PENDING);
    if !okpb { return RegDeclined.Budget; }
    let step_bytes, oksb = reg_mul(max_steps, REG_SIZE_MOVE_STEP);
    if !oksb { return RegDeclined.Budget; }
    let p0, okp0 = reg_add(pend_bytes, step_bytes);
    if !okp0 { return RegDeclined.Budget; }
    let peak, okp = reg_add(REG_SIZE_MOVE_PLAN, p0);
    if !okp || work > budget.work || peak > budget.bytes { return RegDeclined.Budget; }

    for req, i in requests {
        if req.from >= slots || req.to >= slots { return RegDeclined.Metadata; }
        for j in i {
            let other = requests[j];
            if req.to == other.to { return RegDeclined.Metadata; }
            if req.from == other.from && req.ty != other.ty { return RegDeclined.Metadata; }
        }
    }

    var pending: RegPendingMove[>..] = [];
    for req in requests {
        if req.from != req.to {
            pending.push(RegPendingMove { from_scratch: false, from: req.from, to: req.to, ty: req.ty });
        }
    }
    reg_sort_pending(pending);

    var steps: RegMoveStep[>..] = [];
    var scratch = false;
    var iterations: i64 = 0;
    while pending.len > 0 {
        iterations += 1;
        if iterations > max_steps || steps.len >= max_steps { return RegDeclined.Metadata; }
        var ready: i64 = -1;
        for req, i in pending {
            var blocked = false;
            for other in pending {
                if !other.from_scratch && other.from == req.to {
                    blocked = true;
                    break;
                }
            }
            if !blocked { ready = i; break; }
        }
        if ready >= 0 {
            let req = pending[ready];
            for k in ready..pending.len - 1 { pending[k] = pending[k + 1]; }
            let _ = pending.pop();
            steps.push(RegMoveStep {
                is_save: false, from_scratch: req.from_scratch, from: req.from, to: req.to, ty: req.ty,
            });
        } else {
            for req in pending {
                if req.from_scratch { return RegDeclined.Metadata; }
            }
            let src = pending[0].from;
            steps.push(RegMoveStep {
                is_save: true, from_scratch: false, from: src, to: 0, ty: pending[0].ty,
            });
            for i in pending.len {
                if !pending[i].from_scratch && pending[i].from == src {
                    pending[i].from_scratch = true;
                    pending[i].from = 0;
                }
            }
            scratch = true;
        }
    }

    let retained_bytes, okr = reg_add(REG_SIZE_MOVE_PLAN, step_bytes);
    if !okr { return RegDeclined.Budget; }
    let rstatus = reg_budget_reserve(budget, work, retained_bytes);
    if rstatus != RegDeclined.Ok { return rstatus; }
    out.steps.append(steps[..]);
    out.scratch = scratch;
    out.work = work;
    out.retained_bytes = retained_bytes;
    return RegDeclined.Ok;
}

fn reg_apply_moves(steps: const RegMoveStep[:], bank: u64[:]) -> bool {
    var has_scratch = false;
    var scratch_ty = RegNumericType.I32;
    var scratch_val: u64 = 0;
    for step in steps {
        if step.is_save {
            if (step.from as i64) >= bank.len { return false; }
            has_scratch = true;
            scratch_ty = step.ty;
            scratch_val = bank[step.from];
        } else {
            var v: u64 = 0;
            if step.from_scratch {
                if !has_scratch || scratch_ty != step.ty { return false; }
                v = scratch_val;
            } else {
                if (step.from as i64) >= bank.len { return false; }
                v = bank[step.from];
            }
            if (step.to as i64) >= bank.len { return false; }
            bank[step.to] = v;
        }
    }
    return true;
}
