namespace wrt;

import std;
import math;
import binary;
import types.error;
import types.types;
import decode.module;
import runtime.store;
import runtime.plan;
import runtime.numeric;
import runtime.scalar_memory;
import runtime.perf;
import runtime.register_ir;
import runtime.register_control;
import runtime.register_lower;

// Exact Rust 64-bit layout constants verified on rust-2fe6f48.
let REG_SIZE_PREPARED_MODULE: i64 = 24;
let REG_SIZE_OPT_PREPARED_FN: i64 = 384;
let REG_SIZE_PREPARED_FN_EXTRA: i64 = 24; // 384 - 360
let REG_SIZE_VEC_EDGE_PLAN: i64 = 24;
let REG_SIZE_EDGE_PLAN: i64 = 56;
let REG_SIZE_EXEC_LABEL: i64 = 64;

// ---- Integer slot semantics (i32 values are zero-extended u64 bit patterns) ----

fn reg_int_supported(op: u16) -> bool {
    return (op >= 0x45 && op <= 0x5a) || (op >= 0x67 && op <= 0x8a) ||
           op == 0xa7 || op == 0xac || op == 0xad || (op >= 0xc0 && op <= 0xc4);
}

fn reg_int_unary(op: u16, a: u64) -> u64, wtype::Error {
    let ok = wtype::err_ok();
    if op == 0x45 { return (if (a as! u32) == 0 { 1 } else { 0 }) as u64, ok; }
    if op == 0x50 { return (if a == 0 { 1 } else { 0 }) as u64, ok; }
    if op == 0x67 { return clz32(a as! u32) as u64, ok; }
    if op == 0x68 { return ctz32(a as! u32) as u64, ok; }
    if op == 0x69 { return popcnt32(a as! u32) as u64, ok; }
    if op == 0x79 { return clz64(a), ok; }
    if op == 0x7a { return ctz64(a), ok; }
    if op == 0x7b { return popcnt64(a), ok; }
    if op == 0xa7 || op == 0xad { return (a as! u32) as u64, ok; }
    if op == 0xac || op == 0xc4 { return ((a as! u32 as! i32) as i64) as! u64, ok; }
    if op == 0xc0 { return (((a as! u8 as! i8) as i32) as! u32) as u64, ok; }
    if op == 0xc1 { return (((a as! u16 as! i16) as i32) as! u32) as u64, ok; }
    if op == 0xc2 { return ((a as! u8 as! i8) as i64) as! u64, ok; }
    if op == 0xc3 { return ((a as! u16 as! i16) as i64) as! u64, ok; }
    return 0, wtype::err_trap(wtype::TrapCode.Other, "unverified register unary opcode");
}

fn reg_int_binary(op: u16, a: u64, b: u64) -> u64, wtype::Error {
    let ok = wtype::err_ok();
    if op >= 0x46 && op <= 0x4f {
        return (if compare_i32(op, a as! u32, b as! u32) { 1 } else { 0 }) as u64, ok;
    }
    if op >= 0x51 && op <= 0x5a {
        let sa = a as! i64;
        let sb = b as! i64;
        var r = false;
        if op == 0x51 { r = a == b; }
        else if op == 0x52 { r = a != b; }
        else if op == 0x53 { r = sa < sb; }
        else if op == 0x54 { r = a < b; }
        else if op == 0x55 { r = sa > sb; }
        else if op == 0x56 { r = a > b; }
        else if op == 0x57 { r = sa <= sb; }
        else if op == 0x58 { r = a <= b; }
        else if op == 0x59 { r = sa >= sb; }
        else { r = a >= b; }
        return (if r { 1 } else { 0 }) as u64, ok;
    }
    if op >= 0x6a && op <= 0x78 {
        let ua = a as! u32;
        let ub = b as! u32;
        let sa = ua as! i32;
        let sb = ub as! i32;
        if op == 0x6a { return (ua + ub) as u64, ok; }
        if op == 0x6b { return (ua - ub) as u64, ok; }
        if op == 0x6c { return (ua * ub) as u64, ok; }
        if op == 0x6d { let q, e = i32_div_s(sa, sb); return (q as! u32) as u64, e; }
        if op == 0x6e {
            if ub == 0 { return 0, wtype::err_trap(wtype::TrapCode.IntegerDivisionByZero, "integer divide by zero"); }
            return (ua / ub) as u64, ok;
        }
        if op == 0x6f { let r, e = i32_rem_s(sa, sb); return (r as! u32) as u64, e; }
        if op == 0x70 {
            if ub == 0 { return 0, wtype::err_trap(wtype::TrapCode.IntegerDivisionByZero, "integer divide by zero"); }
            return (ua % ub) as u64, ok;
        }
        if op == 0x71 { return (ua & ub) as u64, ok; }
        if op == 0x72 { return (ua | ub) as u64, ok; }
        if op == 0x73 { return (ua ^ ub) as u64, ok; }
        if op == 0x74 { return (ua << (ub & 31)) as u64, ok; }
        if op == 0x75 { return ((sa >> (ub & 31)) as! u32) as u64, ok; }
        if op == 0x76 { return (ua >> (ub & 31)) as u64, ok; }
        if op == 0x77 { return rotl32(ua, ub) as u64, ok; }
        return rotr32(ua, ub) as u64, ok;
    }
    if op >= 0x7c && op <= 0x8a {
        let sa = a as! i64;
        let sb = b as! i64;
        if op == 0x7c { return a + b, ok; }
        if op == 0x7d { return a - b, ok; }
        if op == 0x7e { return a * b, ok; }
        if op == 0x7f { let q, e = i64_div_s(sa, sb); return q as! u64, e; }
        if op == 0x80 {
            if b == 0 { return 0, wtype::err_trap(wtype::TrapCode.IntegerDivisionByZero, "integer divide by zero"); }
            return a / b, ok;
        }
        if op == 0x81 { let r, e = i64_rem_s(sa, sb); return r as! u64, e; }
        if op == 0x82 {
            if b == 0 { return 0, wtype::err_trap(wtype::TrapCode.IntegerDivisionByZero, "integer divide by zero"); }
            return a % b, ok;
        }
        if op == 0x83 { return a & b, ok; }
        if op == 0x84 { return a | b, ok; }
        if op == 0x85 { return a ^ b, ok; }
        if op == 0x86 { return a << ((b & 63) as u32), ok; }
        if op == 0x87 { return (sa >> ((b & 63) as u32)) as! u64, ok; }
        if op == 0x88 { return a >> ((b & 63) as u32), ok; }
        if op == 0x89 { return rotl64(a, b), ok; }
        return rotr64(a, b), ok;
    }
    return 0, wtype::err_trap(wtype::TrapCode.Other, "unverified register binary opcode");
}

// ---- Strict scalar float slot semantics ----

fn reg_float_supported(op: u16) -> bool {
    return (op >= 0x5b && op <= 0x66) || (op >= 0x8b && op <= 0xa6) ||
           (op >= 0xa8 && op <= 0xab) || (op >= 0xae && op <= 0xbf) ||
           (op >= 0xfc00 && op <= 0xfc07);
}

fn reg_float_unary(op: u16, bits: u64) -> u64, wtype::Error {
    let ok = wtype::err_ok();
    if op >= 0x8b && op <= 0x91 {
        let u = bits as! u32;
        if op == 0x8b { return (u & 0x7fffffff) as u64, ok; }
        if op == 0x8c { return (u ^ 0x80000000) as u64, ok; }
        if op == 0x90 { return f32_nearest_bits(u) as u64, ok; }
        if f32_is_nan_bits(u) { return f32_quiet_nan(u) as u64, ok; }
        let a = binary::f32_of_bits(u);
        var res: f32 = a;
        if op == 0x8d { res = ceil(a); }
        else if op == 0x8e { res = floor(a); }
        else if op == 0x8f { res = trunc(a); }
        else { res = sqrt(a); }
        let rb = binary::bits_of_f32(res);
        return (if f32_is_nan_bits(rb) { f32_quiet_nan(rb) } else { rb }) as u64, ok;
    }
    if op >= 0x99 && op <= 0x9f {
        if op == 0x99 { return bits & 0x7fffffffffffffff, ok; }
        if op == 0x9a { return bits ^ 0x8000000000000000, ok; }
        if op == 0x9e { return f64_nearest_bits(bits), ok; }
        if f64_is_nan_bits(bits) { return f64_quiet_nan(bits), ok; }
        let a = binary::f64_of_bits(bits);
        var res: f64 = a;
        if op == 0x9b { res = ceil(a); }
        else if op == 0x9c { res = floor(a); }
        else if op == 0x9d { res = trunc(a); }
        else { res = sqrt(a); }
        let rb = binary::bits_of_f64(res);
        return if f64_is_nan_bits(rb) { f64_quiet_nan(rb) } else { rb }, ok;
    }
    if op == 0xa8 { let v, e = i32_trunc_f32_s(bits as! u32); return (v as! u32) as u64, e; }
    if op == 0xa9 { let v, e = i32_trunc_f32_u(bits as! u32); return v as u64, e; }
    if op == 0xaa { let v, e = i32_trunc_f64_s(bits); return (v as! u32) as u64, e; }
    if op == 0xab { let v, e = i32_trunc_f64_u(bits); return v as u64, e; }
    if op == 0xae { let v, e = i64_trunc_f32_s(bits as! u32); return v as! u64, e; }
    if op == 0xaf { let v, e = i64_trunc_f32_u(bits as! u32); return v, e; }
    if op == 0xb0 { let v, e = i64_trunc_f64_s(bits); return v as! u64, e; }
    if op == 0xb1 { let v, e = i64_trunc_f64_u(bits); return v, e; }
    if op >= 0xfc00 && op <= 0xfc07 {
        let n = op - 0xfc00;
        let x: f64 = if (n % 4) < 2 { binary::f32_of_bits(bits as! u32) as f64 } else { binary::f64_of_bits(bits) };
        if n == 0 || n == 2 { return (i32_trunc_sat_f64_s(x) as! u32) as u64, ok; }
        if n == 1 || n == 3 { return i32_trunc_sat_f64_u(x) as u64, ok; }
        if n == 4 || n == 6 { return i64_trunc_sat_f64_s(x) as! u64, ok; }
        return i64_trunc_sat_f64_u(x), ok;
    }
    if op == 0xb2 { return binary::bits_of_f32((bits as! u32 as! i32) as f32) as u64, ok; }
    if op == 0xb3 { return binary::bits_of_f32((bits as! u32) as f32) as u64, ok; }
    if op == 0xb4 { return binary::bits_of_f32((bits as! i64) as f32) as u64, ok; }
    if op == 0xb5 { return binary::bits_of_f32(bits as f32) as u64, ok; }
    if op == 0xb6 { return binary::bits_of_f32(binary::f64_of_bits(bits) as f32) as u64, ok; }
    if op == 0xb7 { return binary::bits_of_f64((bits as! u32 as! i32) as f64), ok; }
    if op == 0xb8 { return binary::bits_of_f64((bits as! u32) as f64), ok; }
    if op == 0xb9 { return binary::bits_of_f64((bits as! i64) as f64), ok; }
    if op == 0xba { return binary::bits_of_f64(bits as f64), ok; }
    if op == 0xbb { return binary::bits_of_f64(binary::f32_of_bits(bits as! u32) as f64), ok; }
    if op == 0xbc || op == 0xbe { return (bits as! u32) as u64, ok; }
    if op == 0xbd || op == 0xbf { return bits, ok; }
    return 0, wtype::err_trap(wtype::TrapCode.Other, "unverified register float unary opcode");
}

fn reg_float_cmp(a: f64, b: f64, n: u16) -> u64 {
    var r = false;
    if n == 0 { r = a == b; }
    else if n == 1 { r = a != b; }
    else if n == 2 { r = a < b; }
    else if n == 3 { r = a > b; }
    else if n == 4 { r = a <= b; }
    else { r = a >= b; }
    return if r { 1 } else { 0 };
}

fn reg_float_binary(op: u16, left: u64, right: u64) -> u64, wtype::Error {
    let ok = wtype::err_ok();
    if op >= 0x5b && op <= 0x60 {
        return reg_float_cmp(binary::f32_of_bits(left as! u32) as f64, binary::f32_of_bits(right as! u32) as f64, op - 0x5b), ok;
    }
    if op >= 0x61 && op <= 0x66 {
        return reg_float_cmp(binary::f64_of_bits(left), binary::f64_of_bits(right), op - 0x61), ok;
    }
    if op >= 0x92 && op <= 0x98 {
        let la = left as! u32;
        let rb = right as! u32;
        if op == 0x96 { return f32_min_bits(la, rb) as u64, ok; }
        if op == 0x97 { return f32_max_bits(la, rb) as u64, ok; }
        if op == 0x98 { return ((la & 0x7fffffff) | (rb & 0x80000000)) as u64, ok; }
        let a = binary::f32_of_bits(la);
        let b = binary::f32_of_bits(rb);
        var res: f32 = 0.0;
        if op == 0x92 { res = a + b; }
        else if op == 0x93 { res = a - b; }
        else if op == 0x94 { res = a * b; }
        else { res = a / b; }
        return binary::bits_of_f32(res) as u64, ok;
    }
    if op >= 0xa0 && op <= 0xa6 {
        if op == 0xa4 { return f64_min_bits(left, right), ok; }
        if op == 0xa5 { return f64_max_bits(left, right), ok; }
        if op == 0xa6 { return (left & 0x7fffffffffffffff) | (right & 0x8000000000000000), ok; }
        let a = binary::f64_of_bits(left);
        let b = binary::f64_of_bits(right);
        var res: f64 = 0.0;
        if op == 0xa0 { res = a + b; }
        else if op == 0xa1 { res = a - b; }
        else if op == 0xa2 { res = a * b; }
        else { res = a / b; }
        return binary::bits_of_f64(res), ok;
    }
    return 0, wtype::err_trap(wtype::TrapCode.Other, "unverified register float binary opcode");
}

// ---- Scalar memory32 access for register tier ----

fn reg_memory_access(s: Store&, inst_id: i64, arg: RegMemoryArg, op: u16, addr_bits: u64, val_bits: u64) -> u64, bool, wtype::Error {
    let _, width, is_store, ok = reg_memory_signature(op);
    if !ok { return 0, false, wtype::err_trap(wtype::TrapCode.Other, "register memory opcode"); }
    if inst_id < 0 || inst_id >= s.instances.len || (arg.memory as i64) >= s.instances[inst_id].mems_len {
        return 0, false, wtype::err_trap(wtype::TrapCode.Other, "register memory binding");
    }
    let maddr = store_inst_mem(s, inst_id, arg.memory);
    if (maddr as i64) >= s.mems.len {
        return 0, false, wtype::err_trap(wtype::TrapCode.Other, "register memory binding");
    }
    let mem = s.mems[maddr];
    if !reg_memory_eligible(mem.ty) || synchronized_access(mem) {
        return 0, false, wtype::err_trap(wtype::TrapCode.Other, "unadmitted register memory binding");
    }
    let ea, ok_ea = mem_effective_addr(addr_bits, arg.offset, false);
    if !ok_ea { return 0, false, wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "address overflow"); }
    if !mem_check_range(s, maddr, ea, width as u64) {
        return 0, false, wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "out of bounds");
    }
    if is_store {
        var v = wtype::Value {};
        if op == 0x36 || op == 0x3a || op == 0x3b { v = wtype::val_u32(val_bits as! u32); }
        else if op == 0x38 { v = wtype::val_f32_bits(val_bits as! u32); }
        else if op == 0x39 { v = wtype::val_f64_bits(val_bits); }
        else { v = wtype::val_u64(val_bits); }
        return 0, false, scalar_store(s, maddr, ea, op, v);
    }
    let before = s.stack.len;
    let err = scalar_load(s, maddr, ea, op);
    if !wtype::err_is_ok(err) { return 0, false, err; }
    let loaded = s.stack.pop();
    let _ = before;
    var bits = loaded.lo;
    if loaded.kind == wtype::ValKind.I32 || loaded.kind == wtype::ValKind.F32 {
        bits = (bits as! u32) as u64;
    }
    return bits, true, wtype::err_ok();
}

// ---- Prepared function and module ----

enum RegPrepKind {
    Complete,
    Declined,
    Exhausted,
    Invalid,
    Aborted,
}

struct RegEdgePlan {
    target: i64 = 0,
    steps_start: i64 = 0,
    steps_len: i64 = 0,
    scratch: bool = false,
    work: i64 = 0,
    retained_bytes: i64 = 0,
}

struct RegPcEdges {
    start: i64 = 0,
    len: i64 = 0,
}

root struct RegPreparedFn {
    engine: u64 = 0,
    source: ModuleHandle = ModuleHandle {},
    body: i64 = -1,
    type_index: i64 = -1,
    stack_peak: i64 = 0,
    slots: u32 = 0,
    locals: RegNumericType[>..<] = [],
    results_ty: RegNumericType[>..<] = [],
    operations: RegOperation[>..<] = [],
    events: RegSourceEvent[>..<] = [],
    stack_slots: RegStackSlot[>..<] = [],
    targets: u32[>..<] = [],
    constants: RegConstant[>..<] = [],
    memory: RegMemoryArg[>..<] = [],
    result_slots: u32[>..<] = [],
    program_work: i64 = 0,
    program_bytes: i64 = 0,
    lowered_work: i64 = 0,
    lowered_bytes: i64 = 0,
    pc_edges: RegPcEdges[>..<] = [],
    edge_plans: RegEdgePlan[>..<] = [],
    move_steps: RegMoveStep[>..<] = [],
}

fn reg_clear_prepared_fn(out: RegPreparedFn&) {
    out.engine = 0;
    out.source = ModuleHandle {};
    out.body = -1;
    out.type_index = -1;
    out.stack_peak = 0;
    out.slots = 0;
    out.locals.clear();
    out.results_ty.clear();
    out.operations.clear();
    out.events.clear();
    out.stack_slots.clear();
    out.targets.clear();
    out.constants.clear();
    out.memory.clear();
    out.result_slots.clear();
    out.program_work = 0;
    out.program_bytes = 0;
    out.lowered_work = 0;
    out.lowered_bytes = 0;
    out.pc_edges.clear();
    out.edge_plans.clear();
    out.move_steps.clear();
}

fn reg_valid_operation(op: RegOperation, f: const RegLoweredFunction&) -> bool {
    if op.kind == ROP_EXIT_TO_DECODED || op.kind == ROP_MOVE ||
       op.kind == ROP_JUMP || op.kind == ROP_BRANCH || op.kind == ROP_TABLE || op.kind == ROP_EXIT {
        return true;
    }
    if op.kind == ROP_CONST { return (op.a as i64) < f.constants.len; }
    if op.kind == ROP_UNARY || op.kind == ROP_BINARY {
        return reg_int_supported(op.opcode) || reg_float_supported(op.opcode);
    }
    if op.kind == ROP_MEMORY { return (op.a as i64) < f.memory.len; }
    return false;
}

fn reg_prepared_fn_matches(eng: const Engine&, m: ModuleHandle, f: const RegPreparedFn&, body: i64) -> bool {
    return f.body == body && reg_admission_matches(eng, m, f.engine, f.source, f.body, f.type_index);
}

fn reg_prepare_function(eng: Engine&, m: ModuleHandle, body: i64, budget: RegBudget&,
        attempted_work: i64&, out: RegPreparedFn&) -> RegPrepKind {
    reg_clear_prepared_fn(out);
    if !module_handle_valid(eng, m) { return RegPrepKind.Invalid; }
    let pi = function_plan_index(eng, m, body);
    if pi < 0 { return RegPrepKind.Invalid; }
    let plan = eng.function_plans[pi];
    let bi = module_body_index(eng, m, body);
    if bi < 0 { return RegPrepKind.Invalid; }
    let b = eng.pool.bodies[bi];
    let n = b.insns_len;
    let peak = plan.stack_peak;
    let ty = eng_subtype(eng, m.index, plan.type_index as u32);
    let locals, ok_l = reg_add(ty.len1, b.locals_len);
    if !ok_l { return RegPrepKind.Invalid; }

    var table_extra: i64 = 0;
    var memory_count: i64 = 0;
    for ins in eng.pool.insns[b.insns_start..b.insns_start + n] {
        if ins.opcode >= 0x28 && ins.opcode <= 0x3e { memory_count += 1; }
        if ins.imm_kind == wdec::IMM_BR_TABLE {
            let t1, ok1 = reg_add(wdec::pool_len(ins), 1);
            if !ok1 { return RegPrepKind.Invalid; }
            let nt, ok2 = reg_add(table_extra, t1);
            if !ok2 { return RegPrepKind.Invalid; }
            table_extra = nt;
        }
    }

    // per_edge = 2*peak^3 + 3*peak^2 + 8*peak + 1
    let p2, okp2 = reg_mul(peak, peak);
    if !okp2 { return RegPrepKind.Invalid; }
    let p3, okp3 = reg_mul(p2, peak);
    if !okp3 { return RegPrepKind.Invalid; }
    let p3_2, okp32 = reg_mul(p3, 2);
    if !okp32 { return RegPrepKind.Invalid; }
    let p2_3, okp23 = reg_mul(p2, 3);
    if !okp23 { return RegPrepKind.Invalid; }
    let p_8, okp8 = reg_mul(peak, 8);
    if !okp8 { return RegPrepKind.Invalid; }
    let pe0, okpe0 = reg_add(p3_2, p2_3);
    if !okpe0 { return RegPrepKind.Invalid; }
    let pe1, okpe1 = reg_add(pe0, p_8);
    if !okpe1 { return RegPrepKind.Invalid; }
    let per_edge, okpe = reg_add(pe1, 1);
    if !okpe { return RegPrepKind.Invalid; }

    let c0, okc0 = reg_mul(n, 20);
    if !okc0 { return RegPrepKind.Invalid; }
    let np, oknp = reg_mul(n, peak);
    if !oknp { return RegPrepKind.Invalid; }
    let c1, okc1 = reg_mul(np, 10);
    if !okc1 { return RegPrepKind.Invalid; }
    let c2, okc2 = reg_mul(n, per_edge);
    if !okc2 { return RegPrepKind.Invalid; }
    let te_w0, oktew0 = reg_add(per_edge, p_8);
    if !oktew0 { return RegPrepKind.Invalid; }
    let te_w1, oktew1 = reg_add(te_w0, 8);
    if !oktew1 { return RegPrepKind.Invalid; }
    let c3, okc3 = reg_mul(table_extra, te_w1);
    if !okc3 { return RegPrepKind.Invalid; }
    let c4, okc4 = reg_mul(locals, 2);
    if !okc4 { return RegPrepKind.Invalid; }
    let c5, okc5 = reg_mul(ty.len2, 2);
    if !okc5 { return RegPrepKind.Invalid; }
    let imp5, okimp5 = reg_mul(eng.modules[m.index].imports_len, 5);
    if !okimp5 { return RegPrepKind.Invalid; }
    let imp58, okimp58 = reg_add(imp5, 8);
    if !okimp58 { return RegPrepKind.Invalid; }
    let c6, okc6 = reg_mul(memory_count, imp58);
    if !okc6 { return RegPrepKind.Invalid; }

    var charge, ok = reg_add(c0, c1);
    if !ok { return RegPrepKind.Invalid; }
    charge, ok = reg_add(charge, c2);
    if !ok { return RegPrepKind.Invalid; }
    charge, ok = reg_add(charge, c3);
    if !ok { return RegPrepKind.Invalid; }
    charge, ok = reg_add(charge, c4);
    if !ok { return RegPrepKind.Invalid; }
    charge, ok = reg_add(charge, c5);
    if !ok { return RegPrepKind.Invalid; }
    charge, ok = reg_add(charge, c6);
    if !ok { return RegPrepKind.Invalid; }

    if charge > attempted_work { return RegPrepKind.Exhausted; }
    attempted_work -= charge;

    for vt in eng.pool.val_types[ty.start1..ty.start1 + ty.len1] {
        let _, aok = reg_admitted_type(vt);
        if !aok { return RegPrepKind.Declined; }
    }
    for vt in eng.pool.local_types[b.locals_start..b.locals_start + b.locals_len] {
        let _, aok = reg_admitted_type(vt);
        if !aok { return RegPrepKind.Declined; }
    }
    for vt in eng.pool.val_types[ty.start2..ty.start2 + ty.len2] {
        let _, aok = reg_admitted_type(vt);
        if !aok { return RegPrepKind.Declined; }
    }

    let lp, oklp = reg_add(locals, peak);
    if !oklp { return RegPrepKind.Invalid; }
    let slot_b, oksb = reg_mul(lp, 8);
    if !oksb { return RegPrepKind.Invalid; }
    let lbl_b, oklb = reg_mul(n, REG_SIZE_EXEC_LABEL);
    if !oklb { return RegPrepKind.Invalid; }
    let act_b, okab = reg_add(slot_b, lbl_b);
    if !okab { return RegPrepKind.Invalid; }
    if act_b > MAX_REG_ACTIVATION_BYTES { return RegPrepKind.Declined; }

    var tx = budget;
    var lowered = RegLoweredFunction {};
    if reg_lower(eng, m, body, tx, lowered) != RegDeclined.Ok {
        if !reg_exits_prepare(eng, m, body, tx, lowered) { return RegPrepKind.Declined; }
    }
    let ln = lowered.operations.len;
    for op in lowered.operations {
        if !reg_valid_operation(op, lowered) { return RegPrepKind.Declined; }
    }

    let vec_b, okvb = reg_mul(ln, REG_SIZE_VEC_EDGE_PLAN);
    if !okvb { return RegPrepKind.Invalid; }
    let extra, okex = reg_add(vec_b, REG_SIZE_PREPARED_FN_EXTRA);
    if !okex { return RegPrepKind.Invalid; }
    if reg_budget_reserve(tx, ln, extra) != RegDeclined.Ok { return RegPrepKind.Declined; }

    var pc_edges: RegPcEdges[>..] = [];
    pc_edges.resize(ln, RegPcEdges {});
    var edge_plans: RegEdgePlan[>..] = [];
    var move_steps: RegMoveStep[>..] = [];
    var mp = RegMovePlan {};

    var offset: i64 = 0;
    while offset < lowered.edges.len {
        let pc = lowered.edges[offset].source_pc;
        if pc < 0 || pc >= ln || pc_edges[pc].len > 0 { return RegPrepKind.Declined; }
        let first = offset;
        while offset < lowered.edges.len && lowered.edges[offset].source_pc == pc { offset += 1; }
        let glen = offset - first;
        let gbytes, okgb = reg_mul(glen, REG_SIZE_EDGE_PLAN);
        if !okgb { return RegPrepKind.Declined; }
        if reg_budget_reserve(tx, glen, gbytes) != RegDeclined.Ok { return RegPrepKind.Declined; }
        pc_edges[pc] = RegPcEdges { start: edge_plans.len, len: glen };
        for i in first..offset {
            let er = lowered.edges[i];
            let mslice = lowered.edge_moves[er.moves_start..er.moves_start + er.moves_len];
            if reg_prepare_move_plan(mslice, lowered.slots, tx, mp) != RegDeclined.Ok {
                return RegPrepKind.Declined;
            }
            let sstart = move_steps.len;
            move_steps.append(mp.steps[..]);
            edge_plans.push(RegEdgePlan {
                target: er.target, steps_start: sstart, steps_len: mp.steps.len,
                scratch: mp.scratch, work: mp.work, retained_bytes: mp.retained_bytes,
            });
        }
    }

    budget = tx;
    out.engine = lowered.engine;
    out.source = lowered.source;
    out.body = lowered.body;
    out.type_index = lowered.type_index;
    out.stack_peak = lowered.stack_peak;
    out.slots = lowered.slots;
    out.locals.append(lowered.locals[..]);
    out.results_ty.append(lowered.results_ty[..]);
    out.operations.append(lowered.operations[..]);
    out.events.append(lowered.events[..]);
    out.stack_slots.append(lowered.stack_slots[..]);
    out.targets.append(lowered.targets[..]);
    out.constants.append(lowered.constants[..]);
    out.memory.append(lowered.memory[..]);
    out.result_slots.append(lowered.result_slots[..]);
    out.program_work = lowered.program_work;
    out.program_bytes = lowered.program_bytes;
    out.lowered_work = lowered.work;
    out.lowered_bytes = lowered.retained_bytes;
    out.pc_edges.append(pc_edges[..]);
    out.edge_plans.append(edge_plans[..]);
    out.move_steps.append(move_steps[..]);
    return RegPrepKind.Complete;
}

// ---- Flat pooled PreparedModule ----

struct RegPreparedSlot {
    present: bool = false,
    engine: u64 = 0,
    source: ModuleHandle = ModuleHandle {},
    body: i64 = -1,
    type_index: i64 = -1,
    stack_peak: i64 = 0,
    slots: u32 = 0,
    locals_start: i64 = 0,
    locals_len: i64 = 0,
    results_ty_start: i64 = 0,
    results_ty_len: i64 = 0,
    ops_start: i64 = 0,
    ops_len: i64 = 0,
    stack_slots_start: i64 = 0,
    stack_slots_len: i64 = 0,
    targets_start: i64 = 0,
    targets_len: i64 = 0,
    consts_start: i64 = 0,
    consts_len: i64 = 0,
    mem_start: i64 = 0,
    mem_len: i64 = 0,
    res_slots_start: i64 = 0,
    res_slots_len: i64 = 0,
    pc_edges_start: i64 = 0,
    pc_edges_len: i64 = 0,
    edge_plans_start: i64 = 0,
    edge_plans_len: i64 = 0,
    move_steps_start: i64 = 0,
    move_steps_len: i64 = 0,
    program_work: i64 = 0,
    program_bytes: i64 = 0,
    lowered_work: i64 = 0,
    lowered_bytes: i64 = 0,
}

root struct RegPreparedModule {
    slots: RegPreparedSlot[>..<] = [],
    prepared_count: i64 = 0,
    locals: RegNumericType[>..<] = [],
    results_ty: RegNumericType[>..<] = [],
    operations: RegOperation[>..<] = [],
    events: RegSourceEvent[>..<] = [],
    stack_slots: RegStackSlot[>..<] = [],
    targets: u32[>..<] = [],
    constants: RegConstant[>..<] = [],
    memory: RegMemoryArg[>..<] = [],
    result_slots: u32[>..<] = [],
    pc_edges: RegPcEdges[>..<] = [],
    edge_plans: RegEdgePlan[>..<] = [],
    move_steps: RegMoveStep[>..<] = [],
}

fn reg_clear_prepared_module(pm: RegPreparedModule&) {
    pm.slots.clear();
    pm.prepared_count = 0;
    pm.locals.clear();
    pm.results_ty.clear();
    pm.operations.clear();
    pm.events.clear();
    pm.stack_slots.clear();
    pm.targets.clear();
    pm.constants.clear();
    pm.memory.clear();
    pm.result_slots.clear();
    pm.pc_edges.clear();
    pm.edge_plans.clear();
    pm.move_steps.clear();
}

fn reg_module_store_fn(pm: RegPreparedModule&, f: const RegPreparedFn&) -> RegPreparedSlot {
    let slot = RegPreparedSlot {
        present: true,
        engine: f.engine, source: f.source, body: f.body, type_index: f.type_index,
        stack_peak: f.stack_peak, slots: f.slots,
        locals_start: pm.locals.len, locals_len: f.locals.len,
        results_ty_start: pm.results_ty.len, results_ty_len: f.results_ty.len,
        ops_start: pm.operations.len, ops_len: f.operations.len,
        stack_slots_start: pm.stack_slots.len, stack_slots_len: f.stack_slots.len,
        targets_start: pm.targets.len, targets_len: f.targets.len,
        consts_start: pm.constants.len, consts_len: f.constants.len,
        mem_start: pm.memory.len, mem_len: f.memory.len,
        res_slots_start: pm.result_slots.len, res_slots_len: f.result_slots.len,
        pc_edges_start: pm.pc_edges.len, pc_edges_len: f.pc_edges.len,
        edge_plans_start: pm.edge_plans.len, edge_plans_len: f.edge_plans.len,
        move_steps_start: pm.move_steps.len, move_steps_len: f.move_steps.len,
        program_work: f.program_work, program_bytes: f.program_bytes,
        lowered_work: f.lowered_work, lowered_bytes: f.lowered_bytes,
    };
    pm.locals.append(f.locals[..]);
    pm.results_ty.append(f.results_ty[..]);
    pm.operations.append(f.operations[..]);
    pm.events.append(f.events[..]);
    pm.stack_slots.append(f.stack_slots[..]);
    pm.targets.append(f.targets[..]);
    pm.constants.append(f.constants[..]);
    pm.memory.append(f.memory[..]);
    pm.result_slots.append(f.result_slots[..]);
    pm.pc_edges.append(f.pc_edges[..]);
    pm.edge_plans.append(f.edge_plans[..]);
    pm.move_steps.append(f.move_steps[..]);
    return slot;
}

fn reg_module_load_fn(pm: const RegPreparedModule&, body: i64, out: RegPreparedFn&) -> bool {
    reg_clear_prepared_fn(out);
    if body < 0 || body >= pm.slots.len || !pm.slots[body].present { return false; }
    let s = pm.slots[body];
    out.engine = s.engine;
    out.source = s.source;
    out.body = s.body;
    out.type_index = s.type_index;
    out.stack_peak = s.stack_peak;
    out.slots = s.slots;
    out.locals.append(pm.locals[s.locals_start..s.locals_start + s.locals_len]);
    out.results_ty.append(pm.results_ty[s.results_ty_start..s.results_ty_start + s.results_ty_len]);
    out.operations.append(pm.operations[s.ops_start..s.ops_start + s.ops_len]);
    out.events.append(pm.events[s.ops_start..s.ops_start + s.ops_len]);
    out.stack_slots.append(pm.stack_slots[s.stack_slots_start..s.stack_slots_start + s.stack_slots_len]);
    out.targets.append(pm.targets[s.targets_start..s.targets_start + s.targets_len]);
    out.constants.append(pm.constants[s.consts_start..s.consts_start + s.consts_len]);
    out.memory.append(pm.memory[s.mem_start..s.mem_start + s.mem_len]);
    out.result_slots.append(pm.result_slots[s.res_slots_start..s.res_slots_start + s.res_slots_len]);
    out.pc_edges.append(pm.pc_edges[s.pc_edges_start..s.pc_edges_start + s.pc_edges_len]);
    out.edge_plans.append(pm.edge_plans[s.edge_plans_start..s.edge_plans_start + s.edge_plans_len]);
    out.move_steps.append(pm.move_steps[s.move_steps_start..s.move_steps_start + s.move_steps_len]);
    out.program_work = s.program_work;
    out.program_bytes = s.program_bytes;
    out.lowered_work = s.lowered_work;
    out.lowered_bytes = s.lowered_bytes;
    return true;
}

fn reg_prepare_module(eng: Engine&, m: ModuleHandle, out: RegPreparedModule&) -> bool {
    reg_clear_prepared_module(out);
    if !module_handle_valid(eng, m) { return false; }
    if eng.modules[m.index].plan_index < 0 { return false; }
    let count = eng.modules[m.index].bodies_len;
    let ib0, ok0 = reg_mul(count, REG_SIZE_OPT_PREPARED_FN);
    if !ok0 { return false; }
    let index_bytes, ok1 = reg_add(ib0, REG_SIZE_PREPARED_MODULE);
    if !ok1 || count > MAX_REG_WORK || index_bytes > MAX_REG_BYTES { return false; }

    var budget = reg_budget_new(MAX_REG_WORK, MAX_REG_BYTES);
    if reg_budget_reserve(budget, count, index_bytes) != RegDeclined.Ok { return false; }
    out.slots.resize(count, RegPreparedSlot {});
    var attempted = MAX_REG_WORK - count;
    var tmp = RegPreparedFn {};
    for body in count {
        let kind = reg_prepare_function(eng, m, body, budget, attempted, tmp);
        if kind == RegPrepKind.Complete {
            out.slots[body] = reg_module_store_fn(out, tmp);
            out.prepared_count += 1;
        } else if kind == RegPrepKind.Exhausted {
            break;
        } else if kind == RegPrepKind.Invalid {
            reg_clear_prepared_module(out);
            return false;
        }
    }
    return true;
}

// ---- Activation, bindings, materialization, step execution, and P144 tracker ----

fn reg_val_bits(v: wtype::Value, expected: RegNumericType) -> u64, bool {
    if expected == RegNumericType.I32 && v.kind == wtype::ValKind.I32 { return (v.lo as! u32) as u64, true; }
    if expected == RegNumericType.I64 && v.kind == wtype::ValKind.I64 { return v.lo, true; }
    if expected == RegNumericType.F32 && v.kind == wtype::ValKind.F32 { return (v.lo as! u32) as u64, true; }
    if expected == RegNumericType.F64 && v.kind == wtype::ValKind.F64 { return v.lo, true; }
    return 0, false;
}

fn reg_bits_to_val(ty: RegNumericType, bits: u64) -> wtype::Value {
    if ty == RegNumericType.I32 { return wtype::val_u32(bits as! u32); }
    if ty == RegNumericType.I64 { return wtype::val_u64(bits); }
    if ty == RegNumericType.F32 { return wtype::val_f32_bits(bits as! u32); }
    return wtype::val_f64_bits(bits);
}

fn reg_bindings_for_fn(s: const Store&, inst_id: i64, f: const RegPreparedFn&) -> bool {
    if inst_id < 0 || inst_id >= s.instances.len { return false; }
    let inst = s.instances[inst_id];
    for arg in f.memory {
        if (arg.memory as i64) >= inst.mems_len { return false; }
        let maddr = store_inst_mem(s, inst_id, arg.memory);
        if (maddr as i64) >= s.mems.len { return false; }
        let mem = s.mems[maddr];
        if !reg_memory_eligible(mem.ty) || synchronized_access(mem) { return false; }
    }
    return true;
}

fn reg_bindings_admitted(s: const Store&, pm: const RegPreparedModule&, inst_id: i64, body: i64) -> bool {
    if inst_id < 0 || inst_id >= s.instances.len || body < 0 || body >= pm.slots.len || !pm.slots[body].present {
        return false;
    }
    let slot = pm.slots[body];
    let inst = s.instances[inst_id];
    for arg in pm.memory[slot.mem_start..slot.mem_start + slot.mem_len] {
        if (arg.memory as i64) >= inst.mems_len { return false; }
        let maddr = store_inst_mem(s, inst_id, arg.memory);
        if (maddr as i64) >= s.mems.len { return false; }
        let mem = s.mems[maddr];
        if !reg_memory_eligible(mem.ty) || synchronized_access(mem) { return false; }
    }
    return true;
}

root struct RegActivation {
    active: bool = false,
    body: i64 = -1,
    pc: i64 = 0,
    slots: u64[>..<] = [],
    slots_cap: i64 = 0,
    labels_cap: i64 = 0,
    artifact_id: i64 = -1,
}

fn reg_clear_activation(a: RegActivation&) {
    a.active = false;
    a.body = -1;
    a.pc = 0;
    a.slots.clear();
    a.slots_cap = 0;
    a.labels_cap = 0;
    a.artifact_id = -1;
}

fn reg_activation_bytes(a: const RegActivation&) -> i64 {
    return a.slots_cap * 8 + a.labels_cap * REG_SIZE_EXEC_LABEL;
}

fn reg_activate_fn(eng: const Engine&, m: ModuleHandle, f: const RegPreparedFn&, body: i64,
        locals: const wtype::Value[:], artifact_id: i64, out: RegActivation&) -> bool {
    reg_clear_activation(out);
    if !reg_prepared_fn_matches(eng, m, f, body) { return false; }
    if f.events.len == 0 || f.locals.len != locals.len { return false; }
    let count = f.slots as i64;
    let lbl_cap = f.pc_edges.len;
    let sb, ok0 = reg_mul(count, 8);
    if !ok0 { return false; }
    let lb, ok1 = reg_mul(lbl_cap, REG_SIZE_EXEC_LABEL);
    if !ok1 { return false; }
    let total, ok2 = reg_add(sb, lb);
    if !ok2 || total > MAX_REG_ACTIVATION_BYTES { return false; }
    for ty, i in f.locals {
        let bits, ok = reg_val_bits(locals[i], ty);
        if !ok { out.slots.clear(); return false; }
        out.slots.push(bits);
    }
    out.slots.resize(count, 0);
    out.slots_cap = count;
    out.labels_cap = lbl_cap;
    out.active = true;
    out.body = body;
    out.pc = 0;
    out.artifact_id = artifact_id;
    return true;
}

fn reg_materialize_fn(eng: const Engine&, m: ModuleHandle, f: const RegPreparedFn&,
        act: const RegActivation&, locals_out: wtype::Value[>..]&, stack_out: wtype::Value[>..]&,
        base: i64) -> wtype::Error {
    if !act.active || !reg_prepared_fn_matches(eng, m, f, act.body) {
        return wtype::err_trap(wtype::TrapCode.Other, "register materialization identity");
    }
    if act.pc < 0 || act.pc >= f.events.len {
        return wtype::err_trap(wtype::TrapCode.Other, "register materialization identity");
    }
    let ev = f.events[act.pc];
    for ty, i in f.locals {
        if i >= act.slots.len || i >= locals_out.len {
            return wtype::err_trap(wtype::TrapCode.Other, "register slot index");
        }
        locals_out[i] = reg_bits_to_val(ty, act.slots[i]);
    }
    stack_out.resize(base, wtype::Value {});
    for idx in (ev.stack_start as i64)..(ev.stack_end as i64) {
        let ss = f.stack_slots[idx];
        if (ss.slot as i64) >= act.slots.len {
            return wtype::err_trap(wtype::TrapCode.Other, "register slot index");
        }
        stack_out.push(reg_bits_to_val(ss.ty, act.slots[ss.slot]));
    }
    return wtype::err_ok();
}

enum RegStepKind {
    Continue,
    Return,
    ExitToDecoded,
    Error,
}

fn reg_step_fn(eng: const Engine&, s: Store&, m: ModuleHandle, inst_id: i64, f: const RegPreparedFn&,
        act: RegActivation&, stack_out: wtype::Value[>..]&, base: i64) -> RegStepKind, wtype::Error {
    if !act.active || act.pc < 0 || act.pc >= f.operations.len {
        return RegStepKind.Error, wtype::err_trap(wtype::TrapCode.Other, "register operation pc");
    }
    let pc = act.pc;
    let op = f.operations[pc];
    if op.kind == ROP_EXIT_TO_DECODED {
        act.active = false;
        return RegStepKind.ExitToDecoded, wtype::err_ok();
    }
    let opc = f.events[pc].opcode;
    let counters = s.perf;
    if counters {
        counter_add(counters.source_dispatches, 1);
        counter_add(counters.register_steps, 1);
    }
    var next: i64 = pc + 1;
    if op.kind == ROP_MOVE {
        act.slots[op.b] = act.slots[op.a];
    } else if op.kind == ROP_CONST {
        act.slots[op.b] = f.constants[op.a].bits;
    } else if op.kind == ROP_UNARY {
        let a = act.slots[op.a];
        let v, e = if reg_int_supported(op.opcode) { reg_int_unary(op.opcode, a) } else { reg_float_unary(op.opcode, a) };
        if !wtype::err_is_ok(e) { return RegStepKind.Error, e; }
        act.slots[op.b] = v;
    } else if op.kind == ROP_BINARY {
        let a = act.slots[op.a];
        let b = act.slots[op.b];
        let v, e = if reg_int_supported(op.opcode) { reg_int_binary(op.opcode, a, b) } else { reg_float_binary(op.opcode, a, b) };
        if !wtype::err_is_ok(e) { return RegStepKind.Error, e; }
        act.slots[op.c] = v;
    } else if op.kind == ROP_JUMP {
        next = op.a as i64;
    } else if op.kind == ROP_BRANCH {
        next = if (act.slots[op.a] as! u32) != 0 { op.b as i64 } else { op.c as i64 };
    } else if op.kind == ROP_TABLE {
        let which = (act.slots[op.a] as! u32) as i64;
        let ts = op.b as i64;
        let te = op.c as i64;
        let tlen = te - ts;
        let idx = if which < tlen { ts + which } else { te - 1 };
        next = f.targets[idx] as i64;
    } else if op.kind == ROP_MEMORY {
        let arg = f.memory[op.a];
        let loaded, has_val, e = reg_memory_access(s, inst_id, arg, opc, act.slots[op.b], act.slots[op.c]);
        if !wtype::err_is_ok(e) { return RegStepKind.Error, e; }
        if has_val { act.slots[op.c] = loaded; }
    } else if op.kind == ROP_EXIT {
        stack_out.resize(base, wtype::Value {});
        let rs = op.a as i64;
        for ty, i in f.results_ty {
            let slot = f.result_slots[rs + i];
            stack_out.push(reg_bits_to_val(ty, act.slots[slot]));
        }
        return RegStepKind.Return, wtype::err_ok();
    }

    let pe = f.pc_edges[pc];
    for ei in pe.start..pe.start + pe.len {
        let ep = f.edge_plans[ei];
        if ep.target == next {
            let steps = f.move_steps[ep.steps_start..ep.steps_start + ep.steps_len];
            if !reg_apply_moves(steps, act.slots[..]) {
                return RegStepKind.Error, wtype::err_trap(wtype::TrapCode.Other, "register move failed");
            }
            break;
        }
    }
    if next == f.pc_edges.len {
        stack_out.resize(base, wtype::Value {});
        for ty, i in f.results_ty {
            stack_out.push(reg_bits_to_val(ty, act.slots[f.locals.len + i]));
        }
        return RegStepKind.Return, wtype::err_ok();
    }
    act.pc = next;
    return RegStepKind.Continue, wtype::err_ok();
}

// ---- P144 Register activation working-byte tracker ----

struct RegActivationSnapshot {
    current_bytes: i64 = 0,
    peak_bytes: i64 = 0,
    current_frames: i64 = 0,
    peak_frames: i64 = 0,
    active_scopes: i64 = 0,
    overflowed: bool = false,
}

struct RegScopeEntry {
    bytes: i64 = 0,
    frames: i64 = 0,
}

root struct RegActivationTracker {
    snap: RegActivationSnapshot = RegActivationSnapshot {},
    scopes: RegScopeEntry[>..<] = [],
}

fn reg_tracker_enter_scope(t: RegActivationTracker&) -> i64 {
    let id = t.scopes.len;
    t.scopes.push(RegScopeEntry {});
    t.snap.active_scopes = t.scopes.len;
    return id;
}

fn reg_tracker_observe_scope(t: RegActivationTracker&, scope_id: i64, bytes: i64, frames: i64) {
    if scope_id < 0 || scope_id >= t.scopes.len { return; }
    let prev = t.scopes[scope_id];
    t.snap.current_bytes -= prev.bytes;
    t.snap.current_frames -= prev.frames;
    t.scopes[scope_id] = RegScopeEntry { bytes: bytes, frames: frames };
    let nb, okb = reg_add(t.snap.current_bytes, bytes);
    let nf, okf = reg_add(t.snap.current_frames, frames);
    if !okb || !okf {
        t.snap.overflowed = true;
    } else {
        t.snap.current_bytes = nb;
        t.snap.current_frames = nf;
        if nb > t.snap.peak_bytes { t.snap.peak_bytes = nb; }
        if nf > t.snap.peak_frames { t.snap.peak_frames = nf; }
    }
}

fn reg_tracker_leave_scope(t: RegActivationTracker&, scope_id: i64) {
    if scope_id < 0 || scope_id >= t.scopes.len { return; }
    let prev = t.scopes[scope_id];
    t.snap.current_bytes -= prev.bytes;
    t.snap.current_frames -= prev.frames;
    for i in scope_id..t.scopes.len - 1 { t.scopes[i] = t.scopes[i + 1]; }
    let _ = t.scopes.pop();
    t.snap.active_scopes = t.scopes.len;
}

fn reg_tracker_reset(t: RegActivationTracker&) -> bool {
    if t.snap.active_scopes > 0 { return false; }
    t.snap = RegActivationSnapshot {};
    return true;
}
