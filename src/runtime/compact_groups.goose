namespace wrt;

import std;
import types.types;
import decode.module;
import runtime.store;
import runtime.plan;
import runtime.effects;
import runtime.compact;
import runtime.compact_map;

// Consecutive i32 operations with no incoming edge to an interior pc.
// For three operations, rhs is a local. For four it is the constant bits.
struct CompactPattern {
    first: i64 = -1,
    length: i64 = 0,
    input: u32 = 0,
    rhs: u32 = 0,
    output: u32 = 0,
}

root struct CompactFusions {
    starts: u16[>..<] = [],
    patterns: CompactPattern[>..<] = [],
    bytes: i64 = 0,
    work: i64 = 0,
}

fn compact_i32_local(params: const wtype::ValType[:], locals: const wtype::ValType[:], index: u32) -> bool {
    if index < params.len { return params[index].kind == wtype::ValKind.I32; }
    let i = (index as i64)-params.len;
    return i < locals.len && locals[i].kind == wtype::ValKind.I32;
}

fn recognize_fusion(ops: const CompactOp[:], pc: i64, params: const wtype::ValType[:],
        locals: const wtype::ValType[:], entries: const bool[:]) -> CompactPattern {
    if pc < 0 || pc > ops.len-3 || entries.len < ops.len { return CompactPattern {}; }
    let a = ops[pc];
    let b = ops[pc+1];
    let add = CompactOp {opcode:0x6a,..};
    if a.opcode != 0x20 || a.form != 1 || !compact_i32_local(params,locals,a.aux) ||
       ops[pc+2] != add || entries[pc+1] || entries[pc+2] { return CompactPattern {}; }
    if b.opcode == 0x20 && b.form == 1 && compact_i32_local(params,locals,b.aux) {
        return CompactPattern {pc,3,a.aux,b.aux,0};
    }
    if b.opcode == 0x41 && b.form == 4 && pc+3 < ops.len && !entries[pc+3] {
        let d = ops[pc+3];
        if d.opcode == 0x21 && d.form == 1 && compact_i32_local(params,locals,d.aux) {
            return CompactPattern {pc,4,a.aux,b.payload as! u32,d.aux};
        }
    }
    return CompactPattern {};
}

fn prepare_compact_fusions(eng: const Engine&, m: ModuleHandle, c: const CompactFunction&,
        map: const CompactMap&, out: CompactFusions&, work_limit: i64 = COMPACT_WORK,
        byte_limit: i64 = COMPACT_BYTES) -> CompactStatus {
    out.starts.clear();
    out.patterns.clear();
    out.work = 0;
    out.bytes = 0;
    let pi = function_plan_index(eng,m,c.body);
    if pi < 0 || c.engine != eng.engine_id || c.source != m || c.type_index != eng.function_plans[pi].type_index ||
        map.engine != c.engine || map.source != m || map.body != c.body { return CompactStatus.Verification; }
    let ty = eng_subtype(eng,m.index,c.type_index as u32);
    let b = eng.pool.bodies[module_body_index(eng,m,c.body)];
    let params = eng.pool.val_types[ty.start1..ty.start1+ty.len1];
    let locals = eng.pool.local_types[b.locals_start..b.locals_start+b.locals_len];
    for t in params { if t.kind == wtype::ValKind.Ref { return CompactStatus.Ready; } }
    for t in locals { if t.kind == wtype::ValKind.Ref { return CompactStatus.Ready; } }
    let n = c.ops.len;
    if n != b.insns_len || n != map.successors.len { return CompactStatus.Verification; }
    let limit = min(byte_limit,COMPACT_BYTES);
    let max_work = min(work_limit,COMPACT_WORK);
    var work = 16*n+2*(params.len+locals.len);
    if work > max_work || n+1 > limit { return CompactStatus.Budget; }
    var entries: bool[>..] = [];
    entries.resize(n+1,false);
    for pc in n {
        let targets,present = compact_targets(map,pc);
        if !present { return CompactStatus.Verification; }
        work += 2*targets.len;
        if work > max_work { return CompactStatus.Budget; }
        for t in targets {
            if t < 0 || t > n { return CompactStatus.Verification; }
            if t != pc+1 { entries[t] = true; }
        }
    }
    var pc: i64 = 0;
    var count: i64 = 0;
    while pc < n {
        let pattern = recognize_fusion(c.ops,pc,params,locals,entries);
        if pattern.length == 0 { pc += 1; continue; }
        count += 1;
        pc += pattern.length;
    }
    if count == 0 { return CompactStatus.Ready; }
    // Reference layout, with an additional byte per potential entry
    // including the terminal position while constructing the directory.
    let bytes = 64+2*n+24*count;
    if count > 65535 || bytes+n+1 > limit { return CompactStatus.Budget; }
    out.starts.resize(n,0);
    pc = 0;
    while pc < n {
        let pattern = recognize_fusion(c.ops,pc,params,locals,entries);
        if pattern.length == 0 { pc += 1; continue; }
        out.patterns.push(pattern);
        out.starts[pc] = out.patterns.len as u16;
        pc += pattern.length;
    }
    out.bytes = bytes;
    out.work = work;
    return CompactStatus.Ready;
}

fn verify_compact_fusions(eng: const Engine&, m: ModuleHandle, c: const CompactFunction&,
        map: const CompactMap&, groups: const CompactFusions&, work_limit: i64 = COMPACT_WORK,
        byte_limit: i64 = COMPACT_BYTES) -> bool {
    if groups.patterns.len == 0 || groups.bytes != 64+2*groups.starts.len+24*groups.patterns.len ||
        groups.bytes > byte_limit || groups.work > work_limit { return false; }
    var check = CompactFusions {};
    let status = prepare_compact_fusions(eng,m,c,map,check,work_limit,byte_limit-groups.bytes);
    return status == CompactStatus.Ready && check.work == groups.work &&
        check.starts[..] == groups.starts[..] && check.patterns[..] == groups.patterns[..];
}

struct CompactLeaf {
    body: i64 = -1,
    multiplier: u32 = 0,
    addend: u32 = 0,
}

root struct CompactLeaves {
    engine: u64 = 0,
    source: ModuleHandle = ModuleHandle {},
    entries: CompactLeaf[>..<] = [],
    bytes: i64 = 0,
}

fn compact_leaf_charge(count: i64) -> i64 {
    return if count < 0 || count > 128 { 0 } else { count*32 };
}

fn recognize_compact_leaf(eng: const Engine&, m: ModuleHandle, body: i64) -> CompactLeaf {
    let bi = module_body_index(eng,m,body);
    if bi < 0 { return CompactLeaf {}; }
    let b = eng.pool.bodies[bi];
    if b.locals_len != 0 || b.insns_len != 6 { return CompactLeaf {}; }
    let ty = eng_subtype(eng,m.index,eng.pool.functions[eng.modules[m.index].functions_start+body]);
    if ty.len1 != 1 || ty.len2 != 1 || eng.pool.val_types[ty.start1].kind != wtype::ValKind.I32 ||
        eng.pool.val_types[ty.start2].kind != wtype::ValKind.I32 { return CompactLeaf {}; }
    let ops = eng.pool.insns[b.insns_start..b.insns_start+6];
    if ops[0].opcode != 0x20 || ops[0].imm_kind != wdec::IMM_INDEX || ops[0].a != 0 ||
       ops[1].opcode != 0x41 || ops[1].imm_kind != wdec::IMM_I32 ||
       ops[2].opcode != 0x6c || ops[2].imm_kind != wdec::IMM_NONE ||
       ops[3].opcode != 0x41 || ops[3].imm_kind != wdec::IMM_I32 ||
       ops[4].opcode != 0x6a || ops[4].imm_kind != wdec::IMM_NONE ||
       ops[5].opcode != 0x0b || ops[5].imm_kind != wdec::IMM_NONE { return CompactLeaf {}; }
    return CompactLeaf {body,ops[1].a,ops[3].a};
}

fn prepare_compact_leaves(eng: const Engine&, m: ModuleHandle, leaves: CompactLeaves&,
        work_limit: i64 = COMPACT_WORK, byte_limit: i64 = COMPACT_BYTES) -> bool {
    leaves.engine = 0;
    leaves.source = ModuleHandle {};
    leaves.entries.clear();
    leaves.bytes = 0;
    if !module_handle_valid(eng,m) { return false; }
    let n = eng.modules[m.index].bodies_len;
    let bytes = 56+24*n;
    if n > 128 || compact_leaf_charge(n) > work_limit || bytes > min(byte_limit,16384) { return false; }
    var found = 0;
    for body in n {
        let leaf = recognize_compact_leaf(eng,m,body);
        if leaf.body >= 0 { found += 1; }
        leaves.entries.push(leaf);
    }
    if found == 0 || found > 64 { leaves.entries.clear(); return false; }
    leaves.engine = eng.engine_id;
    leaves.source = m;
    leaves.bytes = bytes;
    return true;
}

fn verify_compact_leaves(eng: const Engine&, m: ModuleHandle, leaves: const CompactLeaves&,
        work_limit: i64 = COMPACT_WORK, byte_limit: i64 = COMPACT_BYTES) -> bool {
    if leaves.engine != eng.engine_id || leaves.source != m || leaves.bytes != 56+24*leaves.entries.len ||
       leaves.bytes > byte_limit || leaves.bytes > 16384 { return false; }
    var check = CompactLeaves {};
    return prepare_compact_leaves(eng,m,check,work_limit,byte_limit-leaves.bytes) && leaves.entries[..] == check.entries[..];
}
