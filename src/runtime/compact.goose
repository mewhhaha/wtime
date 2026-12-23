namespace wrt;

import std;
import types.types;
import decode.module;
import runtime.store;
import runtime.plan;
import runtime.effects;

// Optional metadata for validated bodies. A compact record does not
// authorize execution or change the execution policy.
const COMPACT_SIDE: u16 = 8;
const COMPACT_WORK: i64 = 100000;
const COMPACT_BYTES: i64 = 1048576;

enum CompactStatus { Ready, Plan, Budget, Unsupported, Verification }

struct CompactOp {
    opcode: u16,
    form: u16 = 0,
    aux: u32 = 0,
    payload: u64 = 0,
}

struct CompactOrigin {
    pc: i64,
    opcode: u16,
    effect: Effect,
    fuel: u8 = 1,
    checkpoint: bool = true,
}

root struct CompactFunction {
    engine: u64 = 0,
    source: ModuleHandle = ModuleHandle {},
    body: i64 = -1,
    type_index: i64 = -1,
    work: i64 = 0,
    retained_bytes: i64 = 0,
    ops: CompactOp[>..<] = [],
    origins: CompactOrigin[>..<] = [],
    sides: wdec::Instruction[>..<] = [],
    targets: u32[>..<] = [],
    catches: wdec::CatchRec[>..<] = [],
    handlers: wdec::ResumeHandlerRec[>..<] = [],
    types: wtype::ValType[>..<] = [],
}

fn compact_op(ins: wdec::Instruction, side: u32) -> CompactOp {
    let k = ins.imm_kind;
    var op = CompactOp { opcode: ins.opcode, .. };
    if k <= wdec::IMM_BLOCK {
        op.form = k;
        if k == wdec::IMM_INDEX || k == wdec::IMM_PAIR { op.aux = ins.a; }
        if k == wdec::IMM_PAIR { op.payload = ins.b; }
        if k == wdec::IMM_BLOCK { op.payload = ins.u64_val; }
    } else if k >= wdec::IMM_I32 && k <= wdec::IMM_F64 {
        op.form = 4+(k-wdec::IMM_I32);
        op.payload = if k == wdec::IMM_I32 || k == wdec::IMM_F32 { ins.a as u64 } else { ins.u64_val };
    } else {
        op.form = COMPACT_SIDE;
        op.aux = side;
    }
    return op;
}

// Charges follow the 64-bit reference layout. An element in a compound
// operand is counted once each for sizing, copying and verification.
fn compact_element_bytes(ins: wdec::Instruction) -> i64 {
    let k = ins.imm_kind;
    if k == wdec::IMM_BR_TABLE { return 4; }
    if k == wdec::IMM_TYPES { return 12; }
    if k == wdec::IMM_TRY_TABLE && ins.aux <= 1 { return 16; }
    if k == wdec::IMM_RESUME && ins.aux <= 1 { return 12; }
    if k == wdec::IMM_BLOCK_TYPE || k == wdec::IMM_MEMARG || k == wdec::IMM_MEMLANE
        || k == wdec::IMM_BYTES16 || k == wdec::IMM_HEAP || k == wdec::IMM_CAST { return 0; }
    return -1;
}

fn compact_cost(eng: const Engine&, b: wdec::FunctionBodyRec, work_limit: i64, byte_limit: i64) -> CompactStatus,i64,i64 {
    let work_cap = if work_limit < COMPACT_WORK { work_limit } else { COMPACT_WORK };
    let byte_cap = if byte_limit < COMPACT_BYTES { byte_limit } else { COMPACT_BYTES };
    var work = 6*b.insns_len;
    var bytes = 128+40*b.insns_len;
    if work > work_cap || bytes > byte_cap { return CompactStatus.Budget,0,0; }
    for pc in b.insns_len {
        let ins = eng.pool.insns[b.insns_start+pc];
        if compact_op(ins,0).form != COMPACT_SIDE { continue; }
        let width = compact_element_bytes(ins);
        if width < 0 { return CompactStatus.Unsupported,0,0; }
        bytes += 48;
        if width > 0 {
            if (wdec::pool_len(ins) as u64) > ((work_cap-work)/3) as u64 { return CompactStatus.Budget,0,0; }
            let n = wdec::pool_len(ins);
            work += 3*n;
            bytes += width*n;
        }
        if bytes > byte_cap { return CompactStatus.Budget,0,0; }
    }
    return CompactStatus.Ready,work,bytes;
}

fn compact_side(pool: const wdec::Module&, c: CompactFunction&, ins: wdec::Instruction) {
    var side = ins;
    let start = wdec::pool_start(ins);
    if ins.imm_kind == wdec::IMM_BR_TABLE {
        wdec::set_pool_start(side, c.targets.len);
        c.targets.append(pool.u32_pool[start..start+wdec::pool_len(ins)]);
    } else if ins.imm_kind == wdec::IMM_TYPES {
        wdec::set_pool_start(side, c.types.len);
        c.types.append(pool.val_types[start..start+wdec::pool_len(ins)]);
    } else if ins.imm_kind == wdec::IMM_TRY_TABLE {
        wdec::set_pool_start(side, c.catches.len);
        c.catches.append(pool.catches[start..start+wdec::pool_len(ins)]);
    } else if ins.imm_kind == wdec::IMM_RESUME {
        wdec::set_pool_start(side, c.handlers.len);
        c.handlers.append(pool.resume_handlers[start..start+wdec::pool_len(ins)]);
    }
    c.sides.push(side);
}

fn compact_origin(pc: i64, opcode: u16) -> CompactOrigin {
    return CompactOrigin { pc: pc, opcode: opcode, effect: source_effect(opcode), .. };
}

fn compact_slice<T>(src: const T[:], dest: const T[:], start: i64, count: i64, at: i64&) -> bool {
    if count > dest.len-at || src[start..start+count] != dest[at..at+count] { return false; }
    at += count;
    return true;
}

fn verify_compact(eng: const Engine&, m: ModuleHandle, c: const CompactFunction&) -> bool {
    if c.engine != eng.engine_id || c.source != m { return false; }
    let pi = function_plan_index(eng,m,c.body);
    if pi < 0 || eng.function_plans[pi].body != c.body || eng.function_plans[pi].type_index != c.type_index { return false; }
    let b = eng.pool.bodies[module_body_index(eng,m,c.body)];
    if c.ops.len != b.insns_len || c.origins.len != b.insns_len { return false; }
    let status,work,bytes = compact_cost(eng,b,COMPACT_WORK,COMPACT_BYTES);
    if status != CompactStatus.Ready || work != c.work || bytes != c.retained_bytes { return false; }
    var sides: i64 = 0;
    var targets: i64 = 0;
    var types: i64 = 0;
    var catches: i64 = 0;
    var handlers: i64 = 0;
    for op,pc in c.ops {
        let ins = eng.pool.insns[b.insns_start+pc];
        if c.origins[pc] != compact_origin(pc,ins.opcode) || op != compact_op(ins,sides as u32) { return false; }
        if op.form != COMPACT_SIDE { continue; }
        if sides >= c.sides.len { return false; }
        // Never index either pool with metadata from the candidate.
        var expected = ins;
        let start = wdec::pool_start(ins);
        if ins.imm_kind == wdec::IMM_BR_TABLE {
            wdec::set_pool_start(expected, targets);
            if !compact_slice(eng.pool.u32_pool,c.targets,start,wdec::pool_len(ins),targets) { return false; }
        } else if ins.imm_kind == wdec::IMM_TYPES {
            wdec::set_pool_start(expected, types);
            if !compact_slice(eng.pool.val_types,c.types,start,wdec::pool_len(ins),types) { return false; }
        } else if ins.imm_kind == wdec::IMM_TRY_TABLE {
            wdec::set_pool_start(expected, catches);
            if !compact_slice(eng.pool.catches,c.catches,start,wdec::pool_len(ins),catches) { return false; }
        } else if ins.imm_kind == wdec::IMM_RESUME {
            wdec::set_pool_start(expected, handlers);
            if !compact_slice(eng.pool.resume_handlers,c.handlers,start,wdec::pool_len(ins),handlers) { return false; }
        }
        if c.sides[sides] != expected { return false; }
        sides += 1;
    }
    return sides == c.sides.len && targets == c.targets.len && types == c.types.len &&
        catches == c.catches.len && handlers == c.handlers.len;
}

fn clear_compact(c: CompactFunction&) {
    c.engine = 0;
    c.source = ModuleHandle {};
    c.body = -1;
    c.type_index = -1;
    c.work = 0;
    c.retained_bytes = 0;
    c.ops.clear();
    c.origins.clear();
    c.sides.clear();
    c.targets.clear();
    c.types.clear();
    c.catches.clear();
    c.handlers.clear();
}

fn prepare_compact(eng: const Engine&, m: ModuleHandle, body: i64, c: CompactFunction&,
                   work_limit: i64 = COMPACT_WORK, byte_limit: i64 = COMPACT_BYTES) -> CompactStatus {
    clear_compact(c);
    let pi = function_plan_index(eng,m,body);
    if pi < 0 || eng.function_plans[pi].body != body { return CompactStatus.Plan; }
    let b = eng.pool.bodies[module_body_index(eng,m,body)];
    let status,work,bytes = compact_cost(eng,b,work_limit,byte_limit);
    if status != CompactStatus.Ready { return status; }
    for pc in b.insns_len {
        let ins = eng.pool.insns[b.insns_start+pc];
        let op = compact_op(ins,c.sides.len as u32);
        if op.form == COMPACT_SIDE { compact_side(eng.pool,c,ins); }
        c.ops.push(op);
        c.origins.push(compact_origin(pc,ins.opcode));
    }
    c.engine = eng.engine_id;
    c.source = m;
    c.body = body;
    c.type_index = eng.function_plans[pi].type_index;
    c.work = work;
    c.retained_bytes = bytes;
    if !verify_compact(eng,m,c) { clear_compact(c); return CompactStatus.Verification; }
    return CompactStatus.Ready;
}
