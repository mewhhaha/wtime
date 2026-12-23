namespace wrt;

import std;
import types.types;
import decode.module;
import runtime.store;
import runtime.scalar_memory;
import runtime.plan;
import runtime.effects;
import runtime.compact;
import runtime.compact_map;
import runtime.compact_control;
import runtime.compact_calls;
import runtime.compact_memory;
import runtime.compact_prefix;
import runtime.compact_groups;

let PREPARED_NONE: u8 = 0;
let PREPARED_WHOLE: u8 = 1;
let PREPARED_PREFIX: u8 = 2;

let COMPACT_FAULT_NONE: u8 = 0;
let COMPACT_FAULT_LOWER_ALLOC: u8 = 1;
let COMPACT_FAULT_LOWER_WORK: u8 = 2;
let COMPACT_FAULT_VERIFY_ALLOC: u8 = 3;
let COMPACT_FAULT_VERIFY_WORK: u8 = 4;

struct PreparedSlot {
    kind: u8 = 0,
    body: i64 = -1,
    type_index: i64 = -1,
    engine: u64 = 0,
    source: ModuleHandle = ModuleHandle {},
    has_calls: bool = false,
    has_memory: bool = false,
    has_fusions: bool = false,
    // Whole CompactFunction spans
    fn_work: i64 = 0,
    fn_bytes: i64 = 0,
    ops_start: i64 = 0,
    ops_len: i64 = 0,
    sides_start: i64 = 0,
    sides_len: i64 = 0,
    targets_start: i64 = 0,
    targets_len: i64 = 0,
    types_start: i64 = 0,
    types_len: i64 = 0,
    catches_start: i64 = 0,
    catches_len: i64 = 0,
    handlers_start: i64 = 0,
    handlers_len: i64 = 0,
    // Whole CompactMap spans
    map_work: i64 = 0,
    map_bytes: i64 = 0,
    s2c_start: i64 = 0,
    s2c_len: i64 = 0,
    c2s_start: i64 = 0,
    c2s_len: i64 = 0,
    succ_start: i64 = 0,
    succ_len: i64 = 0,
    mtgt_start: i64 = 0,
    mtgt_len: i64 = 0,
    // Whole CompactControls spans
    ctrl_work: i64 = 0,
    ctrl_bytes: i64 = 0,
    blk_start: i64 = 0,
    blk_len: i64 = 0,
    // Whole CompactAccesses spans
    mem_work: i64 = 0,
    mem_bytes: i64 = 0,
    acc_start: i64 = 0,
    acc_len: i64 = 0,
    // Whole CompactFusions spans
    fuse_work: i64 = 0,
    fuse_bytes: i64 = 0,
    fstarts_start: i64 = 0,
    fstarts_len: i64 = 0,
    fpats_start: i64 = 0,
    fpats_len: i64 = 0,
    // Prefix metadata
    prefix_boundary: CompactOrigin = CompactOrigin {-1,0,Effect {EffectFamily.Barrier,true,true,true,false},0,false},
    prefix_work: i64 = 0,
    prefix_bytes: i64 = 0,
}

root struct PreparedCompactModule {
    slots: PreparedSlot[>..<] = [],
    retained_bytes: i64 = 0,
    attempted_work: i64 = 0,
    declined: i64 = 0,
    has_inline: bool = false,
    inline_engine: u64 = 0,
    inline_source: ModuleHandle = ModuleHandle {},
    inline_bytes: i64 = 0,
    inline_entries: CompactLeaf[>..<] = [],
    // Flat pools backing all Whole and Prefix functions
    ops: CompactOp[>..<] = [],
    origins: CompactOrigin[>..<] = [],
    sides: wdec::Instruction[>..<] = [],
    targets: u32[>..<] = [],
    types: wtype::ValType[>..<] = [],
    catches: wdec::CatchRec[>..<] = [],
    handlers: wdec::ResumeHandlerRec[>..<] = [],
    s2c: i64[>..<] = [],
    c2s: i64[>..<] = [],
    succs: SuccessorRange[>..<] = [],
    mtargets: i64[>..<] = [],
    blocks: CompactBlock[>..<] = [],
    accesses: CompactMemoryOp[>..<] = [],
    fstarts: u16[>..<] = [],
    fpatterns: CompactPattern[>..<] = [],
}

fn clear_prepared_compact_module(out: PreparedCompactModule&) {
    out.slots.clear();
    out.retained_bytes = 0;
    out.attempted_work = 0;
    out.declined = 0;
    out.has_inline = false;
    out.inline_engine = 0;
    out.inline_source = ModuleHandle {};
    out.inline_bytes = 0;
    out.inline_entries.clear();
    out.ops.clear();
    out.origins.clear();
    out.sides.clear();
    out.targets.clear();
    out.types.clear();
    out.catches.clear();
    out.handlers.clear();
    out.s2c.clear();
    out.c2s.clear();
    out.succs.clear();
    out.mtargets.clear();
    out.blocks.clear();
    out.accesses.clear();
    out.fstarts.clear();
    out.fpatterns.clear();
}

fn compact_numeric_value(ty: wtype::ValType) -> bool {
    let k = ty.kind;
    return k == wtype::ValKind.I32 || k == wtype::ValKind.I64 ||
           k == wtype::ValKind.F32 || k == wtype::ValKind.F64 || k == wtype::ValKind.V128;
}

fn compact_numeric_supported(eng: const Engine&, ins: wdec::Instruction) -> bool {
    let op = ins.opcode;
    let imm = ins.imm_kind;
    if op == 0 || op == 1 || op == 5 || op == 0x0b || op == 0x0f || op == 0x1a || op == 0x1b {
        return imm == wdec::IMM_NONE;
    }
    if op >= 2 && op <= 4 {
        return imm == wdec::IMM_BLOCK || imm == wdec::IMM_BLOCK_TYPE;
    }
    if op == 0x0c || op == 0x0d || (op >= 0x20 && op <= 0x22) {
        return imm == wdec::IMM_INDEX;
    }
    if op == 0x0e { return imm == wdec::IMM_BR_TABLE; }
    if op == 0x1c {
        return imm == wdec::IMM_TYPES && wdec::pool_len(ins) == 1 &&
               compact_numeric_value(eng.pool.val_types[wdec::pool_start(ins)]);
    }
    if op == 0x41 { return imm == wdec::IMM_I32; }
    if op == 0x42 { return imm == wdec::IMM_I64; }
    if op == 0x43 { return imm == wdec::IMM_F32; }
    if op == 0x44 { return imm == wdec::IMM_F64; }
    if (op >= 0x45 && op <= 0xc4) || (op >= 0xfc00 && op <= 0xfc07) {
        return imm == wdec::IMM_NONE;
    }
    if op == 0xfd0c || op == 0xfd0d { return imm == wdec::IMM_BYTES16; }
    if (op >= 0xfd0e && op <= 0xfd53) || (op >= 0xfd5e && op <= 0xfdff) || (op >= 0xfa00 && op <= 0xfaff) {
        return imm == wdec::IMM_NONE || imm == wdec::IMM_INDEX;
    }
    return false;
}

fn compact_preparation_charge(eng: const Engine&, m: ModuleHandle, bi: i64,
        declarations: i64, remaining: i64) -> i64 {
    if declarations < 0 || remaining < 0 { return -1; }
    let b = eng.pool.bodies[bi];
    let n = b.insns_len;
    if n > remaining/80 { return -1; }
    var charge = 80*n;
    if declarations > (remaining-charge)/2 { return -1; }
    charge += 2*declarations;
    let mid = m.index;
    let st_len = eng.modules[mid].subtypes_len;
    for ins in eng.pool.insns[b.insns_start..b.insns_start+n] {
        var extra: i64 = 0;
        if ins.imm_kind == wdec::IMM_BR_TABLE {
            let tlen = wdec::pool_len(ins);
            if tlen > (remaining-charge)/14 { return -1; }
            extra = 14*tlen;
        } else if ins.imm_kind == wdec::IMM_BLOCK {
            let idx = ins.u64_val as! i64;
            if idx >= 0 {
                if idx >= st_len { return -1; }
                let ty = eng_subtype(eng,mid,idx as u32);
                let arity = ty.len1+ty.len2;
                if arity > (remaining-charge)/6 { return -1; }
                extra = 6*arity;
            }
        }
        charge += extra;
    }
    return charge;
}

fn compact_whole_eligible(eng: const Engine&, m: ModuleHandle, bi: i64, type_index: u32,
        calls: const CompactCallTypes&, memories: const CompactMemoryTypes&) -> bool {
    let mid = m.index;
    let ty = eng_subtype(eng,mid,type_index);
    let b = eng.pool.bodies[bi];
    if b.insns_len == 0 { return false; }
    for vt in eng.pool.val_types[ty.start1..ty.start1+ty.len1] {
        if !compact_numeric_value(vt) { return false; }
    }
    for vt in eng.pool.val_types[ty.start2..ty.start2+ty.len2] {
        if !compact_numeric_value(vt) { return false; }
    }
    for vt in eng.pool.local_types[b.locals_start..b.locals_start+b.locals_len] {
        if !compact_numeric_value(vt) { return false; }
    }
    let st_len = eng.modules[mid].subtypes_len;
    for ins in eng.pool.insns[b.insns_start..b.insns_start+b.insns_len] {
        let op = ins.opcode;
        if op == 0x10 || op == 0x12 {
            if ins.imm_kind != wdec::IMM_INDEX || ins.a >= calls.entries.len || !calls.entries[ins.a].numeric {
                return false;
            }
            continue;
        }
        if op >= 2 && op <= 4 {
            if ins.imm_kind == wdec::IMM_BLOCK {
                let idx = ins.u64_val as! i64;
                if idx >= 0 {
                    if idx >= st_len { return false; }
                    let bty = eng_subtype(eng,mid,idx as u32);
                    if bty.comp_kind != wtype::CompositeKind.Func { return false; }
                    for vt in eng.pool.val_types[bty.start1..bty.start1+bty.len1] {
                        if !compact_numeric_value(vt) { return false; }
                    }
                    for vt in eng.pool.val_types[bty.start2..bty.start2+bty.len2] {
                        if !compact_numeric_value(vt) { return false; }
                    }
                }
            } else if ins.imm_kind == wdec::IMM_BLOCK_TYPE {
                if !compact_numeric_value(wdec::block_ref_type(ins)) { return false; }
            }
        }
        let mem_ok = scalar_memory_width(op) != 0 && ins.imm_kind == wdec::IMM_MEMARG && ins.b < memories.entries.len;
        if !mem_ok && !compact_numeric_supported(eng,ins) { return false; }
    }
    return true;
}

fn slot_to_compact_fn(out: const PreparedCompactModule&, s: PreparedSlot, c: CompactFunction&) {
    clear_compact(c);
    c.engine = s.engine;
    c.source = s.source;
    c.body = s.body;
    c.type_index = s.type_index;
    c.work = s.fn_work;
    c.retained_bytes = s.fn_bytes;
    c.ops.append(out.ops[s.ops_start..s.ops_start+s.ops_len]);
    c.origins.append(out.origins[s.ops_start..s.ops_start+s.ops_len]);
    c.sides.append(out.sides[s.sides_start..s.sides_start+s.sides_len]);
    c.targets.append(out.targets[s.targets_start..s.targets_start+s.targets_len]);
    c.types.append(out.types[s.types_start..s.types_start+s.types_len]);
    c.catches.append(out.catches[s.catches_start..s.catches_start+s.catches_len]);
    c.handlers.append(out.handlers[s.handlers_start..s.handlers_start+s.handlers_len]);
}

fn slot_to_compact_map(out: const PreparedCompactModule&, s: PreparedSlot, map: CompactMap&) {
    clear_compact_map(map);
    map.engine = s.engine;
    map.source = s.source;
    map.body = s.body;
    map.work = s.map_work;
    map.retained_bytes = s.map_bytes;
    map.source_to_compact.append(out.s2c[s.s2c_start..s.s2c_start+s.s2c_len]);
    map.compact_to_source.append(out.c2s[s.c2s_start..s.c2s_start+s.c2s_len]);
    map.successors.append(out.succs[s.succ_start..s.succ_start+s.succ_len]);
    map.targets.append(out.mtargets[s.mtgt_start..s.mtgt_start+s.mtgt_len]);
}

fn slot_to_compact_controls(out: const PreparedCompactModule&, s: PreparedSlot, ctrl: CompactControls&) {
    ctrl.engine = s.engine;
    ctrl.source = s.source;
    ctrl.body = s.body;
    ctrl.work = s.ctrl_work;
    ctrl.retained_bytes = s.ctrl_bytes;
    ctrl.blocks.clear();
    ctrl.blocks.append(out.blocks[s.blk_start..s.blk_start+s.blk_len]);
}

fn slot_to_compact_accesses(out: const PreparedCompactModule&, s: PreparedSlot, acc: CompactAccesses&) {
    acc.work = s.mem_work;
    acc.bytes = s.mem_bytes;
    acc.entries.clear();
    acc.entries.append(out.accesses[s.acc_start..s.acc_start+s.acc_len]);
}

fn slot_to_compact_fusions(out: const PreparedCompactModule&, s: PreparedSlot, f: CompactFusions&) {
    f.work = s.fuse_work;
    f.bytes = s.fuse_bytes;
    f.starts.clear();
    f.patterns.clear();
    f.starts.append(out.fstarts[s.fstarts_start..s.fstarts_start+s.fstarts_len]);
    f.patterns.append(out.fpatterns[s.fpats_start..s.fpats_start+s.fpats_len]);
}

fn slot_to_compact_prefix(out: const PreparedCompactModule&, s: PreparedSlot, p: CompactPrefix&) {
    clear_compact_prefix(p);
    p.engine = s.engine;
    p.source = s.source;
    p.body = s.body;
    p.type_index = s.type_index;
    p.ops.append(out.ops[s.ops_start..s.ops_start+s.ops_len]);
    p.boundary = s.prefix_boundary;
    p.has_calls = s.has_calls;
    p.work = s.prefix_work;
    p.bytes = s.prefix_bytes;
}

fn verify_compact_module(eng: Engine&, m: ModuleHandle, calls: const CompactCallTypes&,
        memories: const CompactMemoryTypes&, out: const PreparedCompactModule&,
        fault: u8 = COMPACT_FAULT_NONE) -> bool {
    if fault == COMPACT_FAULT_VERIFY_ALLOC || fault == COMPACT_FAULT_VERIFY_WORK { return false; }
    if !module_handle_valid(eng,m) { return false; }
    let count = eng.modules[m.index].bodies_len;
    if out.slots.len != count || count > COMPACT_WORK ||
       out.attempted_work > COMPACT_WORK || out.retained_bytes > COMPACT_BYTES { return false; }
    if count > (COMPACT_BYTES-104)/112 { return false; }
    var bytes = 104+112*count;
    if out.has_inline {
        if out.inline_bytes < 0 || out.inline_bytes > COMPACT_BYTES-bytes { return false; }
        bytes += out.inline_bytes;
    }
    var declined: i64 = 0;
    var accepted: i64 = 0;
    for s in out.slots {
        var extra: i64 = 0;
        if s.kind == PREPARED_NONE {
            declined += 1;
        } else if s.kind == PREPARED_WHOLE {
            accepted += 1;
            if s.fn_bytes < 0 || s.map_bytes < 0 || s.ctrl_bytes < 0 || s.mem_bytes < 0 || s.fuse_bytes < 0 { return false; }
            extra = s.fn_bytes+s.map_bytes+s.ctrl_bytes+s.mem_bytes+s.fuse_bytes;
        } else if s.kind == PREPARED_PREFIX {
            accepted += 1;
            if s.prefix_bytes < 0 { return false; }
            extra = s.prefix_bytes;
        } else { return false; }
        if extra > COMPACT_BYTES-bytes { return false; }
        bytes += extra;
    }
    if accepted == 0 || declined != out.declined || bytes != out.retained_bytes { return false; }
    if calls.bytes > COMPACT_BYTES-bytes { return false; }
    var scratch = COMPACT_BYTES-bytes-calls.bytes;
    if memories.bytes > scratch { return false; }
    scratch -= memories.bytes;
    var work = count+calls.work+memories.work;
    if work > COMPACT_WORK { return false; }
    let leaf_charge = compact_leaf_charge(count);
    let inline_work = if leaf_charge <= COMPACT_WORK-work { leaf_charge } else { 0 };
    if out.has_inline {
        var leaves = CompactLeaves {};
        leaves.engine = out.inline_engine;
        leaves.source = out.inline_source;
        leaves.bytes = out.inline_bytes;
        leaves.entries.append(out.inline_entries[..]);
        if !verify_compact_leaves(eng,m,leaves,inline_work,scratch+out.inline_bytes) { return false; }
    }
    work += inline_work;

    var c = CompactFunction {};
    var map = CompactMap {};
    var ctrl = CompactControls {};
    var acc = CompactAccesses {};
    var fuse = CompactFusions {};
    var pref = CompactPrefix {};
    var fcheck = CompactFusions {};

    for body in count {
        let pi = function_plan_index(eng,m,body);
        if pi < 0 { return false; }
        let plan = eng.function_plans[pi];
        if plan.body != body { return false; }
        let bi = module_body_index(eng,m,body);
        let b = eng.pool.bodies[bi];
        let ty = eng_subtype(eng,m.index,plan.type_index as u32);
        let declarations = ty.len1+ty.len2+b.locals_len;
        let remaining = COMPACT_WORK-work;
        let s = out.slots[body];
        let charge = compact_preparation_charge(eng,m,bi,declarations,remaining);
        if charge < 0 {
            work = COMPACT_WORK;
            if s.kind != PREPARED_NONE { return false; }
            continue;
        }
        work += charge;
        let whole = compact_whole_eligible(eng,m,bi,plan.type_index as u32,calls,memories);
        if !whole {
            let extra,_ = compact_prefix_cost(b.insns_len,declarations);
            if extra < 0 || extra > COMPACT_WORK-work {
                work = COMPACT_WORK;
                if s.kind != PREPARED_NONE { return false; }
                continue;
            }
            work += extra;
        }
        if s.kind == PREPARED_NONE { continue; }
        if s.kind == PREPARED_PREFIX {
            if whole || s.body != body { return false; }
            slot_to_compact_prefix(out,s,pref);
            if !verify_compact_prefix(eng,m,calls,pref,charge,scratch+pref.bytes) { return false; }
            continue;
        }
        if !whole || s.body != body || s.type_index != plan.type_index { return false; }
        slot_to_compact_fn(out,s,c);
        if !verify_compact(eng,m,c) { return false; }
        var has_calls = false;
        var has_mem = false;
        for ins in eng.pool.insns[b.insns_start..b.insns_start+b.insns_len] {
            if ins.opcode == 0x10 || ins.opcode == 0x12 { has_calls = true; }
            if scalar_memory_width(ins.opcode) != 0 && ins.imm_kind == wdec::IMM_MEMARG && ins.b < memories.entries.len {
                has_mem = true;
            }
        }
        if s.has_calls != has_calls || s.has_memory != has_mem { return false; }
        slot_to_compact_map(out,s,map);
        let map_bytes = scratch+c.retained_bytes+map.retained_bytes;
        if !verify_compact_map(eng,m,c,map,charge,map_bytes) { return false; }
        slot_to_compact_controls(out,s,ctrl);
        if !verify_compact_controls(eng,m,c,ctrl,charge,scratch+ctrl.retained_bytes,compact_numeric_value) { return false; }
        if s.has_memory {
            slot_to_compact_accesses(out,s,acc);
            if !verify_compact_accesses(eng,m,c,memories,acc,charge,acc.bytes) { return false; }
        }
        if s.has_fusions {
            slot_to_compact_fusions(out,s,fuse);
            if !verify_compact_fusions(eng,m,c,map,fuse,charge,scratch+fuse.bytes) { return false; }
        } else {
            let fst = prepare_compact_fusions(eng,m,c,map,fcheck,charge,scratch);
            if fst != CompactStatus.Ready || fcheck.patterns.len != 0 { return false; }
        }
    }
    return work == out.attempted_work;
}

fn prepare_compact_module(eng: Engine&, m: ModuleHandle, out: PreparedCompactModule&,
        fault: u8 = COMPACT_FAULT_NONE) -> bool {
    clear_prepared_compact_module(out);
    if fault == COMPACT_FAULT_LOWER_ALLOC || fault == COMPACT_FAULT_LOWER_WORK { return false; }
    if !module_handle_valid(eng,m) { return false; }
    let count = eng.modules[m.index].bodies_len;
    if count > 0 && function_plan_index(eng,m,0) < 0 { return false; }
    if count > COMPACT_WORK || count > (COMPACT_BYTES-104)/112 { return false; }
    var retained_bytes = 104+112*count;
    if retained_bytes > COMPACT_BYTES { return false; }

    var calls = CompactCallTypes {};
    if !prepare_compact_call_types(eng,m,calls,COMPACT_WORK-count,COMPACT_BYTES-retained_bytes) { return false; }
    var initial_work = count+calls.work;
    var memories = CompactMemoryTypes {};
    if !prepare_compact_memory_types(eng,m,memories,COMPACT_WORK-initial_work,
            COMPACT_BYTES-retained_bytes-calls.bytes) { return false; }
    initial_work += memories.work;

    let leaf_charge = compact_leaf_charge(count);
    let inline_work = if leaf_charge <= COMPACT_WORK-initial_work { leaf_charge } else { 0 };
    if inline_work > 0 {
        let leaf_bytes = COMPACT_BYTES-retained_bytes-calls.bytes-memories.bytes;
        var leaves = CompactLeaves {};
        if prepare_compact_leaves(eng,m,leaves,inline_work,leaf_bytes) {
            out.has_inline = true;
            out.inline_engine = leaves.engine;
            out.inline_source = leaves.source;
            out.inline_bytes = leaves.bytes;
            out.inline_entries.append(leaves.entries[..]);
            retained_bytes += out.inline_bytes;
        }
    }
    var attempted_work = initial_work+inline_work;
    var declined: i64 = 0;
    var accepted: i64 = 0;

    var c = CompactFunction {};
    var map = CompactMap {};
    var ctrl = CompactControls {};
    var acc = CompactAccesses {};
    var fuse = CompactFusions {};
    var pref = CompactPrefix {};

    for body in count {
        let pi = function_plan_index(eng,m,body);
        if pi < 0 { clear_prepared_compact_module(out); return false; }
        let plan = eng.function_plans[pi];
        let bi = module_body_index(eng,m,body);
        let b = eng.pool.bodies[bi];
        let ty = eng_subtype(eng,m.index,plan.type_index as u32);
        let declarations = ty.len1+ty.len2+b.locals_len;
        let remaining_work = COMPACT_WORK-attempted_work;
        let charge = compact_preparation_charge(eng,m,bi,declarations,remaining_work);
        if charge < 0 {
            attempted_work = COMPACT_WORK;
            declined += 1;
            out.slots.push(PreparedSlot {});
            continue;
        }
        attempted_work += charge;
        let remaining_bytes = COMPACT_BYTES-retained_bytes-calls.bytes-memories.bytes;
        if compact_whole_eligible(eng,m,bi,plan.type_index as u32,calls,memories) {
            var ok = prepare_compact(eng,m,body,c,remaining_work,remaining_bytes) == CompactStatus.Ready;
            if ok { ok = prepare_compact_map(eng,m,c,map,remaining_work,remaining_bytes) == CompactStatus.Ready; }
            var used = c.retained_bytes+map.retained_bytes;
            if ok && used > remaining_bytes { ok = false; }
            if ok {
                ok = prepare_compact_controls(eng,m,c,ctrl,remaining_work,remaining_bytes-used,compact_numeric_value) == CompactStatus.Ready;
            }
            if ok {
                used += ctrl.retained_bytes;
                if used > remaining_bytes { ok = false; }
            }
            if ok {
                ok = prepare_compact_accesses(eng,m,c,memories,acc,remaining_work,remaining_bytes-used) == CompactStatus.Ready;
            }
            if ok {
                used += acc.bytes;
                if used > remaining_bytes { ok = false; }
            }
            if ok {
                ok = prepare_compact_fusions(eng,m,c,map,fuse,remaining_work,remaining_bytes-used) == CompactStatus.Ready;
            }
            if ok {
                used += fuse.bytes;
                if used > remaining_bytes { ok = false; }
            }
            if ok {
                var has_calls = false;
                for ins in eng.pool.insns[b.insns_start..b.insns_start+b.insns_len] {
                    if ins.opcode == 0x10 || ins.opcode == 0x12 { has_calls = true; break; }
                }
                let s = PreparedSlot {
                    kind: PREPARED_WHOLE,
                    body: body,
                    type_index: plan.type_index,
                    engine: eng.engine_id,
                    source: m,
                    has_calls: has_calls,
                    has_memory: acc.entries.len > 0,
                    has_fusions: fuse.patterns.len > 0,
                    fn_work: c.work, fn_bytes: c.retained_bytes,
                    ops_start: out.ops.len, ops_len: c.ops.len,
                    sides_start: out.sides.len, sides_len: c.sides.len,
                    targets_start: out.targets.len, targets_len: c.targets.len,
                    types_start: out.types.len, types_len: c.types.len,
                    catches_start: out.catches.len, catches_len: c.catches.len,
                    handlers_start: out.handlers.len, handlers_len: c.handlers.len,
                    map_work: map.work, map_bytes: map.retained_bytes,
                    s2c_start: out.s2c.len, s2c_len: map.source_to_compact.len,
                    c2s_start: out.c2s.len, c2s_len: map.compact_to_source.len,
                    succ_start: out.succs.len, succ_len: map.successors.len,
                    mtgt_start: out.mtargets.len, mtgt_len: map.targets.len,
                    ctrl_work: ctrl.work, ctrl_bytes: ctrl.retained_bytes,
                    blk_start: out.blocks.len, blk_len: ctrl.blocks.len,
                    mem_work: acc.work, mem_bytes: acc.bytes,
                    acc_start: out.accesses.len, acc_len: acc.entries.len,
                    fuse_work: fuse.work, fuse_bytes: fuse.bytes,
                    fstarts_start: out.fstarts.len, fstarts_len: fuse.starts.len,
                    fpats_start: out.fpatterns.len, fpats_len: fuse.patterns.len,
                    ..
                };
                out.ops.append(c.ops[..]);
                out.origins.append(c.origins[..]);
                out.sides.append(c.sides[..]);
                out.targets.append(c.targets[..]);
                out.types.append(c.types[..]);
                out.catches.append(c.catches[..]);
                out.handlers.append(c.handlers[..]);
                out.s2c.append(map.source_to_compact[..]);
                out.c2s.append(map.compact_to_source[..]);
                out.succs.append(map.successors[..]);
                out.mtargets.append(map.targets[..]);
                out.blocks.append(ctrl.blocks[..]);
                out.accesses.append(acc.entries[..]);
                out.fstarts.append(fuse.starts[..]);
                out.fpatterns.append(fuse.patterns[..]);
                out.slots.push(s);
                retained_bytes += used;
                accepted += 1;
            } else {
                declined += 1;
                out.slots.push(PreparedSlot {});
            }
        } else {
            let extra,_ = compact_prefix_cost(b.insns_len,declarations);
            if extra < 0 || extra > COMPACT_WORK-attempted_work {
                attempted_work = COMPACT_WORK;
                declined += 1;
                out.slots.push(PreparedSlot {});
            } else {
                attempted_work += extra;
                let pst = prepare_compact_prefix(eng,m,body,calls,pref,extra,remaining_bytes);
                if pst == CompactStatus.Ready {
                    let s = PreparedSlot {
                        kind: PREPARED_PREFIX,
                        body: body,
                        type_index: pref.type_index,
                        engine: pref.engine,
                        source: pref.source,
                        has_calls: pref.has_calls,
                        ops_start: out.ops.len, ops_len: pref.ops.len,
                        prefix_boundary: pref.boundary,
                        prefix_work: pref.work,
                        prefix_bytes: pref.bytes,
                        ..
                    };
                    out.ops.append(pref.ops[..]);
                    for _ in pref.ops.len { out.origins.push(pref.boundary); }
                    out.slots.push(s);
                    retained_bytes += pref.bytes;
                    accepted += 1;
                } else {
                    declined += 1;
                    out.slots.push(PreparedSlot {});
                }
            }
        }
    }

    if accepted == 0 {
        clear_prepared_compact_module(out);
        return false;
    }
    out.retained_bytes = retained_bytes;
    out.attempted_work = attempted_work;
    out.declined = declined;
    if !verify_compact_module(eng,m,calls,memories,out,fault) {
        clear_prepared_compact_module(out);
        return false;
    }
    return true;
}
