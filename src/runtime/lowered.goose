namespace wrt;

import std;
import types.types;
import decode.module;
import runtime.engine;
import runtime.store;

// Form zero uses the Wasm opcode, except 0 (leave the straight-line run)
// and 0xff (use the source immediate). A fused op carries its arithmetic
// or memory opcode. All indices are relative to the original function.
let L_SET_GET: u8 = 1;
let L_GET_GET: u8 = 2;
let L_GET_CONST: u8 = 3;
let L_CONST_ADD: u8 = 4;
let L_GLOBAL_GET_LOCAL_SET: u8 = 5;
let L_ADD_SET: u8 = 6;
let L_GET_SET: u8 = 7;
let L_GET_SET_GLOBAL: u8 = 8;
let L_ADD_LOAD: u8 = 9;
let L_CONST_BIN: u8 = 10;
let L_CONST_BIN_SET: u8 = 11;
let L_LOAD: u8 = 12;
let L_LOAD_SET: u8 = 13;
let L_STORE: u8 = 14;
let L_BIN: u8 = 15;
let L_UNARY: u8 = 16;
let L_WRAP_CONST_BIN: u8 = 17;
let L_INT_IF: u8 = 18;
let L_INT_BR_IF: u8 = 19;

fn lower_inline(op: u16) -> bool {
    return (op >= 0x46 && op <= 0x4f) || (op >= 0x51 && op <= 0x5a)
        || (op >= 0x6a && op <= 0x6c) || (op >= 0x71 && op <= 0x76)
        || (op >= 0x7c && op <= 0x7e) || op == 0x83 || op == 0x84
        || op == 0x86 || op == 0x88 || op == 0xa7 || op == 0xac || op == 0xad;
}

fn lower_i32_bin(op: u16) -> bool {
    return (op >= 0x46 && op <= 0x4f) || (op >= 0x6a && op <= 0x78);
}

fn lower_one(eng: Engine&, mid: i64, bi: i64, pc: i64) -> LoweredOp {
    let ins = eng.pool.insns[eng.pool.bodies[bi].insns_start+pc];
    let op = ins.opcode;
    let slow = LoweredOp { opcode: 0xff, .. };
    if op >= 2 && op <= 4 {
        let p,r = block_param_result_counts(eng,mid,ins);
        if p > 65535 || r > 65535 { return slow; }
        ensure_controls(eng,bi);
        let edge = eng.controls[eng.fast_fns[bi].control_start+pc];
        if edge.end == 0xffffffff { return slow; }
        return LoweredOp { opcode: op, a: edge.end, b: edge.other, c: (p as u32) | ((r as u32) << 16), .. };
    }
    if op == 0xc || op == 0xd || (op >= 0x20 && op <= 0x24) {
        if ins.imm_kind != wdec::IMM_INDEX { return slow; }
        return LoweredOp { opcode: op, a: ins.a, .. };
    }
    if op == 0xe { return slow; }
    if op >= 0x28 && op <= 0x3e {
        if ins.imm_kind != wdec::IMM_MEMARG || ins.b != 0 { return slow; }
    } else if op >= 0x41 && op <= 0x44 {
        if ins.imm_kind != wdec::IMM_I32 + (op-0x41) { return slow; }
        if op == 0x41 || op == 0x43 { return LoweredOp { opcode: op, a: ins.a, .. }; }
    } else if op == 1 || op == 5 || op == 0xb || (op >= 0x1a && op <= 0x1c) || (op >= 0x45 && op <= 0xc4) {
        return LoweredOp { opcode: op, .. };
    } else { return LoweredOp {}; }
    return LoweredOp { opcode: op, a: ins.u64_val as! u32, b: (ins.u64_val >> 32) as u32, .. };
}

fn lower_pair(x: LoweredOp, y: LoweredOp) -> LoweredOp {
    let a = x.opcode;
    let b = y.opcode;
    var pair = LoweredOp { span: 2, a: x.a, b: y.a, .. };
    if a == 0x21 && b == 0x20 { pair.form = L_SET_GET; }
    else if a == 0x20 && b == 0x20 { pair.form = L_GET_GET; }
    else if a == 0x20 && b == 0x41 { pair.form = L_GET_CONST; }
    else if a == 0x41 && b == 0x6a { pair.form = L_CONST_ADD; }
    else if a == 0x23 && b == 0x21 { pair.form = L_GLOBAL_GET_LOCAL_SET; }
    else if a == 0x6a && b == 0x21 { pair.form = L_ADD_SET; pair.a = y.a; pair.b = 0; }
    else if a == 0x20 && b == 0x21 { pair.form = L_GET_SET; }
    else if a == 0x20 && b == 0x24 { pair.form = L_GET_SET_GLOBAL; }
    else if a == 0x6a && b >= 0x28 && b <= 0x35 && y.b == 0 {
        pair = LoweredOp { opcode: b, form: L_ADD_LOAD, span: 2, a: y.a, .. };
    } else if a == 0x20 && (b == 0x45 || b == 0xa7 || b == 0xac || b == 0xad) {
        pair.form = L_UNARY;
        pair.opcode = b;
    } else if (a == 0x45 || lower_inline(a)) && (b == 4 || b == 0xd) {
        pair = y;
        pair.span = 2;
        pair.opcode = a;
        pair.form = if b == 4 { L_INT_IF } else { L_INT_BR_IF };
    } else { return LoweredOp {}; }
    return pair;
}

fn lower_expression(ops: const LoweredOp[:], pc: i64) -> LoweredOp {
    if ops[pc].opcode != 0x20 || pc+1 >= ops.len { return LoweredOp {}; }
    let y = ops[pc+1];
    let z = if pc+2 < ops.len { ops[pc+2] } else { LoweredOp {} };
    let w = if pc+3 < ops.len { ops[pc+3] } else { LoweredOp {} };
    var expr = LoweredOp { opcode: z.opcode, span: 3, a: ops[pc].a, b: y.a, .. };
    if y.opcode >= 0x28 && y.opcode <= 0x35 && y.b == 0 {
        expr.opcode = y.opcode;
        expr.form = L_LOAD;
        expr.span = 2;
        if z.opcode == 0x21 { expr.form = L_LOAD_SET; expr.span = 3; expr.c = z.a; }
    } else if y.opcode == 0x20 && z.opcode >= 0x36 && z.opcode <= 0x3e && z.b == 0 {
        expr.form = L_STORE;
        expr.c = z.a;
    } else if y.opcode == 0xa7 && z.opcode == 0x41 && lower_inline(w.opcode) && lower_i32_bin(w.opcode) {
        expr.form = L_WRAP_CONST_BIN;
        expr.span = 4;
        expr.b = z.a;
        expr.opcode = w.opcode;
    } else if lower_inline(z.opcode) && z.opcode < 0xa7 {
        if y.opcode == 0x20 { expr.form = L_BIN; }
        else {
            // An i64 constant can be reconstructed from one word only
            // when its upper word is the sign extension of the low word.
            if lower_i32_bin(z.opcode) {
                if y.opcode != 0x41 { return LoweredOp {}; }
            } else if y.opcode != 0x42 || y.b != (((y.a as! i32) >> 31) as! u32) {
                return LoweredOp {};
            }
            expr.form = L_CONST_BIN;
            if w.opcode == 0x21 { expr.form = L_CONST_BIN_SET; expr.span = 4; expr.c = w.a; }
        }
    } else { return LoweredOp {}; }
    return expr;
}

// Minimize dispatches over the suffix. Prefer a single on ties, otherwise
// the longer expression. A window of five costs covers all successors.
// Store only the decisions and reconstruct operands before replacing heads.
fn group_lowered(ops: LoweredOp[:]) {
    var cost: i64[5] = [0,0,0,0,0];
    var choice: u8[>..<] = [];
    choice.resize(ops.len,0);
    var pc = ops.len;
    while pc > 0 {
        pc -= 1;
        var best = cost[(pc+1)%5];
        if pc+1 < ops.len {
            let expr = lower_expression(ops,pc);
            if expr.form != 0 && cost[(pc+expr.span)%5] < best {
                best = cost[(pc+expr.span)%5];
                choice[pc] = expr.span;
            }
            if cost[(pc+2)%5] < best && lower_pair(ops[pc],ops[pc+1]).form != 0 {
                best = cost[(pc+2)%5];
                choice[pc] = 2;
            }
        }
        cost[pc%5] = 1+best;
    }
    while pc < ops.len {
        if choice[pc] == 0 { pc += 1; continue; }
        let expr = lower_expression(ops,pc);
        if expr.span == choice[pc] { ops[pc] = expr; }
        else { ops[pc] = lower_pair(ops[pc],ops[pc+1]); }
        pc += choice[pc];
    }
}

fn lower_body(eng: Engine&, mid: i64, bi: i64) {
    if eng.fast_fns[bi].lower_start >= 0 { return; }
    let start = eng.lowered.len;
    let n = eng.pool.bodies[bi].insns_len;
    for pc in n {
        let op = lower_one(eng,mid,bi,pc);
        eng.lowered.push(op);
    }
    group_lowered(eng.lowered[start..]);
    eng.fast_fns[bi].lower_start = start;
}

// Account for source execution only. Compile at the next function entry
// or loop header, including the back edge of a long first invocation.
fn warm_op(eng: Engine&, s: const Store&, fi: i64) -> LoweredOp {
    let bi = frame_body(eng,s,s.frames[fi]);
    let ip = s.frames[fi].ip;
    let body = eng.pool.bodies[bi];
    let pc = ip-body.insns_start;
    if eng.fast_fns[bi].lower_start < 0 {
        let heat = eng.fast_fns[bi].heat;
        if heat < 64 || heat < 4*body.insns_len || (pc != 0 && eng.pool.insns[ip-1].opcode != 3) {
            eng.fast_fns[bi].heat += 1;
            return LoweredOp {};
        }
        lower_body(eng,s.frames[fi].mod_id,bi);
    }
    return eng.lowered[eng.fast_fns[bi].lower_start+pc];
}

// Only nontrapping operands precede the ordinary dispatcher. A group may
// end with a local assignment or a conditional after that dispatch. The
// caller charges that last instruction only after the load or arithmetic
// succeeds. Fall back to the original PC for any partial fuel or stack
// boundary, so all intermediate states and error priorities stay intact.
fn begin_group(s: Store&, fi: i64, op: LoweredOp) -> bool {
    let k = op.form;
    if k == 0 || (s.fuel_active && s.fuel_remaining < (op.span-1) as u64)
        || s.limits.max_stack_height-s.stack.len < 2 || (k == L_INT_IF && remaining_labels(s) < 1) {
        return false;
    }
    let base = s.frames[fi].locals_base;
    if k == L_INT_IF || k == L_INT_BR_IF { return true; }
    if k == L_SET_GET {
        s.locals[base+op.a] = s.stack.pop();
    } else if k == L_CONST_ADD {
        s.stack.push(wtype::val_u32(op.a));
    } else if k == L_GLOBAL_GET_LOCAL_SET {
        let addr = store_inst_global(s,s.frames[fi].inst_id,op.a);
        s.stack.push(s.globals[addr].val);
    } else if k == L_ADD_SET || k == L_ADD_LOAD {
        let b = wtype::val_as_u32(s.stack.pop());
        let a = wtype::val_as_u32(s.stack.pop());
        s.stack.push(wtype::val_u32(a+b));
    } else {
        let first = s.locals[base+op.a];
        if k == L_WRAP_CONST_BIN {
            s.stack.push(wtype::val_u32(wtype::val_as_u32(first)));
            s.stack.push(wtype::val_u32(op.b));
        } else {
            s.stack.push(first);
            if k == L_STORE || k == L_BIN { s.stack.push(s.locals[base+op.b]); }
            if k == L_CONST_BIN || k == L_CONST_BIN_SET {
                if lower_i32_bin(op.opcode) { s.stack.push(wtype::val_u32(op.b)); }
                else { s.stack.push(wtype::val_i64(op.b as! i32)); }
            }
        }
    }
    let tail = k == L_LOAD_SET || k == L_CONST_BIN_SET;
    let prefix = (op.span as i64)-(if tail { 2 } else { 1 });
    s.frames[fi].ip += prefix;
    if s.fuel_active { s.fuel_remaining -= prefix as u64; }
    return tail;
}
