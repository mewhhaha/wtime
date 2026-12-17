namespace wrt;

import std;
import types.error;
import types.types;
import decode.module;
import runtime.store;
import runtime.links;
import runtime.effects;
import runtime.compact;
import runtime.perf;
import runtime.scalar_memory;

root struct CompactMemoryTypes {
    engine: u64 = 0,
    source: ModuleHandle = ModuleHandle {},
    work: i64 = 0,
    bytes: i64 = 0,
    entries: wtype::MemoryType[>..<] = [],
}

fn prepare_compact_memory_types(eng: const Engine&, m: ModuleHandle, types: CompactMemoryTypes&,
        work_limit: i64 = COMPACT_WORK, byte_limit: i64 = COMPACT_BYTES) -> bool {
    types.engine = 0;
    types.source = ModuleHandle {};
    types.work = 0;
    types.bytes = 0;
    types.entries.clear();
    if !module_handle_valid(eng,m) { return false; }
    let me = eng.modules[m.index];
    let work = me.imports_len+me.memories_len;
    // Reserve room for all imports before filtering the memory imports.
    let bytes = 64+32*work;
    if work > min(work_limit,COMPACT_WORK) || bytes > min(byte_limit,COMPACT_BYTES) { return false; }
    for imp in eng.pool.imports[me.imports_start..me.imports_start+me.imports_len] {
        if imp.kind == wdec::ImportKindTag.Memory { types.entries.push(imp.mem_type); }
    }
    types.entries.append(eng.pool.memories[me.memories_start..me.memories_start+me.memories_len]);
    types.engine = eng.engine_id;
    types.source = m;
    types.work = work;
    types.bytes = bytes;
    return true;
}

struct CompactMemoryOp {
    opcode: u16 = 0,
    width: u8 = 0,
    memory: u32 = 0,
    offset: u64 = 0,
    index_type: wtype::IndexType = wtype::IndexType.I32,
}

root struct CompactAccesses {
    work: i64 = 0,
    bytes: i64 = 0,
    entries: CompactMemoryOp[>..<] = [],
}

fn scalar_memory_width(op: u16) -> u8 {
    // Loads 0x28..0x35 and stores 0x36..0x3e in opcode order.
    let widths: u8[23] = [4,8,4,8,1,1,2,2,1,1,2,2,4,4, 4,8,4,8,1,2,1,2,4];
    if op < 0x28 || op > 0x3e { return 0; }
    return widths[op-0x28];
}

fn verify_compact_accesses(eng: const Engine&, m: ModuleHandle, c: const CompactFunction&,
        types: const CompactMemoryTypes&, map: const CompactAccesses&,
        work_limit: i64 = COMPACT_WORK, byte_limit: i64 = COMPACT_BYTES) -> bool {
    let bi = module_body_index(eng,m,c.body);
    if bi < 0 || c.engine != eng.engine_id || c.source != m || types.engine != eng.engine_id || types.source != m ||
       map.work > min(work_limit,COMPACT_WORK) || map.bytes > min(byte_limit,COMPACT_BYTES) { return false; }
    let body = eng.pool.bodies[bi];
    let n = body.insns_len;
    if map.work != 3*n || map.bytes != 40+16*n || map.entries.len != n || c.ops.len != n { return false; }
    for entry,pc in map.entries {
        let ins = eng.pool.insns[body.insns_start+pc];
        let width = scalar_memory_width(ins.opcode);
        if width == 0 {
            if entry != (CompactMemoryOp {}) { return false; }
            continue;
        }
        let op = c.ops[pc];
        if ins.imm_kind != wdec::IMM_MEMARG || ins.b >= types.entries.len || op.opcode != ins.opcode ||
           op.form != COMPACT_SIDE || op.aux >= c.sides.len || c.sides[op.aux] != ins ||
           entry.opcode != ins.opcode || entry.width != width || entry.memory != ins.b ||
           entry.offset != ins.u64_val || entry.index_type != types.entries[ins.b].index_type { return false; }
    }
    return true;
}

// The three traversals find, prepare and verify the operands. A ready
// result with no entries means that the function has no scalar accesses.
fn prepare_compact_accesses(eng: const Engine&, m: ModuleHandle, c: const CompactFunction&,
        types: const CompactMemoryTypes&, map: CompactAccesses&,
        work_limit: i64 = COMPACT_WORK, byte_limit: i64 = COMPACT_BYTES) -> CompactStatus {
    map.entries.clear();
    map.work = 0;
    map.bytes = 0;
    let bi = module_body_index(eng,m,c.body);
    if bi < 0 { return CompactStatus.Plan; }
    let b = eng.pool.bodies[bi];
    let code = eng.pool.insns[b.insns_start..b.insns_start+b.insns_len];
    let work = 3*code.len;
    if work > min(work_limit,COMPACT_WORK) { return CompactStatus.Budget; }
    var any = false;
    for ins in code {
        if scalar_memory_width(ins.opcode) != 0 { any = true; break; }
    }
    if !any { return CompactStatus.Ready; }
    let bytes = 40+16*code.len;
    if bytes > min(byte_limit,COMPACT_BYTES) { return CompactStatus.Budget; }
    for ins in code {
        let width = scalar_memory_width(ins.opcode);
        if width == 0 { map.entries.push(CompactMemoryOp {}); continue; }
        if ins.imm_kind != wdec::IMM_MEMARG { map.entries.clear(); return CompactStatus.Unsupported; }
        if ins.b >= types.entries.len { map.entries.clear(); return CompactStatus.Plan; }
        map.entries.push(CompactMemoryOp {ins.opcode,width,ins.b,ins.u64_val,types.entries[ins.b].index_type});
    }
    map.work = work;
    map.bytes = bytes;
    if !verify_compact_accesses(eng,m,c,types,map,work_limit,byte_limit) {
        map.entries.clear();
        map.work = 0;
        map.bytes = 0;
        return CompactStatus.Verification;
    }
    return CompactStatus.Ready;
}

struct CompactMemoryBinding {
    target: HostHandle,
    index_type: wtype::IndexType,
    shared: bool,
    page_size_log2: u8,
}

root struct CompactMemoryBindings {
    instance: InstanceHandle = InstanceHandle {},
    engine: u64 = 0,
    source: ModuleHandle = ModuleHandle {},
    work: i64 = 0,
    bytes: i64 = 0,
    entries: CompactMemoryBinding[>..<] = [],
}

fn memory_class_matches(b: CompactMemoryBinding, ty: wtype::MemoryType) -> bool {
    b.index_type == ty.index_type && b.shared == ty.shared && b.page_size_log2 == ty.page_size_log2
}

// Store only the declared memory class and generation. The length and
// backing can change during execution, including across host reentry.
fn prepare_compact_memory_bindings(eng: const Engine&, s: const Store&, m: ModuleHandle,
        inst: InstanceHandle, plan: CompactMemoryBindings&,
        work_limit: i64 = COMPACT_WORK, byte_limit: i64 = COMPACT_BYTES) -> bool {
    plan.instance = InstanceHandle {};
    plan.engine = 0;
    plan.source = ModuleHandle {};
    plan.work = 0;
    plan.bytes = 0;
    plan.entries.clear();
    if s.engine_id != eng.engine_id || !instance_valid(s,inst) || s.instances[inst.index].mod_id != m.index { return false; }
    var types = CompactMemoryTypes {};
    if !prepare_compact_memory_types(eng,m,types,work_limit,byte_limit) { return false; }
    let count = s.instances[inst.index].mems_len;
    let work = types.work+count;
    let bytes = 72+32*count;
    if types.entries.len != count || work > min(work_limit,COMPACT_WORK) ||
        bytes+types.bytes > min(byte_limit,COMPACT_BYTES) { return false; }
    for t,i in types.entries {
        let addr = store_inst_mem(s,inst.index,i as u32);
        let h = handle(s,wtype::ExternalKind.Memory,addr);
        let b = CompactMemoryBinding {h,t.index_type,t.shared,t.page_size_log2};
        if !external_valid(s,h) || !memory_class_matches(b,s.mems[addr].ty) { plan.entries.clear(); return false; }
        plan.entries.push(b);
    }
    plan.instance = inst;
    plan.engine = eng.engine_id;
    plan.source = m;
    plan.work = work;
    plan.bytes = bytes;
    return true;
}

fn resolve_compact_memory(eng: const Engine&, s: const Store&, plan: const CompactMemoryBindings&,
        inst: InstanceHandle, op: CompactMemoryOp) -> HostHandle,wtype::Error {
    let count = plan.entries.len;
    let m = plan.source;
    if plan.engine != eng.engine_id || s.engine_id != eng.engine_id || !module_handle_valid(eng,m) ||
       inst != plan.instance || !instance_valid(s,inst) || s.instances[inst.index].mod_id != m.index ||
       count != s.instances[inst.index].mems_len || plan.work > COMPACT_WORK || plan.bytes > COMPACT_BYTES ||
       plan.bytes != 72+32*count || plan.work != eng.modules[m.index].imports_len+eng.modules[m.index].memories_len+count ||
       op.width == 0 || op.width != scalar_memory_width(op.opcode) {
        return HostHandle {},wtype::err_trap(wtype::TrapCode.Other,"compact memory binding identity");
    }
    if op.memory >= count { return HostHandle {},wtype::err_trap(wtype::TrapCode.Other,"compact memory local index"); }
    let b = plan.entries[op.memory];
    let h = b.target;
    if store_inst_mem(s,inst.index,op.memory) != h.addr || b.index_type != op.index_type {
        return HostHandle {},wtype::err_trap(wtype::TrapCode.Other,"compact memory target identity");
    }
    if !handle_valid(s,h,wtype::ExternalKind.Memory,s.mems.len) {
        return HostHandle {},wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle");
    }
    if !memory_class_matches(b,s.mems[h.addr].ty) {
        return HostHandle {},wtype::err_trap(wtype::TrapCode.Other,"compact memory binding class");
    }
    return h,wtype::err_ok();
}

fn compact_memory_access(eng: const Engine&, s: Store&, plan: const CompactMemoryBindings&,
        inst: InstanceHandle, op: CompactMemoryOp) -> wtype::Error {
    let store = op.opcode >= 0x36;
    var value = wtype::Value {};
    if store {
        if s.stack.len == 0 { return wtype::err_trap(wtype::TrapCode.Other,"operand stack underflow"); }
        value = s.stack.pop();
    }
    if s.stack.len == 0 { return wtype::err_trap(wtype::TrapCode.Other,"operand stack underflow"); }
    let address = s.stack.pop();
    if address.kind != wtype::ValKind.I32 && address.kind != wtype::ValKind.I64 {
        return wtype::err_trap(wtype::TrapCode.Other,"expected integer address");
    }
    let ea,ok = mem_effective_addr(address.lo,op.offset,address.kind == wtype::ValKind.I64);
    if !ok { return wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds,"address overflow"); }
    let h,err = resolve_compact_memory(eng,s,plan,inst,op);
    if !wtype::err_is_ok(err) { return err; }
    if !mem_check_range(s,h.addr,ea,op.width) {
        return wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds,"out of bounds");
    }
    let counters = s.perf;
    if counters { counter_add(counters.compact_memory_accesses,1); }
    if store && (value.kind == wtype::ValKind.V128 || value.kind == wtype::ValKind.Ref) {
        return wtype::err_trap(wtype::TrapCode.Other,"invalid store value");
    }
    let result = if store { scalar_store(s,h.addr,ea,op.opcode,value) } else { scalar_load(s,h.addr,ea,op.opcode) };
    if counters && wtype::err_is_ok(result) {
        if synchronized_access(s.mems[h.addr]) {
            counter_add(counters.compact_shared_memory_accesses,1);
            if !store { counter_add(counters.read_vec_operations,1); }
        } else if !store { counter_add(counters.read_fixed_operations,1); }
    }
    return result;
}
