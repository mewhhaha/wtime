namespace wrt;

import std;
import decode.module;
import runtime.store;
import runtime.plan;
import runtime.effects;
import runtime.compact;
import runtime.compact_calls;

root struct CompactPrefix {
    engine: u64 = 0,
    source: ModuleHandle = ModuleHandle {},
    body: i64 = -1,
    type_index: i64 = -1,
    ops: CompactOp[>..<] = [],
    boundary: CompactOrigin = CompactOrigin {-1,0,Effect {EffectFamily.Barrier,true,true,true,false},0,false},
    has_calls: bool = false,
    work: i64 = 0,
    bytes: i64 = 0,
}

fn compact_integer_op(op: u16) -> bool {
    return (op >= 0x45 && op <= 0x5a) || (op >= 0x67 && op <= 0x6c) || (op >= 0x71 && op <= 0x7e) ||
           (op >= 0x83 && op <= 0x8a) || op == 0xa7 || op == 0xac || op == 0xad || (op >= 0xc0 && op <= 0xc4);
}

fn prefix_eligible(ins: wdec::Instruction, calls: const CompactCallTypes&) -> bool {
    let op = ins.opcode;
    if op == 0x10 {
        return ins.imm_kind == wdec::IMM_INDEX && ins.a < calls.entries.len && calls.entries[ins.a].numeric;
    }
    if op >= 0x20 && op <= 0x22 { return ins.imm_kind == wdec::IMM_INDEX; }
    if op == 0x41 { return ins.imm_kind == wdec::IMM_I32; }
    if op == 0x42 { return ins.imm_kind == wdec::IMM_I64; }
    return ins.imm_kind == wdec::IMM_NONE && (op == 1 || op == 0x1a || op == 0x1b || compact_integer_op(op));
}

// Bound the operands before multiplication. The remaining work covers
// the first decoded instruction after the sequence, even at entry.
fn compact_prefix_cost(count: i64, declarations: i64) -> i64,i64 {
    if count < 0 || declarations < 0 || count > COMPACT_WORK/8 || declarations > COMPACT_WORK/2 { return -1,-1; }
    return 8*count+2*declarations+8,112+16*count;
}

fn verify_compact_prefix(eng: const Engine&, m: ModuleHandle, calls: const CompactCallTypes&,
        p: const CompactPrefix&, work_limit: i64 = COMPACT_WORK, byte_limit: i64 = COMPACT_BYTES) -> bool {
    if p.engine != eng.engine_id || p.source != m || calls.source != m || calls.engine != eng.engine_id { return false; }
    let pi = function_plan_index(eng,m,p.body);
    if pi < 0 { return false; }
    let plan = eng.function_plans[pi];
    if plan.body != p.body || p.type_index != plan.type_index { return false; }
    let ty = eng_subtype(eng,m.index,plan.type_index as u32);
    let b = eng.pool.bodies[module_body_index(eng,m,p.body)];
    let n = p.ops.len;
    if n == 0 || n >= b.insns_len { return false; }
    let work,bytes = compact_prefix_cost(n,ty.len1+ty.len2+b.locals_len);
    if work < 0 || work != p.work || bytes != p.bytes ||
       work > min(work_limit,COMPACT_WORK) || bytes > min(byte_limit,COMPACT_BYTES) { return false; }
    let next = eng.pool.insns[b.insns_start+n];
    if prefix_eligible(next,calls) || p.boundary != compact_origin(n,next.opcode) { return false; }
    var has_calls = false;
    for op,pc in p.ops {
        let ins = eng.pool.insns[b.insns_start+pc];
        if !prefix_eligible(ins,calls) || op != compact_op(ins,0) { return false; }
        if op.opcode == 0x10 { has_calls = true; }
    }
    return has_calls == p.has_calls;
}

fn clear_compact_prefix(p: CompactPrefix&) {
    p.ops.clear();
    p.engine = 0;
    p.source = ModuleHandle {};
    p.body = -1;
    p.type_index = -1;
    p.boundary = CompactOrigin {-1,0,Effect {EffectFamily.Barrier,true,true,true,false},0,false};
    p.has_calls = false;
    p.work = 0;
    p.bytes = 0;
}

// Retain the longest eligible sequence at entry. The boundary records
// the next opcode and its original fuel and interruption obligations.
fn prepare_compact_prefix(eng: const Engine&, m: ModuleHandle, body: i64, calls: const CompactCallTypes&,
        p: CompactPrefix&, work_limit: i64 = COMPACT_WORK, byte_limit: i64 = COMPACT_BYTES) -> CompactStatus {
    clear_compact_prefix(p);
    let pi = function_plan_index(eng,m,body);
    if pi < 0 || calls.source != m || calls.engine != eng.engine_id { return CompactStatus.Plan; }
    let plan = eng.function_plans[pi];
    if plan.body != body { return CompactStatus.Plan; }
    let ty = eng_subtype(eng,m.index,plan.type_index as u32);
    let b = eng.pool.bodies[module_body_index(eng,m,body)];
    let declarations = ty.len1+ty.len2+b.locals_len;
    let limit = min(work_limit,COMPACT_WORK);
    var n: i64 = 0;
    while n < b.insns_len {
        let charge,_ = compact_prefix_cost(n,declarations);
        if charge < 0 || charge > limit { return CompactStatus.Budget; }
        if !prefix_eligible(eng.pool.insns[b.insns_start+n],calls) { break; }
        n += 1;
    }
    if n == 0 || n == b.insns_len { return CompactStatus.Unsupported; }
    let work,bytes = compact_prefix_cost(n,declarations);
    if bytes > min(byte_limit,COMPACT_BYTES) { return CompactStatus.Budget; }
    for ins in eng.pool.insns[b.insns_start..b.insns_start+n] {
        p.ops.push(compact_op(ins,0));
        if ins.opcode == 0x10 { p.has_calls = true; }
    }
    p.body = body;
    p.type_index = plan.type_index;
    p.engine = eng.engine_id;
    p.source = m;
    p.boundary = compact_origin(n,eng.pool.insns[b.insns_start+n].opcode);
    p.work = work;
    p.bytes = bytes;
    if !verify_compact_prefix(eng,m,calls,p,work_limit,byte_limit) {
        clear_compact_prefix(p);
        return CompactStatus.Verification;
    }
    return CompactStatus.Ready;
}
