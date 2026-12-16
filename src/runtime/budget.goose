namespace wrt;

import os;
import dictionary;
import types.error;
import runtime.store;
import decode.module;
import types.types;
import runtime.numeric;

// Command and server budgets belong to a Store. Re-entry through a host
// function (including canonical realloc) must debit the same balance.
fn set_execution_limits(s: Store&, limits: ExecutionLimits) {
    s.budget = limits;
    // The clock owns this word until the Store unregisters. Published
    // native frames continue to point at it across budget updates.
    if s.native_epoch_node != 0 { s.budget.interrupt_word = s.native_epoch_node; }
    s.budget_active = limits.has_fuel || limits.timeout_ns >= 0;
    s.epoch_deadline = -1;
    if limits.timeout_ns >= 0 {
        let now = clock_ns();
        let max: i64 = 9223372036854775807;
        s.epoch_deadline = if limits.timeout_ns > max-now { max } else { now+limits.timeout_ns };
    }
}

fn charge(s: Store&, cost: u64) -> wtype::Error {
    if s.epoch_deadline >= 0 && clock_ns() >= s.epoch_deadline {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit,"execution interrupted");
    }
    if s.budget.has_fuel {
        if cost > s.budget.fuel {
            s.budget.fuel = 0;
            return wtype::err_new(wtype::ErrorKind.ResourceLimit,"out of fuel");
        }
        s.budget.fuel -= cost;
    }
    return wtype::err_ok();
}

fn immediate_op(op: u16) -> bool {
    return (op >= 0x46 && op <= 0x4f) || (op >= 0x51 && op <= 0x5a)
        || (op >= 0x6a && op <= 0x78) || (op >= 0x7c && op <= 0x8a);
}

// Only fold control regions proven to contain straight-line code.
// In particular an indirect call, a tail call or any kind of branch
// must never let a recursive call or a back edge escape metering.
fn straight_line(eng: const Engine&, start: i64, end: i64) -> bool {
    for ip in start..end {
        let op = eng.pool.insns[ip].opcode;
        if op != 1 && (op < 0x1a || op == 0x1f || op > 0xc4) { return false; }
    }
    return true;
}

fn inline_leaf(eng: const Engine&, mid: i64, f: u32) -> i64 {
    let me = eng.modules[mid];
    if f < me.imported_funcs { return -1; }
    let bi = me.bodies_start+(f-me.imported_funcs);
    let b = eng.pool.bodies[bi];
    if b.insns_len > 33 || !straight_line(eng,b.insns_start,b.insns_start+b.insns_len-1) { return -1; }
    return bi;
}

// A small, validated i32 initializer can be folded at compilation even
// when it uses extended-const arithmetic. Never assume an import's value.
fn literal_i32(eng: const Engine&, expr: wdec::ExprSpan) -> u32, bool {
    if expr.len < 2 || expr.len > 32 { return 0,false; }
    var stack: u32[32] = [0;32];
    var sp: i64 = 0;
    for ip in expr.start..expr.start+expr.len-1 {
        let ins = eng.pool.insns[ip];
        if ins.opcode == 0x41 { stack[sp] = ins.a; sp += 1; }
        else if ins.opcode >= 0x6a && ins.opcode <= 0x6c && sp >= 2 {
            sp -= 1;
            let x = stack[sp-1];
            let y = stack[sp];
            stack[sp-1] = if ins.opcode == 0x6a { x+y } else if ins.opcode == 0x6b { x-y } else { x*y };
        } else { return 0,false; }
    }
    return stack[0],sp == 1;
}

// A literal slot in a private, untouched table can resolve to a direct
// leaf at compile time. Reject unresolved, mutable or escaping slots.
fn static_leaf_slot(eng: const Engine&, mid: i64, ip: i64, slot: u32) -> i64 {
    let me = eng.modules[mid];
    let call = eng.pool.insns[ip];
    let table = call.b;
    if table < me.imported_tables || me.insns_len+me.exports_len+me.elements_len > 4096 { return -1; }
    let decl = eng.pool.tables[me.tables_start+(table-me.imported_tables)];
    if decl.has_init || decl.ty.index_type != wtype::IndexType.I32 || slot >= decl.ty.limits.min { return -1; }
    let ty = eng.pool.subtypes[me.subtypes_start+call.a];
    if ty.len1 != 0 || ty.len2 != 1 { return -1; }
    for i in me.exports_start..me.exports_start+me.exports_len {
        let ex = eng.pool.exports[i];
        if ex.kind == wtype::ExternalKind.Table && ex.index == table { return -1; }
    }
    for i in me.insns_start..me.insns_start+me.insns_len {
        let op = eng.pool.insns[i].opcode;
        if op == 0x26 || (op >= 0xfc0c && op <= 0xfc11) { return -1; }
    }
    var target: i64 = -1;
    for i in me.elements_start..me.elements_start+me.elements_len {
        let el = eng.pool.elements[i];
        if el.mode != wdec::SegmentModeKind.Active || el.table_idx != table { continue; }
        let base, known = literal_i32(eng,el.offset_expr);
        if !known { return -1; }
        if slot < base || slot-base >= el.items_len { continue; }
        let item = eng.pool.elem_exprs[el.items_start+(slot-base)];
        if item.len != 2 || eng.pool.insns[item.start].opcode != 0xd2 { return -1; }
        target = eng.pool.insns[item.start].a;
    }
    if target < 0 || target < me.imported_funcs || eng.pool.functions[me.functions_start+target-me.imported_funcs] != call.a { return -1; }
    return inline_leaf(eng,mid,target as u32);
}

// Limit partial evaluation to small modules. A mutable global is
// constant only when it is private and no function can write it.
fn constant_i32(eng: const Engine&, mid: i64, ip: i64) -> u32, bool {
    let ins = eng.pool.insns[ip];
    if ins.opcode == 0x41 { return ins.a,true; }
    let me = eng.modules[mid];
    if ins.opcode != 0x23 || ins.a < me.imported_globals || me.insns_len+me.exports_len > 4096 { return 0,false; }
    let init = eng.pool.globals[me.globals_start+(ins.a-me.imported_globals)].init;
    let v,known = literal_i32(eng,init);
    if !known { return 0,false; }
    for i in me.exports_start..me.exports_start+me.exports_len {
        let ex = eng.pool.exports[i];
        if ex.kind == wtype::ExternalKind.Global && ex.index == ins.a { return 0,false; }
    }
    for i in me.insns_start..me.insns_start+me.insns_len {
        if eng.pool.insns[i].opcode == 0x24 && eng.pool.insns[i].a == ins.a { return 0,false; }
    }
    return v,true;
}

// Separate the instructions required even for a discarded result from
// those needed only to produce it. A compare can become the terminator
// when its consumer is a branch.
struct CallValue {
    valid: bool = false,
    effects: u64 = 0,
    value: u64 = 0,
    compare: bool = false,
    literal: bool = false,
    bits: u32 = 0,
}

fn nullary_i32(eng: const Engine&, mid: i64, type_id: u32) -> bool {
    let ty = eng.pool.subtypes[eng.modules[mid].subtypes_start+type_id];
    return ty.len1 == 0 && ty.len2 == 1 && eng.pool.val_types[ty.start2].kind == wtype::ValKind.I32;
}

fn leaf_value(eng: const Engine&, mid: i64, bi: i64) -> CallValue {
    let me = eng.modules[mid];
    if bi < 0 || !nullary_i32(eng,mid,eng.pool.functions[me.functions_start+bi-me.bodies_start]) {
        return CallValue {};
    }
    let b = eng.pool.bodies[bi];
    let ip = b.insns_start;
    let first = eng.pool.insns[ip];
    if b.insns_len == 2 && (first.opcode == 0x41 || first.opcode == 0x23) {
        let v,known = constant_i32(eng,mid,ip);
        return CallValue { valid: true,value: 1,literal: known,bits: v,.. };
    }
    if b.insns_len == 3 && first.opcode == 0x41 {
        let load = eng.pool.insns[ip+1];
        let op = load.opcode;
        if (op == 0x28 || (op >= 0x2c && op <= 0x2f)) && load.b >= me.imported_memories {
            let mem = eng.pool.memories[me.memories_start+(load.b-me.imported_memories)];
            let width: u64 = if op == 0x28 { 4 } else if op <= 0x2d { 1 } else { 2 };
            let size = mem.limits.min << mem.page_size_log2;
            if !mem.shared && mem.index_type == wtype::IndexType.I32 && load.u64_val <= size &&
                (first.a as u64)+width <= size-load.u64_val {
                return CallValue { valid: true,value: 2,.. };
            }
        }
    }
    return CallValue {};
}

// Only an immediate selector and a proven local leaf can bypass the
// definition's fuel debit. This proof is shared by the interpreter,
// native code generator and caller's cost calculation.
fn fixed_call_target(eng: const Engine&, mid: i64, ip: i64) -> i64 {
    if ip <= eng.modules[mid].insns_start || eng.pool.insns[ip-1].opcode != 0x41 { return -1; }
    let bi = static_leaf_slot(eng,mid,ip,eng.pool.insns[ip-1].a);
    if bi < 0 || !leaf_value(eng,mid,bi).valid { return -1; }
    let me = eng.modules[mid];
    return bi-me.bodies_start+me.imported_funcs;
}

fn indirect_value(eng: const Engine&, mid: i64, ip: i64) -> CallValue {
    if !nullary_i32(eng,mid,eng.pool.insns[ip].a) { return CallValue {}; }
    let f = fixed_call_target(eng,mid,ip);
    if f >= 0 { return leaf_value(eng,mid,inline_leaf(eng,mid,f as u32)); }
    // Retain the selector and dynamic call even when the value is dead.
    // The target enters through its definition and pays separately.
    return CallValue { valid: true,effects: 2,.. };
}

fn compare_value(v: CallValue, op: u16, rhs: u32) -> CallValue {
    var result = v;
    if v.literal { result.bits = compare_i32(op,v.bits,rhs) as u32; }
    else { result.value += 1; result.compare = true; }
    return result;
}

// Inspect at most one wrapper. Direct callees inside it must be leaves,
// so a recursive path always crosses a metered entry or a dynamic call.
fn direct_value(eng: const Engine&, mid: i64, f: u32) -> CallValue {
    let me = eng.modules[mid];
    if f < me.imported_funcs || !nullary_i32(eng,mid,eng.pool.functions[me.functions_start+(f-me.imported_funcs)]) {
        return CallValue {};
    }
    let bi = me.bodies_start+(f-me.imported_funcs);
    let b = eng.pool.bodies[bi];
    if b.insns_len < 2 || b.insns_len > 5 { return CallValue {}; }
    var ip = b.insns_start;
    let first = eng.pool.insns[ip];
    var v = CallValue {};
    if first.opcode == 0x10 {
        v = leaf_value(eng,mid,inline_leaf(eng,mid,first.a));
        ip += 1;
    } else if first.opcode == 0x41 && eng.pool.insns[ip+1].opcode == 0x11 {
        v = indirect_value(eng,mid,ip+1);
        ip += 2;
    } else { return leaf_value(eng,mid,bi); }
    let end = b.insns_start+b.insns_len-1;
    if !v.valid || ip == end { return v; }
    if ip+2 != end || eng.pool.insns[ip].opcode != 0x41 { return CallValue {}; }
    let op = eng.pool.insns[ip+1].opcode;
    if op < 0x46 || op > 0x4f { return CallValue {}; }
    return compare_value(v,op,eng.pool.insns[ip].a);
}

fn debit_in_caller(eng: const Engine&, mid: i64, f: u32) -> bool {
    return inline_leaf(eng,mid,f) >= 0 || direct_value(eng,mid,f).valid;
}

fn consumed_value(eng: const Engine&, v: CallValue, next: i64, end: i64) -> u64,i64 {
    var at = next;
    var x = v;
    if at+2 <= end && eng.pool.insns[at].opcode == 0x41 {
        let op = eng.pool.insns[at+1].opcode;
        if op >= 0x46 && op <= 0x4f {
            x = compare_value(x,op,eng.pool.insns[at].a);
            at += 2;
        }
    }
    let use_op = eng.pool.insns[at].opcode;
    if use_op == 0x1a { return x.effects,at; }
    if use_op == 0x04 || use_op == 0x0d {
        if x.literal { return x.effects,at; }
        if x.compare { return x.effects+x.value-1,at; }
    }
    return x.effects+x.value,at;
}

fn false_condition(eng: const Engine&, mid: i64, start: i64, ip: i64) -> bool {
    if ip <= start { return false; }
    let op = eng.pool.insns[ip-1].opcode;
    if op >= 0x46 && op <= 0x4f && ip >= start+3 {
        let a, ka = constant_i32(eng,mid,ip-3);
        let b, kb = constant_i32(eng,mid,ip-2);
        return ka && kb && !compare_i32(op,a,b);
    }
    let v, known = constant_i32(eng,mid,ip-1);
    return known && v == 0;
}

// A dead diamond or a never-taken branch can leave an entire region
// empty after CFG cleanup. Loads must be provably in bounds. No call
// except an empty local function and no possible back edge is allowed.
fn dead_region(eng: const Engine&, mid: i64, start: i64, end: i64, entry: bool) -> bool {
    if end-start > 128 { return false; }
    var simplified = false;
    for ip in start..end {
        let ins = eng.pool.insns[ip];
        let op = ins.opcode;
        if op == 0x01 || op == 0x05 || op == 0x0b || op == 0x1a || op == 0x20 || op == 0x23 ||
            (op >= 0x41 && op <= 0x66) || (entry && (op == 0x21 || op == 0x22)) { continue; }
        if op == 0x04 { simplified = true; continue; }
        if op == 0x0d && false_condition(eng,mid,start,ip) { simplified = true; continue; }
        if op == 0x10 {
            let bi = inline_leaf(eng,mid,ins.a);
            if bi < 0 || eng.pool.bodies[bi].insns_len != 1 { return false; }
            simplified = true;
            continue;
        }
        if op == 0x28 && ip > start && eng.pool.insns[ip-1].opcode == 0x41 {
            let me = eng.modules[mid];
            if ins.b < me.imported_memories { return false; }
            let mem = eng.pool.memories[me.memories_start+(ins.b-me.imported_memories)];
            if mem.shared || mem.index_type != wtype::IndexType.I32 { return false; }
            let size = mem.limits.min << mem.page_size_log2;
            if ins.u64_val > size || size-ins.u64_val < (eng.pool.insns[ip-1].a as u64)+4 { return false; }
            continue;
        }
        return false;
    }
    return simplified;
}

// At a direct leaf call with literal integer arguments, propagate
// constantness through the callee's register aliases. Charge dynamic
// operations and materialized results, not folded immediate operands.
fn specialized_leaf(eng: const Engine&, start: i64, end: i64, params: i64, locals: i64) -> u64, bool {
    if params+locals > 32 { return 0,false; }
    var known: bool[32] = [true;32];
    var stack: bool[32] = [false;32];
    var sp: i64 = 0;
    var cost: u64 = 0;
    for ip in start..end {
        let ins = eng.pool.insns[ip];
        let op = ins.opcode;
        if op == 0x20 { stack[sp] = known[ins.a]; sp += 1; }
        else if op == 0x21 || op == 0x22 {
            known[ins.a] = stack[sp-1];
            if op == 0x21 { sp -= 1; }
        } else if op == 0x23 { stack[sp] = false; sp += 1; cost += 1; }
        else if op == 0x24 {
            sp -= 1;
            if stack[sp] { cost += 1; }
            cost += 1;
        } else if op == 0x41 || op == 0x42 { stack[sp] = true; sp += 1; }
        else if (op >= 0x6a && op <= 0x6c) || (op >= 0x71 && op <= 0x78) ||
            (op >= 0x7c && op <= 0x7e) || (op >= 0x83 && op <= 0x8a) {
            sp -= 1;
            stack[sp-1] = stack[sp-1] && stack[sp];
            if !stack[sp-1] { cost += 1; }
        } else { return 0,false; }
    }
    for j in sp { if stack[j] { cost += 1; } }
    return cost,true;
}

// Identify the local holding the receiver of struct.set. Walk back
// over one pure value expression, stopping at calls, local assignments,
// control flow or an unknown stack effect. Keep the work per write bounded.
fn field_receiver(eng: const Engine&, start: i64, ip: i64) -> i64 {
    var at = ip;
    var need: i64 = 1;
    while at > start && ip-at < 32 {
        at -= 1;
        let ins = eng.pool.insns[at];
        let op = ins.opcode;
        if need == 0 { return if op == 0x20 { ins.a as i64 } else { -1 }; }
        if op == 0x20 || op == 0x23 || (op >= 0x41 && op <= 0x44) || op == 0xd0 || op == 0xd2 {
            need -= 1;
        } else if (op >= 0x46 && op <= 0x4f) || (op >= 0x51 && op <= 0x66) ||
            (op >= 0x6a && op <= 0x78) || (op >= 0x7c && op <= 0x8a) ||
            (op >= 0x92 && op <= 0x98) || (op >= 0xa0 && op <= 0xa6) {
            need += 1;
        } else if (op < 0xfb02 || op > 0xfb04) && op != 0xd4 && op != 0x25 &&
            (op < 0x28 || op > 0x35) && (op < 0xa7 || op > 0xc4) { return -1; }
    }
    return -1;
}

// A fresh struct that escapes only on the continuing side of a guard
// is allocated there by the native optimizer. Its field inputs are still
// charged in the original block. Only follow a single local in a bounded
// straight-line region, and require the other path to leave the function.
fn deferred_constructor(eng: const Engine&, ip: i64, end: i64) -> bool {
    if end-ip < 7 || eng.pool.insns[ip+1].opcode != 0x21 { return false; }
    let local = eng.pool.insns[ip+1].a;
    var at = ip+2;
    var guarded = false;
    while at+1 < end && at-ip <= 64 {
        let ins = eng.pool.insns[at];
        let op = ins.opcode;
        if op == 0x04 && !guarded && at+2 < end {
            let exit_op = eng.pool.insns[at+1].opcode;
            if (exit_op != 0 && exit_op != 0x0f) || eng.pool.insns[at+2].opcode != 0x0b { return false; }
            guarded = true;
            at += 3;
            continue;
        }
        if op >= 0x20 && op <= 0x22 && ins.a == local {
            let consumer = eng.pool.insns[at+1].opcode;
            return guarded && op == 0x20 && (consumer == 0x10 || consumer == 0x24);
        }
        if op != 1 && op != 0x10 && (op < 0x1a || op == 0x1f || op > 0xd4) { return false; }
        at += 1;
    }
    return false;
}

// Native wtime charges the first lowered basic block at function and
// loop entry. Estimate its size from decoded instructions, excluding
// register aliases, folded immediates and branch terminators. This is
// independent of the interpreter's per-instruction ResourceLimits.fuel.
recursive fn block_cost(eng: Engine&, mid: i64, body_id: i64, start: i64, end: i64) -> u64 {
    var cost: u64 = 0;
    var last_expr: i64 = -1;
    var known_global: i64 = -1;
    var nonnull_global: i64 = -1;
    var receiver: i64 = -1;
    var field_write: i64 = -1;
    var linear_end: i64 = -1;
    var ip = start;
    while ip < end {
        let op = eng.pool.insns[ip].opcode;
        let next = eng.pool.insns[ip+1].opcode;
        if (op >= 0x10 && op <= 0x15) || op == 0x03 {
            known_global = -1;
            nonnull_global = -1;
            field_write = -1;
        }
        var value = CallValue {};
        var after = ip+1;
        if op == 0x10 || op == 0x12 { value = direct_value(eng,mid,eng.pool.insns[ip].a); }
        else if op == 0x41 && next == 0x11 {
            value = indirect_value(eng,mid,ip+1);
            after += 1;
        }
        if value.valid {
            if op == 0x12 { cost += value.effects+value.value; break; }
            let units,resume = consumed_value(eng,value,after,end);
            cost += units;
            ip = resume;
            known_global = -1;
            nonnull_global = -1;
            field_write = -1;
            continue;
        }
        if op == 0x01 || op == 0x02 || op == 0x20 || op == 0x1a {
            // nop, block, local.get and drop emit no instruction.
        } else if op == 0x24 {
            known_global = eng.pool.insns[ip].a;
            if known_global == nonnull_global { nonnull_global = -1; }
            if ip > start {
                let value = eng.pool.insns[ip-1].opcode;
                if value == 0xfb00 || value == 0xfb01 || (value >= 0xfb06 && value <= 0xfb0a) ||
                    value == 0xfb20 || value == 0xfb21 || value == 0xd4 { nonnull_global = known_global; }
            }
            cost += 1;
        } else if op == 0x23 {
            // A second read in the same straight-line region can use
            // the last loaded or assigned value, including object refs.
            if eng.pool.insns[ip].a != known_global { cost += 1; }
            known_global = eng.pool.insns[ip].a;
        } else if op == 0xd4 && ip > start && eng.pool.insns[ip-1].opcode == 0x23 &&
            eng.pool.insns[ip-1].a == nonnull_global {
            // A just-constructed reference cannot fail ref.as_non_null.
        } else if (op == 0xfb00 || op == 0xfb01) && deferred_constructor(eng,ip,end) {
            // The constructor itself moved out of this metered block.
        } else if op == 0xfb05 {
            receiver = field_receiver(eng,start,ip);
            field_write = ip;
            cost += 1;
        } else if (op == 0xfb02 || op == 0xd4) && receiver >= 0 && ip > start &&
            eng.pool.insns[ip-1].opcode == 0x20 && eng.pool.insns[ip-1].a == receiver {
            // A successful write proves non-nullness and forwards the
            // stored value for a full-width read of the same field.
            if op != 0xd4 && (field_write < 0 || eng.pool.insns[ip].a != eng.pool.insns[field_write].a ||
                eng.pool.insns[ip].b != eng.pool.insns[field_write].b) { cost += 1; }
        } else if op == 0x21 || op == 0x22 {
            if eng.pool.insns[ip].a == receiver { receiver = -1; }
            last_expr = -1;
        } else if op == 0x03 {
            ensure_controls(eng,body_id);
            let stop = control_end(eng,body_id,ip);
            if !straight_line(eng,ip+1,stop) { break; }
            linear_end = stop;
        } else if ip == linear_end {
            linear_end = -1;
        } else if op == 0x10 || op == 0x12 {
            let f = eng.pool.insns[ip].a;
            let bi = inline_leaf(eng,mid,f);
            if bi < 0 { cost += 1; }
            else {
                let b = eng.pool.bodies[bi];
                let me = eng.modules[mid];
                let ty = eng.pool.functions[me.functions_start+(f-me.imported_funcs)];
                let n = eng.pool.subtypes[me.subtypes_start+ty].len1;
                var j = ip;
                while j > start && ip-j < n {
                    let arg = eng.pool.insns[j-1].opcode;
                    if arg != 0x41 && arg != 0x42 { break; }
                    j -= 1;
                }
                var folded = false;
                if b.insns_len == 1 {
                    cost -= (ip-j) as u64;
                    folded = true;
                } else if n > 0 && ip-j == n {
                    let units, ok = specialized_leaf(eng,b.insns_start,b.insns_start+b.insns_len-1,n,b.locals_len);
                    if ok { cost = cost-(n as u64)+units; folded = true; }
                }
                if !folded {
                    cost += block_cost(eng,mid,bi,b.insns_start,b.insns_start+b.insns_len-1);
                }
            }
            if op == 0x12 { break; }
        } else if op < 0x10 || (op >= 0x12 && op <= 0x13) || op == 0x15 || op == 0x1f {
            break;
        } else if op >= 0x41 && op <= 0x44 {
            if next != 0x1a && !(op <= 0x42 && immediate_op(next)) { cost += 1; }
        } else if op >= 0x45 && op <= 0x5a && (next == 0x04 || next == 0x0d) {
            break;
        } else if immediate_op(op) && ip >= start+2 &&
            (eng.pool.insns[ip-1].opcode == 0x41 || eng.pool.insns[ip-1].opcode == 0x42) {
            let lhs = eng.pool.insns[ip-2];
            if lhs.opcode == 0x20 {
                // A repeated pure local/immediate expression can reuse
                // its previous value until a local changes.
                if last_expr < 0 || eng.pool.insns[last_expr].opcode != op ||
                    eng.pool.insns[last_expr-2].a != lhs.a ||
                    eng.pool.insns[last_expr-1].a != eng.pool.insns[ip-1].a ||
                    eng.pool.insns[last_expr-1].u64_val != eng.pool.insns[ip-1].u64_val {
                    cost += 1;
                }
                last_expr = ip;
            } else if lhs.opcode != 0x41 && lhs.opcode != 0x42 { cost += 1; }
        } else { cost += 1; }
        ip += 1;
    }
    return cost;
}

// A rotated while loop enters its metered block only after the exit
// guard succeeds. Restrict this adjustment to a pure integer test and
// one unconditional back edge, with no branches around the debit.
fn loop_debit_ip(eng: const Engine&, bi: i64, start: i64) -> i64 {
    let stop = control_end(eng,bi,start-1);
    if stop < start+4 || eng.pool.insns[start].opcode != 0x20 { return start; }
    let back = eng.pool.insns[stop-1];
    if back.opcode != 0x0c || back.a != 0 { return start; }
    var branch = start+1;
    let op = eng.pool.insns[branch].opcode;
    if op == 0x45 || op == 0x50 { branch += 1; }
    else if op == 0x20 || op == 0x41 || op == 0x42 {
        let cmp = eng.pool.insns[branch+1].opcode;
        if !((cmp >= 0x46 && cmp <= 0x4f) || (cmp >= 0x51 && cmp <= 0x5a)) { return start; }
        branch += 2;
    }
    let test_br = eng.pool.insns[branch];
    if test_br.opcode != 0x0d || test_br.a == 0 || !straight_line(eng,branch+1,stop-1) { return start; }
    return branch+1;
}

// Estimate a pure, single-result i32 expression after folding private
// globals, immediate operands and boolean identities. Unknown stack
// effects use the general block estimator instead.
fn expression_cost(eng: const Engine&, mid: i64, start: i64, end: i64) -> u64, bool {
    if end-start > 32 { return 0,false; }
    var values: u32[32] = [0;32];
    var known: bool[32] = [false;32];
    var sp: i64 = 0;
    var units: u64 = 0;
    var simplified = false;
    for ip in start..end {
        let op = eng.pool.insns[ip].opcode;
        if op == 0x23 || op == 0x41 {
            let v,k = constant_i32(eng,mid,ip);
            if !k { units += 1; }
            if k && op == 0x23 { simplified = true; }
            values[sp] = v;
            known[sp] = k;
            sp += 1;
        } else if op == 0x11 && sp > 0 && known[sp-1] {
            let f = fixed_call_target(eng,mid,ip);
            if f < 0 { return 0,false; }
            let v = leaf_value(eng,mid,inline_leaf(eng,mid,f as u32));
            known[sp-1] = v.literal;
            if v.literal { values[sp-1] = v.bits; }
            else { units += v.value; }
            simplified = true;
        } else if sp >= 2 && ((op >= 0x46 && op <= 0x4f) || (op >= 0x6a && op <= 0x6c) || op == 0x72) {
            sp -= 1;
            let a = values[sp-1];
            let b = values[sp];
            if known[sp-1] && known[sp] {
                if op <= 0x4f { values[sp-1] = compare_i32(op,a,b) as u32; }
                else if op == 0x6a { values[sp-1] = a+b; }
                else if op == 0x6b { values[sp-1] = a-b; }
                else if op == 0x6c { values[sp-1] = a*b; }
                else { values[sp-1] = a|b; }
            } else {
                if op != 0x72 || !((known[sp-1] && a == 0) || (known[sp] && b == 0)) { units += 1; }
                known[sp-1] = false;
            }
        } else { return 0,false; }
    }
    if sp != 1 || !simplified { return 0,false; }
    if known[0] { units += 1; }
    if units == 0 { units = 1; }
    return units,true;
}

fn block_fuel(eng: Engine&, mid: i64, bi: i64, ip: i64, end: i64, entry: bool, arity: i64) -> u64 {
    var cost: u64 = 0;
    if entry {
        if arity == 1 {
            let units,ok = expression_cost(eng,mid,ip,end);
            if ok { return units; }
        }
        if arity != 0 || !dead_region(eng,mid,ip,end,true) { cost = block_cost(eng,mid,bi,ip,end); }
        if cost == 0 { cost = 1; }
    } else {
        let stop = control_end(eng,bi,ip-1);
        if !straight_line(eng,ip,stop) && !dead_region(eng,mid,ip,stop,false) {
            cost = block_cost(eng,mid,bi,loop_debit_ip(eng,bi,ip),stop);
            if cost == 0 { cost = 1; }
        }
    }
    return cost;
}

fn charge_block(eng: Engine&, s: Store&, mid: i64, ip: i64, end: i64, entry: bool, arity: i64) -> wtype::Error {
    if !s.budget.has_fuel { return charge(s,0); }
    let cached = eng.block_costs.get(ip as u64);
    if cached { return charge(s,cached); }
    let bi = frame_body(eng,s,s.frames[s.frames.len-1]);
    let cost = block_fuel(eng,mid,bi,ip,end,entry,arity);
    if !entry && cost != 0 {
        let at = loop_debit_ip(eng,bi,ip);
        if at != ip {
            let _ = eng.block_costs.insert(at as u64,cost);
            let _ = eng.block_costs.insert(ip as u64,0);
            return charge(s,0);
        }
    }
    let _ = eng.block_costs.insert(ip as u64,cost);
    return charge(s,cost);
}
