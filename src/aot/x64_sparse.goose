namespace waot;

import std;
import types.types;
import decode.module;
import aot.x64_asm;
import aot.x64_vreg;

// Narrow sparse equality-filtered counted u32 loops (`for v in init..limit` with
// step +1) whose body executes only when `v == k1` or `v == k1 || v == k2`
// (either inline or via a pure straight-line callee) and whose skip path directly
// increments `v` with no side effects. Rewrites control flow around the existing
// body compiler so only matching indices in `[init, limit)` are visited in strictly
// ascending order (at most 1 or 2 iterations), preserving traps, side effects,
// early exits, and the final value of `v`.

const SN_CONST: u8 = 0;
const SN_LOCAL: u8 = 1;
const SN_IV: u8 = 2;
const SN_BIN: u8 = 3;
const SN_EQ: u8 = 4;
const SN_NE: u8 = 5;
const SN_OR2: u8 = 6;
const SN_AND2_NE: u8 = 7;
const SN_EQZ_INV: u8 = 8;
const SN_DIFF_IV: u8 = 9;

const SPARSE_MAX_NODES: i64 = 48;
const SPARSE_MAX_DEPTH: i32 = 4;

struct SparseNode {
    kind: u8 = 0,
    op: u16 = 0,
    a: i32 = -1,
    b: i32 = -1,
    val: u32 = 0,
    traps: bool = false,
}

struct SparseLoopPlan {
    blk_ip: i64 = 0,
    body_start: i64 = 0,
    body_end: i64 = 0,
    end_blk: i64 = 0,
    v_local: u32 = 0,
    limit_is_const: bool = false,
    limit_local: u32 = 0,
    limit_const: u32 = 0,
    init_known_zero: bool = false,
    two_keys: bool = false,
    k1_node: i32 = -1,
    k2_node: i32 = -1,
    nodes_start: i32 = 0,
    nodes_len: i32 = 0,
}

root struct SparsePlanSet {
    plans: SparseLoopPlan[>..] = [],
    nodes: SparseNode[>..] = [],
    max_depth: i32 = 0,
}

struct ActiveSparseLoop {
    plan_idx: i32 = 0,
    body_lbl: i64 = -1,
    latch_lbl: i64 = -1,
    normal_exit_lbl: i64 = -1,
    exit_lbl: i64 = -1,
    sec_disp: i32 = 0,
}

fn sparse_local_is_i32(m: const wdec::Module&, body_idx: i64, idx: u32) -> bool {
    let tidx = m.functions[body_idx];
    let fn_ty = m.subtypes[tidx];
    let body = m.bodies[body_idx];
    let i = idx as i64;
    if i < 0 || i >= fn_ty.len1 + body.locals_len { return false; }
    let vt = if i < fn_ty.len1 { m.val_types[fn_ty.start1 + i] }
             else { m.local_types[body.locals_start + (i - fn_ty.len1)] };
    return vt.kind == wtype::ValKind.I32;
}

fn sparse_is_inv(nodes: const SparseNode[:], id: i32) -> bool {
    if id < 0 || (id as i64) >= nodes.len { return false; }
    let k = nodes[id].kind;
    return k == SN_CONST || k == SN_LOCAL || k == SN_BIN || k == SN_EQZ_INV;
}

fn sparse_is_const_zero(nodes: const SparseNode[:], id: i32) -> bool {
    return id >= 0 && (id as i64) < nodes.len && nodes[id].kind == SN_CONST && nodes[id].val == 0;
}

fn sparse_push_node(nodes: SparseNode[>..]&, n: SparseNode) -> i32 {
    if nodes.len >= SPARSE_MAX_NODES { return -1; }
    let id = nodes.len as! i32;
    nodes.push(n);
    return id;
}

fn sparse_negate_pred(nodes: SparseNode[>..]&, id: i32) -> i32 {
    let n = nodes[id];
    if n.kind == SN_EQ { return sparse_push_node(nodes, SparseNode { kind: SN_NE, a: n.a, .. }); }
    if n.kind == SN_NE { return sparse_push_node(nodes, SparseNode { kind: SN_EQ, a: n.a, .. }); }
    if n.kind == SN_OR2 { return sparse_push_node(nodes, SparseNode { kind: SN_AND2_NE, a: n.a, b: n.b, .. }); }
    if n.kind == SN_AND2_NE { return sparse_push_node(nodes, SparseNode { kind: SN_OR2, a: n.a, b: n.b, .. }); }
    return -1;
}

fn sparse_is_pred(nodes: const SparseNode[:], id: i32) -> bool {
    if id < 0 || (id as i64) >= nodes.len { return false; }
    let k = nodes[id].kind;
    return k == SN_EQ || k == SN_NE || k == SN_OR2 || k == SN_AND2_NE;
}

fn sparse_eval_step(
    m: const wdec::Module&,
    caller_body_idx: i64,
    v_local: u32,
    ins: wdec::Instruction,
    is_callee: bool,
    callee_locs: i32[>..]&,
    nodes: SparseNode[>..]&,
    stk: i32[>..]&,
) -> bool {
    let op = ins.opcode;
    if op == 0x01 { return true; }
    if op == 0x41 {
        if stk.len >= 16 { return false; }
        let id = sparse_push_node(nodes, SparseNode { kind: SN_CONST, val: ins.a, .. });
        if id < 0 { return false; }
        stk.push(id);
        return true;
    }
    if op == 0x20 {
        if stk.len >= 16 { return false; }
        if is_callee {
            if (ins.a as i64) >= callee_locs.len { return false; }
            stk.push(callee_locs[ins.a]);
        } else {
            if ins.a == v_local {
                let id = sparse_push_node(nodes, SparseNode { kind: SN_IV, .. });
                if id < 0 { return false; }
                stk.push(id);
            } else {
                if !sparse_local_is_i32(m, caller_body_idx, ins.a) { return false; }
                let id = sparse_push_node(nodes, SparseNode { kind: SN_LOCAL, val: ins.a, .. });
                if id < 0 { return false; }
                stk.push(id);
            }
        }
        return true;
    }
    if op == 0x21 || op == 0x22 {
        // Only callee-private locals may be mutated inside the filter.
        if !is_callee || stk.len == 0 || (ins.a as i64) >= callee_locs.len { return false; }
        let top = stk[stk.len - 1];
        callee_locs[ins.a] = top;
        if op == 0x21 { let _ = stk.pop(); }
        return true;
    }
    // select(1, v == k2, v == k1) equals (v == k1) | (v == k2).
    if op == 0x1B {
        if stk.len < 3 { return false; }
        let cond = nodes[stk.pop()];
        let alt = nodes[stk.pop()];
        let yes = nodes[stk.pop()];
        if cond.kind != SN_EQ || alt.kind != SN_EQ || yes.kind != SN_CONST || yes.val != 1 { return false; }
        let id = sparse_push_node(nodes, SparseNode { kind: SN_OR2, a: alt.a, b: cond.a, .. });
        if id < 0 { return false; }
        stk.push(id);
        return true;
    }
    if op == 0x45 {
        if stk.len < 1 { return false; }
        let x = stk.pop();
        let xn = nodes[x];
        var res: i32 = -1;
        if xn.kind == SN_IV {
            let z = sparse_push_node(nodes, SparseNode { kind: SN_CONST, val: 0, .. });
            if z < 0 { return false; }
            res = sparse_push_node(nodes, SparseNode { kind: SN_EQ, a: z, .. });
        } else if xn.kind == SN_DIFF_IV {
            res = sparse_push_node(nodes, SparseNode { kind: SN_EQ, a: xn.a, .. });
        } else if sparse_is_pred(nodes, x) {
            res = sparse_negate_pred(nodes, x);
        } else if sparse_is_inv(nodes, x) {
            res = sparse_push_node(nodes, SparseNode { kind: SN_EQZ_INV, a: x, .. });
        }
        if res < 0 { return false; }
        stk.push(res);
        return true;
    }
    if op == 0x46 || op == 0x47 {
        if stk.len < 2 { return false; }
        let b = stk.pop();
        let a_id = stk.pop();
        let ak = nodes[a_id].kind;
        let bk = nodes[b].kind;
        let eq_kind = if op == 0x46 { SN_EQ } else { SN_NE };
        var res: i32 = -1;
        if ak == SN_IV && sparse_is_inv(nodes, b) {
            res = sparse_push_node(nodes, SparseNode { kind: eq_kind, a: b, .. });
        } else if bk == SN_IV && sparse_is_inv(nodes, a_id) {
            res = sparse_push_node(nodes, SparseNode { kind: eq_kind, a: a_id, .. });
        } else if ak == SN_DIFF_IV && sparse_is_const_zero(nodes, b) {
            res = sparse_push_node(nodes, SparseNode { kind: eq_kind, a: nodes[a_id].a, .. });
        } else if bk == SN_DIFF_IV && sparse_is_const_zero(nodes, a_id) {
            res = sparse_push_node(nodes, SparseNode { kind: eq_kind, a: nodes[b].a, .. });
        } else if sparse_is_pred(nodes, a_id) && sparse_is_const_zero(nodes, b) {
            res = if op == 0x46 { sparse_negate_pred(nodes, a_id) } else { a_id };
        } else if sparse_is_pred(nodes, b) && sparse_is_const_zero(nodes, a_id) {
            res = if op == 0x46 { sparse_negate_pred(nodes, b) } else { b };
        }
        if res < 0 { return false; }
        stk.push(res);
        return true;
    }
    if op >= 0x6A && op <= 0x78 {
        if stk.len < 2 { return false; }
        let b = stk.pop();
        let a_id = stk.pop();
        let ak = nodes[a_id].kind;
        let bk = nodes[b].kind;
        var res: i32 = -1;
        if sparse_is_inv(nodes, a_id) && sparse_is_inv(nodes, b) {
            let traps = op >= 0x6D && op <= 0x70;
            res = sparse_push_node(nodes, SparseNode { kind: SN_BIN, op: op, a: a_id, b: b, traps: traps, .. });
        } else if (op == 0x72 || op == 0x6A) && ak == SN_EQ && bk == SN_EQ {
            res = sparse_push_node(nodes, SparseNode { kind: SN_OR2, a: nodes[a_id].a, b: nodes[b].a, .. });
        } else if op == 0x71 && ak == SN_NE && bk == SN_NE {
            res = sparse_push_node(nodes, SparseNode { kind: SN_AND2_NE, a: nodes[a_id].a, b: nodes[b].a, .. });
        } else if (op == 0x6B || op == 0x73) && ak == SN_IV && sparse_is_inv(nodes, b) {
            res = sparse_push_node(nodes, SparseNode { kind: SN_DIFF_IV, a: b, .. });
        } else if (op == 0x6B || op == 0x73) && bk == SN_IV && sparse_is_inv(nodes, a_id) {
            res = sparse_push_node(nodes, SparseNode { kind: SN_DIFF_IV, a: a_id, .. });
        }
        if res < 0 { return false; }
        stk.push(res);
        return true;
    }
    return false;
}

fn sparse_eval_filter(
    m: const wdec::Module&,
    caller_body_idx: i64,
    v_local: u32,
    start: i64,
    end: i64,
    nodes: SparseNode[>..]&,
    stk: i32[>..]&,
) -> bool {
    var no_locs: i32[>..] = [];
    var seen_call = false;
    for ip in start..end {
        let ins = m.insns[ip];
        if ins.opcode == 0x10 && !seen_call {
            if ins.a < m.imported_funcs { return false; }
            let callee_bi = (ins.a - m.imported_funcs) as i64;
            if callee_bi < 0 || callee_bi >= m.bodies.len { return false; }
            let ct = m.subtypes[m.functions[callee_bi]];
            let cb = m.bodies[callee_bi];
            if ct.len2 != 1 || m.val_types[ct.start2].kind != wtype::ValKind.I32 { return false; }
            if ct.len1 < 1 || ct.len1 > 8 || cb.locals_len > 16 || cb.insns_len < 2 || cb.insns_len > 64 { return false; }
            if stk.len < ct.len1 { return false; }
            for i in 0..ct.len1 {
                if m.val_types[ct.start1 + i].kind != wtype::ValKind.I32 { return false; }
            }
            for i in 0..cb.locals_len {
                if m.local_types[cb.locals_start + i].kind != wtype::ValKind.I32 { return false; }
            }
            let c_end = cb.insns_start + cb.insns_len;
            if m.insns[c_end - 1].opcode != 0x0B { return false; }
            var c_locs: i32[>..] = [];
            c_locs.resize(ct.len1 + cb.locals_len, -1);
            var arg_i = ct.len1 - 1;
            while arg_i >= 0 {
                c_locs[arg_i] = stk.pop();
                arg_i -= 1;
            }
            if cb.locals_len > 0 {
                let z = sparse_push_node(nodes, SparseNode { kind: SN_CONST, val: 0, .. });
                if z < 0 { return false; }
                for i in 0..cb.locals_len { c_locs[ct.len1 + i] = z; }
            }
            seen_call = true;
            var c_stk: i32[>..] = [];
            for cip in cb.insns_start..(c_end - 1) {
                if !sparse_eval_step(m, caller_body_idx, v_local, m.insns[cip], true, c_locs, nodes, c_stk) {
                    return false;
                }
            }
            if c_stk.len != 1 { return false; }
            stk.push(c_stk[0]);
            continue;
        }
        if !sparse_eval_step(m, caller_body_idx, v_local, ins, false, no_locs, nodes, stk) {
            return false;
        }
    }
    return true;
}

fn sparse_reach_mask(nodes: const SparseNode[:], root: i32) -> u64 {
    if root < 0 || (root as i64) >= nodes.len { return 0; }
    var mask: u64 = (1 as u64) << (root as u32);
    var i = root;
    while i >= 0 {
        if (mask & ((1 as u64) << (i as u32))) != 0 {
            let n = nodes[i];
            if n.kind == SN_BIN {
                if n.a >= 0 { mask |= (1 as u64) << (n.a as u32); }
                if n.b >= 0 { mask |= (1 as u64) << (n.b as u32); }
            } else if n.kind == SN_EQZ_INV {
                if n.a >= 0 { mask |= (1 as u64) << (n.a as u32); }
            }
        }
        i -= 1;
    }
    return mask;
}

fn sparse_check_traps(nodes: const SparseNode[:], two_keys: bool, k1: i32&, k2: i32&) -> bool {
    let r1 = sparse_reach_mask(nodes, k1);
    let r2 = if two_keys { sparse_reach_mask(nodes, k2) } else { 0 };
    let r_all = r1 | r2;
    // A callee can reuse a local on both sides of successive binary
    // operations. Bound the expanded expression tree as well as the DAG.
    var cost: i32[48] = [1; 48];
    var n_min: i32[48] = [-1; 48];
    var n_max: i32[48] = [-1; 48];
    var t1_min: i32 = -1;
    var t1_max: i32 = -1;
    var t2_min: i32 = -1;
    var t2_max: i32 = -1;
    var t1_mask: u64 = 0;
    var t2_mask: u64 = 0;
    for i in 0..nodes.len {
        let bit = (1 as u64) << (i as u32);
        let nd = nodes[i];
        let ii = i as! i32;
        if nd.traps {
            if (r_all & bit) == 0 { return false; }
            if (r1 & bit) != 0 {
                if t1_min < 0 { t1_min = ii; }
                t1_max = ii;
                t1_mask |= bit;
            }
            if (r2 & bit) != 0 {
                if t2_min < 0 { t2_min = ii; }
                t2_max = ii;
                t2_mask |= bit;
            }
        }
        if (r_all & bit) == 0 { continue; }
        var lo: i32 = if nd.traps { ii } else { -1 };
        var hi: i32 = lo;
        if nd.kind == SN_BIN {
            cost[i] += cost[nd.a] + cost[nd.b];
            if cost[i] > 128 { return false; }
            let la_min = n_min[nd.a];
            let la_max = n_max[nd.a];
            let rb_min = n_min[nd.b];
            let rb_max = n_max[nd.b];
            // sparse_emit_node evaluates `n.a` before `n.b`: reject if `n.a` can trap
            // after (or at) a trap in `n.b` (prevents inverting trap order via callee locals).
            if la_max >= 0 && rb_min >= 0 && la_max >= rb_min { return false; }
            if la_min >= 0 && (lo < 0 || la_min < lo) { lo = la_min; }
            if rb_min >= 0 && (lo < 0 || rb_min < lo) { lo = rb_min; }
            if la_max > hi { hi = la_max; }
            if rb_max > hi { hi = rb_max; }
        } else if nd.kind == SN_EQZ_INV {
            cost[i] += cost[nd.a];
            if cost[i] > 128 { return false; }
            if n_min[nd.a] >= 0 { lo = n_min[nd.a]; }
            if n_max[nd.a] > hi { hi = n_max[nd.a]; }
        }
        n_min[i] = lo;
        n_max[i] = hi;
    }
    if !two_keys || t1_mask == 0 || t2_mask == 0 { return true; }
    if t1_max < t2_min || (t2_mask & ~t1_mask) == 0 { return true; }
    if t2_max < t1_min || (t1_mask & ~t2_mask) == 0 {
        let tmp = k1; k1 = k2; k2 = tmp;
        return true;
    }
    return false;
}

fn sparse_find_matching_end(m: const wdec::Module&, open_ip: i64, body_end: i64, saw_else: bool&) -> i64 {
    saw_else = false;
    var depth: i64 = 1;
    var ip = open_ip + 1;
    while ip < body_end {
        let op = m.insns[ip].opcode;
        if op == 0x02 || op == 0x03 || op == 0x04 || op == 0x1F {
            depth += 1;
        } else if op == 0x05 {
            if depth == 1 { saw_else = true; }
        } else if op == 0x0B {
            depth -= 1;
            if depth == 0 { return ip; }
        }
        ip += 1;
    }
    return -1;
}

fn sparse_check_body_safe(
    m: const wdec::Module&,
    body_start: i64,
    body_end: i64,
    v_local: u32,
    limit_is_const: bool,
    limit_local: u32,
    nodes: const SparseNode[:],
    reach_all: u64,
) -> bool {
    var depth: i64 = 0;
    for ip in body_start..body_end {
        let ins = m.insns[ip];
        let op = ins.opcode;
        if op == 0x1F || (op >= 0xE0 && op <= 0xE6) { return false; }
        if op == 0x02 || op == 0x03 || op == 0x04 {
            depth += 1;
        } else if op == 0x0B {
            depth -= 1;
            if depth < 0 { return false; }
        } else if op == 0x0C || op == 0x0D || op == 0xD5 || op == 0xD6 || op == 0xFB18 || op == 0xFB19 {
            // Depth `depth + 1` targets `loop @2` (bypassing `v += 1`).
            if (ins.a as i64) == depth + 1 { return false; }
        } else if op == 0x0E {
            if (ins.b as i64) == depth + 1 { return false; }
            let n_tbl = wdec::pool_len(ins);
            for k in 0..n_tbl {
                if (m.u32_pool[wdec::pool_start(ins) + k] as i64) == depth + 1 { return false; }
            }
        } else if op == 0x21 || op == 0x22 {
            let dst = ins.a;
            if dst == v_local { return false; }
            if !limit_is_const && dst == limit_local { return false; }
            for ni in 0..nodes.len {
                if (reach_all & ((1 as u64) << (ni as u32))) != 0
                    && nodes[ni].kind == SN_LOCAL && nodes[ni].val == dst {
                    return false;
                }
            }
        }
    }
    return depth == 0;
}

fn sparse_try_match_at(
    m: const wdec::Module&,
    body_idx: i64,
    blk_ip: i64,
    fn_start: i64,
    fn_end: i64,
    out: SparsePlanSet&,
) -> bool {
    if blk_ip + 12 >= fn_end { return false; }
    if m.insns[blk_ip].opcode != 0x02 || (m.insns[blk_ip].u64_val as! i64) != -64 { return false; }
    if m.insns[blk_ip + 1].opcode != 0x03 || (m.insns[blk_ip + 1].u64_val as! i64) != -64 { return false; }

    // Bound the lookahead even for deeply nested nonmatching loops.
    if m.insns[blk_ip + 5].opcode != 0x0D || m.insns[blk_ip + 5].a != 1 { return false; }
    var dummy_else = false;
    let bound = if fn_end - blk_ip > 2048 { blk_ip + 2048 } else { fn_end };
    let end_loop = sparse_find_matching_end(m, blk_ip + 1, bound, dummy_else);
    if end_loop < 0 || end_loop + 1 >= fn_end || m.insns[end_loop + 1].opcode != 0x0B { return false; }
    let end_blk = end_loop + 1;
    if end_loop - blk_ip < 12 { return false; }

    // Top-of-loop unsigned exit guard: `v >=u limit -> br_if 1` or `limit <=u v -> br_if 1`.
    let p = blk_ip + 2;
    let cmp_op = m.insns[p + 2].opcode;
    var v_local: u32 = 0;
    var limit_is_const = false;
    var limit_local: u32 = 0;
    var limit_const: u32 = 0;
    if cmp_op == 0x4F {
        if m.insns[p].opcode != 0x20 { return false; }
        v_local = m.insns[p].a;
        if m.insns[p + 1].opcode == 0x20 { limit_local = m.insns[p + 1].a; }
        else if m.insns[p + 1].opcode == 0x41 { limit_is_const = true; limit_const = m.insns[p + 1].a; }
        else { return false; }
    } else if cmp_op == 0x4D {
        if m.insns[p + 1].opcode != 0x20 { return false; }
        v_local = m.insns[p + 1].a;
        if m.insns[p].opcode == 0x20 { limit_local = m.insns[p].a; }
        else if m.insns[p].opcode == 0x41 { limit_is_const = true; limit_const = m.insns[p].a; }
        else { return false; }
    } else {
        return false;
    }
    if !sparse_local_is_i32(m, body_idx, v_local) { return false; }
    if !limit_is_const && (limit_local == v_local || !sparse_local_is_i32(m, body_idx, limit_local)) { return false; }

    // Bottom latch: `v = v + 1; br 0`.
    let latch_ip = end_loop - 5;
    if latch_ip <= blk_ip + 7 { return false; }
    if m.insns[latch_ip + 4].opcode != 0x0C || m.insns[latch_ip + 4].a != 0 { return false; }
    if m.insns[latch_ip + 3].opcode != 0x21 || m.insns[latch_ip + 3].a != v_local { return false; }
    if m.insns[latch_ip + 2].opcode != 0x6A { return false; }
    let l0 = m.insns[latch_ip];
    let l1 = m.insns[latch_ip + 1];
    let step_ok = (l0.opcode == 0x20 && l0.a == v_local && l1.opcode == 0x41 && l1.a == 1)
               || (l1.opcode == 0x20 && l1.a == v_local && l0.opcode == 0x41 && l0.a == 1);
    if !step_ok { return false; }

    let p_filter = blk_ip + 6;
    let inner_end = latch_ip - 1;
    if inner_end <= p_filter || m.insns[inner_end].opcode != 0x0B { return false; }

    var filter_start: i64 = 0;
    var filter_end: i64 = 0;
    var body_start: i64 = 0;
    var expect_neg = false;

    if m.insns[p_filter].opcode == 0x02 && (m.insns[p_filter].u64_val as! i64) == -64 {
        // Shape 2: `block { <neg_filter>; br_if 0; <match_body> }`.
        var se = false;
        if sparse_find_matching_end(m, p_filter, latch_ip, se) != inner_end { return false; }
        var br_ip: i64 = -1;
        var q = p_filter + 1;
        while q < inner_end {
            let op = m.insns[q].opcode;
            if op == 0x0D && m.insns[q].a == 0 { br_ip = q; break; }
            if op == 0x02 || op == 0x03 || op == 0x04 || op == 0x05 || op == 0x0B
                || op == 0x0C || op == 0x0D || op == 0x0E || op == 0x0F || op == 0x1F { return false; }
            q += 1;
        }
        if br_ip <= p_filter + 1 { return false; }
        filter_start = p_filter + 1;
        filter_end = br_ip;
        body_start = br_ip + 1;
        expect_neg = true;
    } else {
        // Shape 1: `<pos_filter>; if (void) { <match_body> }`.
        var if_ip: i64 = -1;
        var q = p_filter;
        while q < inner_end {
            let op = m.insns[q].opcode;
            if op == 0x04 { if_ip = q; break; }
            if op == 0x02 || op == 0x03 || op == 0x05 || op == 0x0B
                || op == 0x0C || op == 0x0D || op == 0x0E || op == 0x0F || op == 0x1F { return false; }
            q += 1;
        }
        if if_ip <= p_filter || (m.insns[if_ip].u64_val as! i64) != -64 { return false; }
        var saw_else = false;
        if sparse_find_matching_end(m, if_ip, latch_ip, saw_else) != inner_end || saw_else { return false; }
        filter_start = p_filter;
        filter_end = if_ip;
        body_start = if_ip + 1;
        expect_neg = false;
    }

    var tmp_nodes: SparseNode[>..] = [];
    var stk: i32[>..] = [];
    if !sparse_eval_filter(m, body_idx, v_local, filter_start, filter_end, tmp_nodes, stk) {
        return false;
    }
    if stk.len != 1 { return false; }
    let root = tmp_nodes[stk[0]];
    var two_keys = false;
    var k1: i32 = -1;
    var k2: i32 = -1;
    if expect_neg {
        if root.kind == SN_NE { k1 = root.a; }
        else if root.kind == SN_AND2_NE { two_keys = true; k1 = root.a; k2 = root.b; }
        else { return false; }
    } else {
        if root.kind == SN_EQ { k1 = root.a; }
        else if root.kind == SN_OR2 { two_keys = true; k1 = root.a; k2 = root.b; }
        else { return false; }
    }
    if !sparse_check_traps(tmp_nodes, two_keys, k1, k2) { return false; }
    let reach_all = sparse_reach_mask(tmp_nodes, k1) | (if two_keys { sparse_reach_mask(tmp_nodes, k2) } else { 0 });
    if !sparse_check_body_safe(m, body_start, inner_end, v_local, limit_is_const, limit_local, tmp_nodes, reach_all) {
        return false;
    }

    let init_known_zero = blk_ip >= fn_start + 2
        && m.insns[blk_ip - 2].opcode == 0x41 && m.insns[blk_ip - 2].a == 0
        && m.insns[blk_ip - 1].opcode == 0x21 && m.insns[blk_ip - 1].a == v_local;

    let base = out.nodes.len as! i32;
    for n in tmp_nodes { out.nodes.push(n); }
    out.plans.push(SparseLoopPlan {
        blk_ip: blk_ip,
        body_start: body_start,
        body_end: inner_end,
        end_blk: end_blk,
        v_local: v_local,
        limit_is_const: limit_is_const,
        limit_local: limit_local,
        limit_const: limit_const,
        init_known_zero: init_known_zero,
        two_keys: two_keys,
        k1_node: k1,
        k2_node: k2,
        nodes_start: base,
        nodes_len: tmp_nodes.len as! i32,
    });
    return true;
}

fn sparse_analyze_func(m: const wdec::Module&, body_idx: i64, out: SparsePlanSet&, block_loop_ips: const i64[:] = [], use_hint: bool = false) {
    let body = m.bodies[body_idx];
    let fn_start = body.insns_start;
    let fn_end = fn_start + body.insns_len;
    if use_hint {
        if block_loop_ips.len == 0 { return; }
        var end_stack: i64[>..] = [];
        var min_ip = fn_start;
        for ip in block_loop_ips {
            if ip < min_ip || ip + 1 >= fn_end { continue; }
            while end_stack.len > 0 && ip > end_stack[end_stack.len - 1] {
                let _ = end_stack.pop();
            }
            if (end_stack.len as i32) < SPARSE_MAX_DEPTH && out.plans.len < 16 {
                if sparse_try_match_at(m, body_idx, ip, fn_start, fn_end, out) {
                    let p = out.plans[out.plans.len - 1];
                    end_stack.push(p.end_blk);
                    let d = end_stack.len as! i32;
                    if d > out.max_depth { out.max_depth = d; }
                    min_ip = p.body_start;
                }
            }
        }
        return;
    }
    var ip = fn_start;
    var end_stack: i64[>..] = [];
    while ip + 1 < fn_end {
        while end_stack.len > 0 && ip > end_stack[end_stack.len - 1] {
            let _ = end_stack.pop();
        }
        if m.insns[ip].opcode == 0x02 && m.insns[ip + 1].opcode == 0x03 {
            if (end_stack.len as i32) < SPARSE_MAX_DEPTH && out.plans.len < 16 {
                if sparse_try_match_at(m, body_idx, ip, fn_start, fn_end, out) {
                    let p = out.plans[out.plans.len - 1];
                    end_stack.push(p.end_blk);
                    let d = end_stack.len as! i32;
                    if d > out.max_depth { out.max_depth = d; }
                    ip = p.body_start;
                    continue;
                }
            }
        }
        ip += 1;
    }
}

fn sparse_find_plan(set: const SparsePlanSet&, blk_ip: i64) -> i32 {
    for i in 0..set.plans.len {
        if set.plans[i].blk_ip == blk_ip { return i as! i32; }
    }
    return -1;
}

fn sparse_load_local32(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], dst: u8, idx: u32, rdi_disp: i32 = 0, r11_disp: i32 = 0) {
    let lr = vs.local_reg[idx];
    if lr >= 0 {
        let r = lr as! u8;
        if r == RDI && rdi_disp != 0 { x64_mov_rm(a, false, dst, RBP, rdi_disp); }
        else if r == R11 && r11_disp != 0 { x64_mov_rm(a, false, dst, RBP, r11_disp); }
        else if dst != r { x64_mov_rr(a, false, dst, r); }
    } else {
        x64_mov_rm(a, false, dst, RBP, vs_ldisp(vs, offsets, idx));
    }
}

fn sparse_store_local32(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], idx: u32, src: u8, rdi_disp: i32 = 0, r11_disp: i32 = 0) {
    let lr = vs.local_reg[idx];
    if lr >= 0 {
        let r = lr as! u8;
        if r == RDI && rdi_disp != 0 { x64_mov_mr(a, true, RBP, rdi_disp, src); }
        else if r == R11 && r11_disp != 0 { x64_mov_mr(a, true, RBP, r11_disp, src); }
        else if r != src { x64_mov_rr(a, false, r, src); }
    } else {
        x64_mov_mr(a, true, RBP, vs_ldisp(vs, offsets, idx), src);
    }
}

fn sparse_load_limit32(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], dst: u8, plan: const SparseLoopPlan&, rdi_disp: i32 = 0, r11_disp: i32 = 0) {
    if plan.limit_is_const {
        x64_mov_ri_opt(a, false, dst, plan.limit_const as u64);
    } else {
        sparse_load_local32(a, vs, offsets, dst, plan.limit_local, rdi_disp, r11_disp);
    }
}

fn sparse_limit_reg(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], plan: const SparseLoopPlan&, scratch: u8 = R11, rdi_disp: i32 = 0, r11_disp: i32 = 0) -> u8 {
    if !plan.limit_is_const {
        let lr = vs.local_reg[plan.limit_local];
        if lr >= 0 {
            let r = lr as! u8;
            if (r != RDI || rdi_disp == 0) && (r != R11 || r11_disp == 0) { return r; }
        }
    }
    sparse_load_limit32(a, vs, offsets, scratch, plan, rdi_disp, r11_disp);
    return scratch;
}

fn sparse_store_limit_to_v(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], plan: const SparseLoopPlan&) {
    if !plan.limit_is_const {
        let lim_r = vs.local_reg[plan.limit_local];
        if lim_r >= 0 {
            sparse_store_local32(a, vs, offsets, plan.v_local, lim_r as! u8);
            return;
        }
    }
    sparse_load_limit32(a, vs, offsets, RAX, plan);
    sparse_store_local32(a, vs, offsets, plan.v_local, RAX);
}

// Evaluate node `idx` into EAX (zero-extended to RAX).
// Preserves RDI, R11, all pinned registers, and all runtime fixed registers.
recursive fn sparse_emit_node(
    a: X64Asm&,
    vs: const X64VState&,
    offsets: const i32[:],
    nodes: const SparseNode[:],
    idx: i32,
    plan: const SparseLoopPlan&,
    traps: X64Traps,
    rdi_disp: i32 = 0,
    r11_disp: i32 = 0,
) {
    let n = nodes[idx];
    if n.kind == SN_CONST {
        x64_mov_ri_opt(a, false, RAX, n.val as u64);
        return;
    }
    if n.kind == SN_LOCAL {
        sparse_load_local32(a, vs, offsets, RAX, n.val, rdi_disp, r11_disp);
        return;
    }
    if n.kind == SN_EQZ_INV {
        sparse_emit_node(a, vs, offsets, nodes, n.a, plan, traps, rdi_disp, r11_disp);
        x64_test_rr(a, false, RAX, RAX);
        x64_setcc(a, CC_E, RAX);
        x64_movzx_r8(a, RAX, RAX);
        return;
    }
    // SN_BIN
    let rn = nodes[n.b];
    let op = n.op;
    if rn.kind == SN_CONST {
        sparse_emit_node(a, vs, offsets, nodes, n.a, plan, traps, rdi_disp, r11_disp);
        let imm = rn.val as! i32;
        if op == 0x6A { if imm != 0 { x64_add_ri(a, false, RAX, imm); } return; }
        if op == 0x6B { if imm != 0 { x64_sub_ri(a, false, RAX, imm); } return; }
        if op == 0x6C { x64_imul_rri(a, false, RAX, RAX, imm); return; }
        if op == 0x71 { x64_alu_ri(a, false, 4, RAX, imm); return; }
        if op == 0x72 { x64_alu_ri(a, false, 1, RAX, imm); return; }
        if op == 0x73 { x64_alu_ri(a, false, 6, RAX, imm); return; }
        if op >= 0x74 && op <= 0x78 {
            let sh = (rn.val & 31) as u8;
            if sh != 0 {
                let sub: u8 = if op == 0x74 { 4 } else if op == 0x75 { 7 } else if op == 0x76 { 5 } else if op == 0x77 { 0 } else { 1 };
                x64_shift_imm(a, false, sub, RAX, sh);
            }
            return;
        }
        x64_mov_ri_opt(a, false, RCX, rn.val as u64);
    } else if rn.kind == SN_LOCAL {
        sparse_emit_node(a, vs, offsets, nodes, n.a, plan, traps, rdi_disp, r11_disp);
        sparse_load_local32(a, vs, offsets, RCX, rn.val, rdi_disp, r11_disp);
    } else {
        sparse_emit_node(a, vs, offsets, nodes, n.a, plan, traps, rdi_disp, r11_disp);
        x64_push(a, RAX);
        sparse_emit_node(a, vs, offsets, nodes, n.b, plan, traps, rdi_disp, r11_disp);
        x64_mov_rr(a, false, RCX, RAX);
        x64_pop(a, RAX);
    }

    if op == 0x6A { x64_add_rr(a, false, RAX, RCX); return; }
    if op == 0x6B { x64_sub_rr(a, false, RAX, RCX); return; }
    if op == 0x6C { x64_imul_rr(a, false, RAX, RCX); return; }
    if op == 0x71 { x64_and_rr(a, false, RAX, RCX); return; }
    if op == 0x72 { x64_or_rr(a, false, RAX, RCX); return; }
    if op == 0x73 { x64_xor_rr(a, false, RAX, RCX); return; }
    if op == 0x74 { x64_shift_cl(a, false, 4, RAX); return; }
    if op == 0x75 { x64_shift_cl(a, false, 7, RAX); return; }
    if op == 0x76 { x64_shift_cl(a, false, 5, RAX); return; }
    if op == 0x77 { x64_shift_cl(a, false, 0, RAX); return; }
    if op == 0x78 { x64_shift_cl(a, false, 1, RAX); return; }

    // Entry check `init <u limit` already proved `limit >= 1`.
    let rhs_nonzero = (rn.kind == SN_CONST && rn.val != 0)
        || (!plan.limit_is_const && rn.kind == SN_LOCAL && rn.val == plan.limit_local);
    if !rhs_nonzero {
        x64_test_rr(a, false, RCX, RCX);
        x64_jcc(a, CC_E, traps.divide);
    }
    if op == 0x6E || op == 0x70 {
        // Sparse neighbors often wrap at most once. Subtracting one
        // divisor preserves the remainder even on the slow path.
        let done = x64_new_label(a);
        if op == 0x70 {
            x64_cmp_rr(a, false, RAX, RCX);
            x64_jcc(a, CC_B, done);
            x64_sub_rr(a, false, RAX, RCX);
            x64_cmp_rr(a, false, RAX, RCX);
            x64_jcc(a, CC_B, done);
        }
        x64_xor_rr(a, false, RDX, RDX);
        x64_div(a, false, RCX);
        if op == 0x70 { x64_mov_rr(a, false, RAX, RDX); }
        x64_bind(a, done);
    } else {
        let l_go = x64_new_label(a);
        let l_done = x64_new_label(a);
        x64_cmp_ri(a, false, RCX, -1);
        x64_jcc(a, CC_NE, l_go);
        x64_mov_ri32(a, RDX, 0x80000000);
        x64_cmp_rr(a, false, RAX, RDX);
        x64_jcc(a, CC_NE, l_go);
        if op == 0x6D {
            x64_jmp(a, traps.overflow);
        } else {
            x64_xor_rr(a, false, RAX, RAX);
            x64_jmp(a, l_done);
        }
        x64_bind(a, l_go);
        x64_cdq(a);
        x64_idiv(a, false, RCX);
        if op == 0x6F { x64_mov_rr(a, false, RAX, RDX); }
        x64_bind(a, l_done);
    }
}

fn sparse_emit_enter(
    a: X64Asm&,
    vs: X64VState&,
    offsets: const i32[:],
    set: const SparsePlanSet&,
    plan_idx: i32,
    slot_base_disp: i32,
    depth: i32,
    traps: X64Traps,
    blocks: X64Block[>..<]&,
    active: ActiveSparseLoop[>..]&,
) -> i64 {
    let plan = set.plans[plan_idx];
    let nodes = set.nodes[plan.nodes_start..plan.nodes_start + plan.nodes_len];
    let sec_disp = slot_base_disp - depth * 32;
    let k1_disp = sec_disp - 8;
    let rdi_disp = if (vs.pinned_mask & vs_reg_bit(RDI)) != 0 { sec_disp - 16 } else { 0 };
    let r11_disp = if (vs.pinned_mask & vs_reg_bit(R11)) != 0 { sec_disp - 24 } else { 0 };

    vs_flush(a, vs, offsets, false);
    vs_vcache_clear(vs);
    vs_gpcache_clear(vs);

    let body_lbl = x64_new_label(a);
    let latch_lbl = x64_new_label(a);
    let normal_exit_lbl = x64_new_label(a);
    let exit_lbl = x64_new_label(a);
    let has_saved = rdi_disp != 0 || r11_disp != 0;
    let early_exit_lbl = if has_saved { x64_new_label(a) } else { exit_lbl };
    let early_normal_lbl = if has_saved { x64_new_label(a) } else { normal_exit_lbl };

    if rdi_disp != 0 { x64_mov_mr(a, true, RBP, rdi_disp, RDI); }
    if r11_disp != 0 { x64_mov_mr(a, true, RBP, r11_disp, R11); }

    // 1. Entry guard `init <u limit`: when false, exit immediately with `v == init`
    //    and without evaluating `k1`/`k2` (preserves exact trap semantics).
    let lim_r = sparse_limit_reg(a, vs, offsets, plan, R11, rdi_disp, r11_disp);
    if plan.init_known_zero {
        if plan.limit_is_const {
            if plan.limit_const == 0 { x64_jmp(a, early_exit_lbl); }
        } else {
            x64_test_rr(a, false, lim_r, lim_r);
            x64_jcc(a, CC_E, early_exit_lbl);
        }
    } else {
        sparse_load_local32(a, vs, offsets, RDI, plan.v_local, rdi_disp, r11_disp);
        x64_cmp_rr(a, false, RDI, lim_r);
        x64_jcc(a, CC_AE, early_exit_lbl);
    }

    // 2. Evaluate key(s) and narrow to ascending matching indices in `[init, limit)`.
    if !plan.two_keys {
        sparse_emit_node(a, vs, offsets, nodes, plan.k1_node, plan, traps, rdi_disp, r11_disp);
        if !plan.init_known_zero {
            x64_cmp_rr(a, false, RAX, RDI);
            x64_cmovcc(a, false, CC_B, RAX, lim_r);
        }
        x64_cmp_rr(a, false, RAX, lim_r);
        x64_jcc(a, CC_AE, early_normal_lbl);
        sparse_store_local32(a, vs, offsets, plan.v_local, RAX, rdi_disp, r11_disp);
    } else {
        sparse_emit_node(a, vs, offsets, nodes, plan.k1_node, plan, traps, rdi_disp, r11_disp);
        if plan.init_known_zero {
            x64_mov_rr(a, false, RDI, RAX);
        } else {
            x64_mov_mr(a, true, RBP, k1_disp, RAX);
        }
        sparse_emit_node(a, vs, offsets, nodes, plan.k2_node, plan, traps, rdi_disp, r11_disp);
        if plan.init_known_zero {
            x64_mov_rr(a, false, RCX, RDI);
        } else {
            x64_mov_rm(a, false, RCX, RBP, k1_disp);
        }
        // RCX = k1, EAX = k2, lim_r = limit (and EDI = init when !init_known_zero).
        // Sort unsigned: EDX = lo = min_u(k1, k2), ECX = hi = max_u(k1, k2).
        x64_cmp_rr(a, false, RCX, RAX);
        x64_mov_rr(a, false, RDX, RAX);
        x64_cmovcc(a, false, CC_B, RDX, RCX);
        x64_cmovcc(a, false, CC_B, RCX, RAX);
        // Deduplicate: EAX = second_cand = (hi != lo) ? hi : limit.
        x64_mov_rr(a, false, RAX, RCX);
        x64_cmp_rr(a, false, RCX, RDX);
        x64_cmovcc(a, false, CC_E, RAX, lim_r);
        if !plan.init_known_zero {
            // Filter `<u init`:
            //   hi_or_lim = (hi >=u init) ? hi : limit
            //   first     = (lo >=u init) ? lo : hi_or_lim
            //   second    = (lo >=u init) ? second_cand : limit
            x64_cmp_rr(a, false, RCX, RDI);
            x64_cmovcc(a, false, CC_B, RCX, lim_r);
            x64_cmp_rr(a, false, RDX, RDI);
            x64_cmovcc(a, false, CC_B, RDX, RCX);
            x64_cmovcc(a, false, CC_B, RAX, lim_r);
        }
        x64_cmp_rr(a, false, RDX, lim_r);
        x64_jcc(a, CC_AE, early_normal_lbl);
        sparse_store_local32(a, vs, offsets, plan.v_local, RDX, rdi_disp, r11_disp);
        x64_mov_mr(a, true, RBP, sec_disp, RAX);
    }

    if has_saved {
        if rdi_disp != 0 { x64_mov_rm(a, true, RDI, RBP, rdi_disp); }
        if r11_disp != 0 { x64_mov_rm(a, true, R11, RBP, r11_disp); }
        x64_jmp(a, body_lbl);
        x64_bind(a, early_exit_lbl);
        if rdi_disp != 0 { x64_mov_rm(a, true, RDI, RBP, rdi_disp); }
        if r11_disp != 0 { x64_mov_rm(a, true, R11, RBP, r11_disp); }
        x64_jmp(a, exit_lbl);
        x64_bind(a, early_normal_lbl);
        if rdi_disp != 0 { x64_mov_rm(a, true, RDI, RBP, rdi_disp); }
        if r11_disp != 0 { x64_mov_rm(a, true, R11, RBP, r11_disp); }
        x64_jmp(a, normal_exit_lbl);
    }
    x64_bind(a, body_lbl);

    // Keep exact 3-level Wasm block nesting (`block @1`, `loop @2`, `if/block @3`)
    // so every `br` inside `<match_body>` resolves to the right target.
    blocks.push(X64Block { opcode: 0x02, start_lbl: -1, else_lbl: -1, end_lbl: exit_lbl, arity: 0, is_loop: false });
    blocks.push(X64Block { opcode: 0x03, start_lbl: body_lbl, else_lbl: -1, end_lbl: exit_lbl, arity: 0, is_loop: true });
    blocks.push(X64Block { opcode: 0x04, start_lbl: -1, else_lbl: -1, end_lbl: latch_lbl, arity: 0, is_loop: false });
    vs_enter_block(vs, false);
    vs_enter_block(vs, true, plan.blk_ip + 1);
    vs_enter_block(vs, false);
    vs_bound_kill(vs, plan.v_local);

    active.push(ActiveSparseLoop {
        plan_idx: plan_idx,
        body_lbl: body_lbl,
        latch_lbl: latch_lbl,
        normal_exit_lbl: normal_exit_lbl,
        exit_lbl: exit_lbl,
        sec_disp: sec_disp,
    });
    return plan.body_start;
}

fn sparse_emit_latch(
    a: X64Asm&,
    vs: X64VState&,
    offsets: const i32[:],
    set: const SparsePlanSet&,
    blocks: X64Block[>..<]&,
    active: ActiveSparseLoop[>..]&,
) -> i64 {
    let act = active.pop();
    let plan = set.plans[act.plan_idx];

    vs_flush(a, vs, offsets, true);
    vs_vcache_clear(vs);
    vs_gpcache_clear(vs);

    x64_bind(a, act.latch_lbl);
    let _ = blocks.pop();
    let _ = blocks.pop();
    let _ = blocks.pop();
    vs_on_end(vs);
    vs_on_end(vs);
    vs_on_end(vs);

    if plan.two_keys {
        x64_mov_rm(a, false, RAX, RBP, act.sec_disp);
        let lim_r = sparse_limit_reg(a, vs, offsets, plan, RCX);
        x64_cmp_rr(a, false, RAX, lim_r);
        x64_jcc(a, CC_AE, act.normal_exit_lbl);
        sparse_store_local32(a, vs, offsets, plan.v_local, RAX);
        x64_mov_mr(a, true, RBP, act.sec_disp, lim_r);
        x64_jmp(a, act.body_lbl);
    }

    x64_bind(a, act.normal_exit_lbl);
    sparse_store_limit_to_v(a, vs, offsets, plan);
    x64_bind(a, act.exit_lbl);
    vs_bound_kill(vs, plan.v_local);
    return plan.end_blk + 1;
}
