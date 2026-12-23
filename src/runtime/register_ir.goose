namespace wrt;

import std;
import types.types;
import decode.module;
import runtime.store;
import runtime.plan;
import runtime.effects;

let MAX_REG_WORK: i64 = 100000;
let MAX_REG_BYTES: i64 = 1048576;
let MAX_REG_ACTIVATION_BYTES: i64 = 2097152;
let REG_I64_MAX: i64 = 0x7fffffffffffffff;

// Exact Rust 64-bit layout constants verified on rust-2fe6f48.
let REG_SIZE_ADMISSION: i64 = 112;
let REG_SIZE_FUNCTION: i64 = 296;
let REG_SIZE_OP: i64 = 16;
let REG_SIZE_EVENT: i64 = 40;
let REG_SIZE_STACK_SLOT: i64 = 8;
let REG_SIZE_CONST: i64 = 16;
let REG_SIZE_MEM_ARG: i64 = 16;
let REG_SIZE_IR_LABEL: i64 = 12;

enum RegDeclined {
    Ok,
    Unsupported,
    MissingPlan,
    Budget,
    Allocation,
    Metadata,
}

enum RegNumericType {
    I32,
    I64,
    F32,
    F64,
}

fn reg_add(a: i64, b: i64) -> i64, bool {
    if a < 0 || b < 0 || b > REG_I64_MAX - a { return 0, false; }
    return a + b, true;
}

fn reg_mul(a: i64, b: i64) -> i64, bool {
    if a < 0 || b < 0 { return 0, false; }
    if a == 0 || b == 0 { return 0, true; }
    if a > REG_I64_MAX / b { return 0, false; }
    return a * b, true;
}

fn reg_admitted_type(vt: wtype::ValType) -> RegNumericType, bool {
    if vt.kind == wtype::ValKind.I32 { return RegNumericType.I32, true; }
    if vt.kind == wtype::ValKind.I64 { return RegNumericType.I64, true; }
    if vt.kind == wtype::ValKind.F32 { return RegNumericType.F32, true; }
    if vt.kind == wtype::ValKind.F64 { return RegNumericType.F64, true; }
    return RegNumericType.I32, false;
}

fn reg_memory_signature(op: u16) -> RegNumericType, i64, bool, bool {
    if op < 0x28 || op > 0x3e { return RegNumericType.I32, 0, false, false; }
    var ty = RegNumericType.I32;
    if op == 0x29 || (op >= 0x30 && op <= 0x35) || op == 0x37 || (op >= 0x3c && op <= 0x3e) {
        ty = RegNumericType.I64;
    } else if op == 0x2a || op == 0x38 {
        ty = RegNumericType.F32;
    } else if op == 0x2b || op == 0x39 {
        ty = RegNumericType.F64;
    }
    var width: i64 = 2;
    if op == 0x28 || op == 0x2a || (op >= 0x34 && op <= 0x36) || op == 0x38 || op == 0x3e {
        width = 4;
    } else if op == 0x29 || op == 0x2b || op == 0x37 || op == 0x39 {
        width = 8;
    } else if op == 0x2c || op == 0x2d || op == 0x30 || op == 0x31 || op == 0x3a || op == 0x3c {
        width = 1;
    }
    return ty, width, op >= 0x36, true;
}

fn reg_memory_eligible(ty: wtype::MemoryType) -> bool {
    return ty.index_type == wtype::IndexType.I32 && !ty.shared && ty.page_size_log2 == 16;
}

fn reg_memory_declared(eng: const Engine&, m: ModuleHandle, index: u32) -> wtype::MemoryType, bool {
    let me = eng.modules[m.index];
    var remaining = index as i64;
    for imp in eng.pool.imports[me.imports_start..me.imports_start + me.imports_len] {
        if imp.kind == wdec::ImportKindTag.Memory {
            if remaining == 0 { return imp.mem_type, true; }
            remaining -= 1;
        }
    }
    if remaining < 0 || remaining >= me.memories_len { return wtype::MemoryType {}, false; }
    return eng.pool.memories[me.memories_start + remaining], true;
}

fn reg_numeric_signature(op: u16) -> RegNumericType, RegNumericType, bool, bool {
    if op == 0x45 { return RegNumericType.I32, RegNumericType.I32, false, true; }
    if op == 0x50 { return RegNumericType.I64, RegNumericType.I32, false, true; }
    if op >= 0x46 && op <= 0x4f { return RegNumericType.I32, RegNumericType.I32, true, true; }
    if op >= 0x51 && op <= 0x5a { return RegNumericType.I64, RegNumericType.I32, true, true; }
    if op >= 0x5b && op <= 0x60 { return RegNumericType.F32, RegNumericType.I32, true, true; }
    if op >= 0x61 && op <= 0x66 { return RegNumericType.F64, RegNumericType.I32, true, true; }
    if (op >= 0x67 && op <= 0x69) || op == 0xc0 || op == 0xc1 { return RegNumericType.I32, RegNumericType.I32, false, true; }
    if op >= 0x6a && op <= 0x78 { return RegNumericType.I32, RegNumericType.I32, true, true; }
    if (op >= 0x79 && op <= 0x7b) || (op >= 0xc2 && op <= 0xc4) { return RegNumericType.I64, RegNumericType.I64, false, true; }
    if op >= 0x7c && op <= 0x8a { return RegNumericType.I64, RegNumericType.I64, true, true; }
    if op >= 0x8b && op <= 0x91 { return RegNumericType.F32, RegNumericType.F32, false, true; }
    if op >= 0x92 && op <= 0x98 { return RegNumericType.F32, RegNumericType.F32, true, true; }
    if op >= 0x99 && op <= 0x9f { return RegNumericType.F64, RegNumericType.F64, false, true; }
    if op >= 0xa0 && op <= 0xa6 { return RegNumericType.F64, RegNumericType.F64, true, true; }
    if op == 0xa7 { return RegNumericType.I64, RegNumericType.I32, false, true; }
    if op == 0xa8 || op == 0xa9 || op == 0xfc00 || op == 0xfc01 { return RegNumericType.F32, RegNumericType.I32, false, true; }
    if op == 0xaa || op == 0xab || op == 0xfc02 || op == 0xfc03 { return RegNumericType.F64, RegNumericType.I32, false, true; }
    if op == 0xac || op == 0xad { return RegNumericType.I32, RegNumericType.I64, false, true; }
    if op == 0xae || op == 0xaf || op == 0xfc04 || op == 0xfc05 { return RegNumericType.F32, RegNumericType.I64, false, true; }
    if op == 0xb0 || op == 0xb1 || op == 0xfc06 || op == 0xfc07 { return RegNumericType.F64, RegNumericType.I64, false, true; }
    if op == 0xb2 || op == 0xb3 { return RegNumericType.I32, RegNumericType.F32, false, true; }
    if op == 0xb4 || op == 0xb5 { return RegNumericType.I64, RegNumericType.F32, false, true; }
    if op == 0xb6 { return RegNumericType.F64, RegNumericType.F32, false, true; }
    if op == 0xb7 || op == 0xb8 { return RegNumericType.I32, RegNumericType.F64, false, true; }
    if op == 0xb9 || op == 0xba { return RegNumericType.I64, RegNumericType.F64, false, true; }
    if op == 0xbb { return RegNumericType.F32, RegNumericType.F64, false, true; }
    if op == 0xbc { return RegNumericType.F32, RegNumericType.I32, false, true; }
    if op == 0xbd { return RegNumericType.F64, RegNumericType.I64, false, true; }
    if op == 0xbe { return RegNumericType.I32, RegNumericType.F32, false, true; }
    if op == 0xbf { return RegNumericType.I64, RegNumericType.F64, false, true; }
    return RegNumericType.I32, RegNumericType.I32, false, false;
}

fn reg_prefix_instruction(eng: const Engine&, m: ModuleHandle, ins: wdec::Instruction) -> bool {
    let op = ins.opcode;
    let ok_op = (op >= 1 && op <= 3) || op == 0xb || op == 0x1a ||
                (op >= 0x20 && op <= 0x22) || (op >= 0x28 && op <= 0x3e) ||
                (op >= 0x41 && op <= 0xc4) || (op >= 0xfc00 && op <= 0xfc07);
    if !ok_op { return false; }
    if ins.imm_kind == wdec::IMM_MEMARG {
        let ty, found = reg_memory_declared(eng, m, ins.b);
        return found && reg_memory_eligible(ty);
    }
    return true;
}

struct RegBudget {
    work: i64 = 0,
    bytes: i64 = 0,
}

fn reg_budget_new(work: i64, bytes: i64) -> RegBudget {
    let w = if work < 0 { 0 } else if work > MAX_REG_WORK { MAX_REG_WORK } else { work };
    let b = if bytes < 0 { 0 } else if bytes > MAX_REG_BYTES { MAX_REG_BYTES } else { bytes };
    return RegBudget { work: w, bytes: b };
}

fn reg_budget_reserve(budget: RegBudget&, work: i64, bytes: i64) -> RegDeclined {
    if work < 0 || bytes < 0 || work > budget.work || bytes > budget.bytes {
        return RegDeclined.Budget;
    }
    budget.work -= work;
    budget.bytes -= bytes;
    return RegDeclined.Ok;
}

struct RegConstant {
    ty: RegNumericType = RegNumericType.I32,
    bits: u64 = 0,
}

let ROP_EXIT_TO_DECODED: u8 = 0;
let ROP_MOVE: u8 = 1;
let ROP_CONST: u8 = 2;
let ROP_UNARY: u8 = 3;
let ROP_BINARY: u8 = 4;
let ROP_JUMP: u8 = 5;
let ROP_BRANCH: u8 = 6;
let ROP_TABLE: u8 = 7;
let ROP_MEMORY: u8 = 8;
let ROP_EXIT: u8 = 9;

struct RegOperation {
    kind: u8 = 0,
    opcode: u16 = 0,
    a: u32 = 0,
    b: u32 = 0,
    c: u32 = 0,
    in_ty: RegNumericType = RegNumericType.I32,
    out_ty: RegNumericType = RegNumericType.I32,
}

struct RegMemoryArg {
    memory: u32 = 0,
    offset: u64 = 0,
    align: u32 = 0,
}

struct RegStackSlot {
    slot: u32 = 0,
    ty: RegNumericType = RegNumericType.I32,
}

struct RegSourceEvent {
    source_pc: i64 = 0,
    opcode: u16 = 0,
    effect: Effect = Effect { EffectFamily.Numeric, false, false, false, false },
    fuel_charge: u8 = 1,
    cancellation_checkpoint: bool = true,
    stack_start: u32 = 0,
    stack_end: u32 = 0,
    succ_start: u32 = 0,
    succ_end: u32 = 0,
}

root struct RegAdmission {
    engine: u64 = 0,
    source: ModuleHandle = ModuleHandle {},
    body: i64 = -1,
    type_index: i64 = -1,
    locals: RegNumericType[>..<] = [],
    results: RegNumericType[>..<] = [],
    stack_peak: i64 = 0,
    slots: u32 = 0,
    work: i64 = 0,
}

fn reg_clear_admission(out: RegAdmission&) {
    out.engine = 0;
    out.source = ModuleHandle {};
    out.body = -1;
    out.type_index = -1;
    out.locals.clear();
    out.results.clear();
    out.stack_peak = 0;
    out.slots = 0;
    out.work = 0;
}

fn reg_inspect_range(eng: const Engine&, m: ModuleHandle, body: i64, budget: RegBudget,
        has_prefix: bool, prefix_end: i64, out: RegAdmission&) -> RegDeclined {
    reg_clear_admission(out);
    if !module_handle_valid(eng, m) { return RegDeclined.MissingPlan; }
    let pi = function_plan_index(eng, m, body);
    if pi < 0 { return RegDeclined.MissingPlan; }
    let plan = eng.function_plans[pi];
    let bi = module_body_index(eng, m, body);
    if bi < 0 { return RegDeclined.Metadata; }
    let b = eng.pool.bodies[bi];
    let me = eng.modules[m.index];
    let ty = eng_subtype(eng, m.index, plan.type_index as u32);
    let local_count, ok_lc = reg_add(ty.len1, b.locals_len);
    if !ok_lc { return RegDeclined.Budget; }
    if has_prefix && (prefix_end <= 0 || prefix_end >= b.insns_len) { return RegDeclined.Metadata; }
    let source_count = if has_prefix { prefix_end + 1 } else { b.insns_len };
    let w0, ok0 = reg_mul(source_count, 4);
    if !ok0 { return RegDeclined.Budget; }
    let w1, ok1 = reg_add(w0, local_count);
    if !ok1 { return RegDeclined.Budget; }
    var work, ok2 = reg_add(w1, ty.len2);
    if !ok2 { return RegDeclined.Budget; }
    let slots_i64, ok_sl = reg_add(local_count, plan.stack_peak);
    if !ok_sl || slots_i64 > 0xffffffff { return RegDeclined.Budget; }
    let decl_types, ok_dt = reg_add(local_count, ty.len2);
    if !ok_dt { return RegDeclined.Budget; }
    let bytes, ok_by = reg_add(REG_SIZE_ADMISSION, decl_types);
    if !ok_by || work > budget.work || bytes > budget.bytes { return RegDeclined.Budget; }

    let params = eng.pool.val_types[ty.start1..ty.start1 + ty.len1];
    let locals = eng.pool.local_types[b.locals_start..b.locals_start + b.locals_len];
    let results = eng.pool.val_types[ty.start2..ty.start2 + ty.len2];
    for vt in params { let _, ok = reg_admitted_type(vt); if !ok { return RegDeclined.Unsupported; } }
    for vt in locals { let _, ok = reg_admitted_type(vt); if !ok { return RegDeclined.Unsupported; } }
    for vt in results { let _, ok = reg_admitted_type(vt); if !ok { return RegDeclined.Unsupported; } }

    let check_len = if has_prefix { prefix_end } else { b.insns_len };
    for ins in eng.pool.insns[b.insns_start..b.insns_start + check_len] {
        let op = ins.opcode;
        let ok_op = (op >= 1 && op <= 5) || (op >= 0xb && op <= 0xf) || op == 0x1a ||
                    (op >= 0x20 && op <= 0x22) || (op >= 0x28 && op <= 0x3e) ||
                    (op >= 0x41 && op <= 0xc4) || (op >= 0xfc00 && op <= 0xfc07);
        if !ok_op { return RegDeclined.Unsupported; }
        if ins.imm_kind == wdec::IMM_MEMARG {
            let nw, okw = reg_add(work, me.imports_len);
            if !okw || nw > budget.work { return RegDeclined.Budget; }
            work = nw;
            let mty, found = reg_memory_declared(eng, m, ins.b);
            if !found || !reg_memory_eligible(mty) { return RegDeclined.Unsupported; }
        } else if ins.imm_kind == wdec::IMM_BR_TABLE {
            let t1, okt1 = reg_add(wdec::pool_len(ins), 1);
            if !okt1 { return RegDeclined.Budget; }
            let nw, okw = reg_add(work, t1);
            if !okw || nw > budget.work { return RegDeclined.Budget; }
            work = nw;
        } else if ins.imm_kind == wdec::IMM_BLOCK_TYPE {
            return RegDeclined.Unsupported;
        } else if ins.imm_kind == wdec::IMM_BLOCK {
            let bt = ins.u64_val as! i64;
            if bt >= 0 {
                if bt >= me.subtypes_len { return RegDeclined.Metadata; }
                let bty = eng_subtype(eng, m.index, bt as u32);
                if bty.comp_kind != wtype::CompositeKind.Func { return RegDeclined.Metadata; }
                let ar, okar = reg_add(bty.len1, bty.len2);
                if !okar { return RegDeclined.Budget; }
                let nw, okw = reg_add(work, ar);
                if !okw || nw > budget.work { return RegDeclined.Budget; }
                work = nw;
                for vt in eng.pool.val_types[bty.start1..bty.start1 + bty.len1] {
                    let _, ok = reg_admitted_type(vt);
                    if !ok { return RegDeclined.Unsupported; }
                }
                for vt in eng.pool.val_types[bty.start2..bty.start2 + bty.len2] {
                    let _, ok = reg_admitted_type(vt);
                    if !ok { return RegDeclined.Unsupported; }
                }
            } else if bt != -64 && bt != -1 && bt != -2 && bt != -3 && bt != -4 {
                return RegDeclined.Unsupported;
            }
        }
    }

    for vt in params { let nt, _ = reg_admitted_type(vt); out.locals.push(nt); }
    for vt in locals { let nt, _ = reg_admitted_type(vt); out.locals.push(nt); }
    for vt in results { let nt, _ = reg_admitted_type(vt); out.results.push(nt); }
    out.engine = eng.engine_id;
    out.source = m;
    out.body = body;
    out.type_index = plan.type_index;
    out.stack_peak = plan.stack_peak;
    out.slots = slots_i64 as u32;
    out.work = work;
    return RegDeclined.Ok;
}

fn reg_inspect(eng: const Engine&, m: ModuleHandle, body: i64, budget: RegBudget, out: RegAdmission&) -> RegDeclined {
    return reg_inspect_range(eng, m, body, budget, false, 0, out);
}

fn reg_inspect_prefix(eng: const Engine&, m: ModuleHandle, body: i64, budget: RegBudget,
        end: i64, out: RegAdmission&) -> RegDeclined {
    return reg_inspect_range(eng, m, body, budget, true, end, out);
}

fn reg_admission_matches(eng: const Engine&, m: ModuleHandle, engine_id: u64, source: ModuleHandle,
        body: i64, type_index: i64) -> bool {
    if engine_id != eng.engine_id || source != m || !module_handle_valid(eng, m) { return false; }
    let pi = function_plan_index(eng, m, body);
    return pi >= 0 && eng.function_plans[pi].type_index == type_index;
}

root struct RegDraft {
    operations: RegOperation[>..<] = [],
    events: RegSourceEvent[>..<] = [],
    stack_slots: RegStackSlot[>..<] = [],
    targets: u32[>..<] = [],
    constants: RegConstant[>..<] = [],
    memory: RegMemoryArg[>..<] = [],
    results: u32[>..<] = [],
    // Explicit reserved capacities (-1 means use exact vector length).
    cap_ops: i64 = -1,
    cap_events: i64 = -1,
    cap_stack: i64 = -1,
    cap_targets: i64 = -1,
    cap_consts: i64 = -1,
    cap_memory: i64 = -1,
    cap_results: i64 = -1,
}

fn reg_clear_draft(d: RegDraft&) {
    d.operations.clear();
    d.events.clear();
    d.stack_slots.clear();
    d.targets.clear();
    d.constants.clear();
    d.memory.clear();
    d.results.clear();
    d.cap_ops = -1;
    d.cap_events = -1;
    d.cap_stack = -1;
    d.cap_targets = -1;
    d.cap_consts = -1;
    d.cap_memory = -1;
    d.cap_results = -1;
}

root struct RegFunction {
    engine: u64 = 0,
    source: ModuleHandle = ModuleHandle {},
    body: i64 = -1,
    type_index: i64 = -1,
    stack_peak: i64 = 0,
    slots: u32 = 0,
    adm_work: i64 = 0,
    locals: RegNumericType[>..<] = [],
    results_ty: RegNumericType[>..<] = [],
    operations: RegOperation[>..<] = [],
    events: RegSourceEvent[>..<] = [],
    stack_slots: RegStackSlot[>..<] = [],
    targets: u32[>..<] = [],
    constants: RegConstant[>..<] = [],
    memory: RegMemoryArg[>..<] = [],
    result_slots: u32[>..<] = [],
    retained_bytes: i64 = 0,
    work: i64 = 0,
}

fn reg_clear_function(f: RegFunction&) {
    f.engine = 0;
    f.source = ModuleHandle {};
    f.body = -1;
    f.type_index = -1;
    f.stack_peak = 0;
    f.slots = 0;
    f.adm_work = 0;
    f.locals.clear();
    f.results_ty.clear();
    f.operations.clear();
    f.events.clear();
    f.stack_slots.clear();
    f.targets.clear();
    f.constants.clear();
    f.memory.clear();
    f.result_slots.clear();
    f.retained_bytes = 0;
    f.work = 0;
}

struct RegIrLabel {
    start: u32 = 0,
    end: u32 = 0,
    is_loop: bool = false,
}

fn reg_ir_branch(labels: const RegIrLabel[:], depth: u32, terminal: u32) -> u32, RegDeclined {
    let d = depth as i64;
    if d == labels.len { return terminal, RegDeclined.Ok; }
    if d > labels.len { return 0, RegDeclined.Metadata; }
    let label = labels[labels.len - 1 - d];
    if label.is_loop { return label.start, RegDeclined.Ok; }
    if label.end == 0xffffffff { return 0, RegDeclined.Metadata; }
    return label.end + 1, RegDeclined.Ok;
}

fn reg_cap_or_len(cap: i64, length: i64) -> i64 {
    return if cap >= length { cap } else { length };
}

fn reg_check_draft(eng: Engine&, m: ModuleHandle, adm: const RegAdmission&, draft: const RegDraft&,
        budget: RegBudget&, has_prefix: bool, prefix_end: i64, out: RegFunction&) -> RegDeclined {
    reg_clear_function(out);
    if !reg_admission_matches(eng, m, adm.engine, adm.source, adm.body, adm.type_index) {
        return RegDeclined.Metadata;
    }
    let bi = module_body_index(eng, m, adm.body);
    if bi < 0 { return RegDeclined.Metadata; }
    let b = eng.pool.bodies[bi];
    if has_prefix && (prefix_end <= 0 || prefix_end >= b.insns_len) { return RegDeclined.Metadata; }
    let n = if has_prefix { prefix_end + 1 } else { b.insns_len };
    if draft.events.len != n || draft.operations.len != n { return RegDeclined.Metadata; }

    var bytes, ok = reg_add(REG_SIZE_FUNCTION, adm.locals.len + adm.results.len);
    if !ok { return RegDeclined.Budget; }
    let caps: i64[7] = [
        reg_cap_or_len(draft.cap_ops, draft.operations.len),
        reg_cap_or_len(draft.cap_events, draft.events.len),
        reg_cap_or_len(draft.cap_stack, draft.stack_slots.len),
        reg_cap_or_len(draft.cap_targets, draft.targets.len),
        reg_cap_or_len(draft.cap_consts, draft.constants.len),
        reg_cap_or_len(draft.cap_memory, draft.memory.len),
        reg_cap_or_len(draft.cap_results, draft.results.len),
    ];
    let sizes: i64[7] = [
        REG_SIZE_OP, REG_SIZE_EVENT, REG_SIZE_STACK_SLOT, 4, REG_SIZE_CONST, REG_SIZE_MEM_ARG, 4,
    ];
    for i in 7 {
        let cb, okc = reg_mul(caps[i], sizes[i]);
        if !okc { return RegDeclined.Budget; }
        let nb, okn = reg_add(bytes, cb);
        if !okn { return RegDeclined.Budget; }
        bytes = nb;
    }
    let wn4, okw0 = reg_mul(n, 4);
    if !okw0 { return RegDeclined.Budget; }
    var work, okw1 = reg_add(adm.work, wn4);
    if !okw1 { return RegDeclined.Budget; }
    let wextra1, okw2 = reg_add(draft.stack_slots.len, draft.targets.len);
    if !okw2 { return RegDeclined.Budget; }
    let wextra2, okw3 = reg_add(draft.constants.len, draft.results.len);
    if !okw3 { return RegDeclined.Budget; }
    let wextra, okw4 = reg_add(wextra1, wextra2);
    if !okw4 { return RegDeclined.Budget; }
    work, okw1 = reg_add(work, wextra);
    if !okw1 { return RegDeclined.Budget; }
    let wmem, okwm = reg_mul(draft.memory.len, eng.modules[m.index].imports_len);
    if !okwm { return RegDeclined.Budget; }
    work, okw1 = reg_add(work, wmem);
    if !okw1 { return RegDeclined.Budget; }
    if has_prefix {
        work, okw1 = reg_add(work, draft.stack_slots.len);
        if !okw1 { return RegDeclined.Budget; }
    }
    let lbl_bytes, oklb = reg_mul(n, REG_SIZE_IR_LABEL);
    if !oklb { return RegDeclined.Budget; }
    let shape_bytes = if has_prefix { adm.stack_peak } else { 0 };
    let peak0, okp0 = reg_add(bytes, lbl_bytes);
    if !okp0 { return RegDeclined.Budget; }
    let peak, okp1 = reg_add(peak0, shape_bytes);
    if !okp1 || work > budget.work || peak > budget.bytes { return RegDeclined.Budget; }
    if n > 0xffffffff { return RegDeclined.Budget; }
    let terminal = n as u32;

    ensure_controls(eng, bi);
    let ctrl_base = eng.fast_fns[bi].control_start;
    var labels: RegIrLabel[>..] = [];
    var prefix_shape: RegNumericType[>..] = [];
    var stack_end: u32 = 0;
    var edge_end: u32 = 0;
    var memory_end: i64 = 0;

    for pc in n {
        let ev = draft.events[pc];
        let op = draft.operations[pc];
        let src = eng.pool.insns[b.insns_start + pc];
        let barrier = has_prefix && pc == prefix_end;
        if barrier != (op.kind == ROP_EXIT_TO_DECODED) { return RegDeclined.Metadata; }
        if barrier && reg_prefix_instruction(eng, m, src) { return RegDeclined.Metadata; }
        if has_prefix && !barrier && !reg_prefix_instruction(eng, m, src) { return RegDeclined.Metadata; }
        if ev.source_pc != pc || ev.opcode != src.opcode || ev.effect != source_effect(src.opcode) ||
           ev.fuel_charge != 1 || !ev.cancellation_checkpoint ||
           ev.stack_start != stack_end || ev.succ_start != edge_end {
            return RegDeclined.Metadata;
        }
        let ss = ev.stack_start as i64;
        let se = ev.stack_end as i64;
        let ts = ev.succ_start as i64;
        let te = ev.succ_end as i64;
        if se < ss || se > draft.stack_slots.len || te < ts || te > draft.targets.len {
            return RegDeclined.Metadata;
        }
        let stack = draft.stack_slots[ss..se];
        let targets = draft.targets[ts..te];
        if stack.len > adm.stack_peak { return RegDeclined.Metadata; }
        if has_prefix {
            if stack.len != prefix_shape.len { return RegDeclined.Metadata; }
            for i in stack.len {
                if stack[i].ty != prefix_shape[i] { return RegDeclined.Metadata; }
            }
        }
        for slot, h in stack {
            if (slot.slot as i64) != adm.locals.len + h { return RegDeclined.Metadata; }
        }
        let next_i64 = pc + 1;
        if next_i64 > 0xffffffff { return RegDeclined.Budget; }
        let next = next_i64 as u32;

        // Check expected successor edges
        var exp_len: i64 = 0;
        var exp0: u32 = 0;
        var exp1: u32 = 0;
        if !barrier {
            if src.opcode >= 2 && src.opcode <= 4 {
                let ce = eng.controls[ctrl_base + pc];
                if ce.end == 0xffffffff { return RegDeclined.Metadata; }
                labels.push(RegIrLabel { start: next, end: ce.end, is_loop: src.opcode == 3 });
                exp0 = next;
                exp_len = 1;
                if src.opcode == 4 {
                    if ce.other != 0xffffffff {
                        if ce.other == 0xffffffff - 1 { return RegDeclined.Budget; }
                        exp1 = ce.other + 1;
                    } else {
                        exp1 = ce.end;
                    }
                    exp_len = 2;
                }
            } else if src.opcode == 5 {
                if labels.len == 0 { return RegDeclined.Metadata; }
                exp0 = labels[labels.len - 1].end;
                exp_len = 1;
            } else if src.opcode == 0xb {
                if labels.len > 0 { let _ = labels.pop(); }
                exp0 = next;
                exp_len = 1;
            } else if src.opcode == 0xc || src.opcode == 0xd {
                if src.imm_kind != wdec::IMM_INDEX { return RegDeclined.Metadata; }
                let tgt, st = reg_ir_branch(labels, src.a, terminal);
                if st != RegDeclined.Ok { return st; }
                exp0 = tgt;
                exp_len = 1;
                if src.opcode == 0xd { exp1 = next; exp_len = 2; }
            } else if src.opcode == 0xe {
                if src.imm_kind != wdec::IMM_BR_TABLE { return RegDeclined.Metadata; }
                let dlen = wdec::pool_len(src);
                if targets.len != dlen + 1 { return RegDeclined.Metadata; }
                for j in dlen {
                    let tgt, st = reg_ir_branch(labels, eng.pool.u32_pool[wdec::pool_start(src) + j], terminal);
                    if st != RegDeclined.Ok || targets[j] != tgt { return RegDeclined.Metadata; }
                }
                let dtgt, dst = reg_ir_branch(labels, src.b, terminal);
                if dst != RegDeclined.Ok || targets[dlen] != dtgt { return RegDeclined.Metadata; }
            } else if src.opcode == 0xf {
                exp0 = terminal;
                exp_len = 1;
            } else {
                exp0 = next;
                exp_len = 1;
            }
        }
        if src.opcode != 0xe || barrier {
            if targets.len != exp_len { return RegDeclined.Metadata; }
            if exp_len >= 1 && targets[0] != exp0 { return RegDeclined.Metadata; }
            if exp_len == 2 && targets[1] != exp1 { return RegDeclined.Metadata; }
        }
        for t in targets {
            if t > terminal { return RegDeclined.Metadata; }
        }

        // Validate operation against source instruction and slot types
        var valid = false;
        if op.kind == ROP_EXIT_TO_DECODED {
            valid = barrier && targets.len == 0;
        } else if op.kind == ROP_MOVE {
            if src.imm_kind != wdec::IMM_INDEX { return RegDeclined.Metadata; }
            var shape = false;
            if src.opcode == 0x20 {
                shape = op.a == src.a && (op.b as i64) == adm.locals.len + stack.len;
            } else if src.opcode == 0x21 || src.opcode == 0x22 {
                shape = op.b == src.a && stack.len > 0 && stack[stack.len - 1].slot == op.a;
            }
            let in_ok = reg_slot_is_input(adm.locals, stack, op.a, op.in_ty);
            let out_ok = reg_slot_is_output(adm.locals, adm.slots, op.b, op.in_ty);
            valid = shape && in_ok && out_ok;
        } else if op.kind == ROP_CONST {
            if (op.a as i64) < draft.constants.len {
                let c = draft.constants[op.a];
                var c_ok = false;
                if src.imm_kind == wdec::IMM_I32 { c_ok = c.ty == RegNumericType.I32 && c.bits == (src.a as u64); }
                else if src.imm_kind == wdec::IMM_I64 { c_ok = c.ty == RegNumericType.I64 && c.bits == src.u64_val; }
                else if src.imm_kind == wdec::IMM_F32 { c_ok = c.ty == RegNumericType.F32 && c.bits == (src.a as u64); }
                else if src.imm_kind == wdec::IMM_F64 { c_ok = c.ty == RegNumericType.F64 && c.bits == src.u64_val; }
                valid = c_ok && (op.b as i64) == adm.locals.len + stack.len &&
                        reg_slot_is_output(adm.locals, adm.slots, op.b, c.ty);
            }
        } else if op.kind == ROP_UNARY {
            let si, sr, sbin, sok = reg_numeric_signature(op.opcode);
            valid = op.opcode == src.opcode && sok && !sbin && si == op.in_ty && sr == op.out_ty &&
                    stack.len > 0 && stack[stack.len - 1].slot == op.a && op.b == op.a &&
                    reg_slot_is_input(adm.locals, stack, op.a, op.in_ty) &&
                    reg_slot_is_output(adm.locals, adm.slots, op.b, op.out_ty);
        } else if op.kind == ROP_BINARY {
            let si, sr, sbin, sok = reg_numeric_signature(op.opcode);
            valid = op.opcode == src.opcode && sok && sbin && si == op.in_ty && sr == op.out_ty &&
                    stack.len >= 2 && stack[stack.len - 2].slot == op.a && stack[stack.len - 1].slot == op.b &&
                    op.c == op.a &&
                    reg_slot_is_input(adm.locals, stack, op.a, op.in_ty) &&
                    reg_slot_is_input(adm.locals, stack, op.b, op.in_ty) &&
                    reg_slot_is_output(adm.locals, adm.slots, op.c, op.out_ty);
        } else if op.kind == ROP_JUMP {
            let ok_j = (src.opcode >= 1 && src.opcode <= 3) || src.opcode == 5 ||
                       src.opcode == 0xb || src.opcode == 0xc || src.opcode == 0x1a;
            valid = ok_j && pc + 1 < n && targets.len == 1 && targets[0] == op.a;
        } else if op.kind == ROP_BRANCH {
            valid = (src.opcode == 4 || src.opcode == 0xd) &&
                    stack.len > 0 && stack[stack.len - 1].slot == op.a &&
                    reg_slot_is_input(adm.locals, stack, op.a, RegNumericType.I32) &&
                    targets.len == 2 && targets[0] == op.b && targets[1] == op.c;
        } else if op.kind == ROP_TABLE {
            valid = src.opcode == 0xe && op.b == ev.succ_start && op.c == ev.succ_end &&
                    stack.len > 0 && stack[stack.len - 1].slot == op.a &&
                    reg_slot_is_input(adm.locals, stack, op.a, RegNumericType.I32) &&
                    targets.len > 0;
        } else if op.kind == ROP_MEMORY {
            let mty, _, is_store, mok = reg_memory_signature(src.opcode);
            if !mok || src.imm_kind != wdec::IMM_MEMARG { return RegDeclined.Metadata; }
            if (op.a as i64) >= draft.memory.len { return RegDeclined.Metadata; }
            let arg = draft.memory[op.a];
            let decl_ty, found = reg_memory_declared(eng, m, src.b);
            let id_ok = (op.a as i64) == memory_end &&
                        arg.memory == src.b && arg.offset == src.u64_val && arg.align == src.a &&
                        found && reg_memory_eligible(decl_ty);
            memory_end += 1;
            if is_store {
                valid = id_ok && stack.len >= 2 &&
                        stack[stack.len - 2].slot == op.b && stack[stack.len - 1].slot == op.c &&
                        reg_slot_is_input(adm.locals, stack, op.b, RegNumericType.I32) &&
                        reg_slot_is_input(adm.locals, stack, op.c, mty);
            } else {
                valid = id_ok && stack.len > 0 &&
                        stack[stack.len - 1].slot == op.b && op.b == op.c &&
                        reg_slot_is_input(adm.locals, stack, op.b, RegNumericType.I32) &&
                        reg_slot_is_output(adm.locals, adm.slots, op.c, mty);
            }
        } else if op.kind == ROP_EXIT {
            let rs = op.a as i64;
            let re = op.b as i64;
            if (src.opcode == 0xf || (pc + 1 == n && src.opcode == 0xb)) &&
               rs <= re && re <= draft.results.len && re - rs == adm.results.len {
                valid = true;
                for j in adm.results.len {
                    if !reg_slot_is_input(adm.locals, stack, draft.results[rs + j], adm.results[j]) {
                        valid = false;
                        break;
                    }
                }
            }
        }
        if !valid { return RegDeclined.Metadata; }

        if has_prefix && !barrier {
            let sop = src.opcode;
            if (sop >= 1 && sop <= 3) || sop == 0xb || sop == 0x22 {
                // stack shape unchanged
            } else if sop == 0x1a || sop == 0x21 {
                if prefix_shape.len == 0 { return RegDeclined.Metadata; }
                let _ = prefix_shape.pop();
            } else if sop == 0x20 {
                if src.imm_kind != wdec::IMM_INDEX || (src.a as i64) >= adm.locals.len {
                    return RegDeclined.Metadata;
                }
                prefix_shape.push(adm.locals[src.a]);
            } else if sop >= 0x41 && sop <= 0x44 {
                if src.imm_kind == wdec::IMM_I32 { prefix_shape.push(RegNumericType.I32); }
                else if src.imm_kind == wdec::IMM_I64 { prefix_shape.push(RegNumericType.I64); }
                else if src.imm_kind == wdec::IMM_F32 { prefix_shape.push(RegNumericType.F32); }
                else if src.imm_kind == wdec::IMM_F64 { prefix_shape.push(RegNumericType.F64); }
                else { return RegDeclined.Metadata; }
            } else if sop >= 0x28 && sop <= 0x3e {
                let mty, _, is_store, mok = reg_memory_signature(sop);
                if !mok || prefix_shape.len == 0 { return RegDeclined.Metadata; }
                let _ = prefix_shape.pop();
                if is_store {
                    if prefix_shape.len == 0 { return RegDeclined.Metadata; }
                    let _ = prefix_shape.pop();
                } else {
                    prefix_shape.push(mty);
                }
            } else {
                let _, rty, is_bin, sok = reg_numeric_signature(sop);
                if !sok || prefix_shape.len == 0 { return RegDeclined.Metadata; }
                let _ = prefix_shape.pop();
                if is_bin {
                    if prefix_shape.len == 0 { return RegDeclined.Metadata; }
                    let _ = prefix_shape.pop();
                }
                prefix_shape.push(rty);
            }
        }
        stack_end = ev.stack_end;
        edge_end = ev.succ_end;
    }

    if (stack_end as i64) != draft.stack_slots.len || (edge_end as i64) != draft.targets.len ||
       memory_end != draft.memory.len || (!has_prefix && labels.len != 0) {
        return RegDeclined.Metadata;
    }
    budget.work -= work;
    budget.bytes -= bytes;

    out.engine = adm.engine;
    out.source = adm.source;
    out.body = adm.body;
    out.type_index = adm.type_index;
    out.stack_peak = adm.stack_peak;
    out.slots = adm.slots;
    out.adm_work = adm.work;
    out.locals.append(adm.locals[..]);
    out.results_ty.append(adm.results[..]);
    out.operations.append(draft.operations[..]);
    out.events.append(draft.events[..]);
    out.stack_slots.append(draft.stack_slots[..]);
    out.targets.append(draft.targets[..]);
    out.constants.append(draft.constants[..]);
    out.memory.append(draft.memory[..]);
    out.result_slots.append(draft.results[..]);
    out.retained_bytes = bytes;
    out.work = work;
    return RegDeclined.Ok;
}

fn reg_slot_is_input(locals: const RegNumericType[:], stack: const RegStackSlot[:], slot: u32, ty: RegNumericType) -> bool {
    let idx = slot as i64;
    if idx < locals.len { return locals[idx] == ty; }
    for entry in stack {
        if entry.slot == slot && entry.ty == ty { return true; }
    }
    return false;
}

fn reg_slot_is_output(locals: const RegNumericType[:], slots: u32, slot: u32, ty: RegNumericType) -> bool {
    if slot >= slots { return false; }
    let idx = slot as i64;
    if idx < locals.len { return locals[idx] == ty; }
    return true;
}

fn reg_from_draft(eng: Engine&, m: ModuleHandle, adm: const RegAdmission&, draft: const RegDraft&,
        budget: RegBudget&, out: RegFunction&) -> RegDeclined {
    return reg_check_draft(eng, m, adm, draft, budget, false, 0, out);
}

fn reg_from_prefix_draft(eng: Engine&, m: ModuleHandle, adm: const RegAdmission&, draft: const RegDraft&,
        budget: RegBudget&, end: i64, out: RegFunction&) -> RegDeclined {
    return reg_check_draft(eng, m, adm, draft, budget, true, end, out);
}

fn reg_function_matches(eng: const Engine&, m: ModuleHandle, f: const RegFunction&) -> bool {
    return reg_admission_matches(eng, m, f.engine, f.source, f.body, f.type_index);
}

fn reg_boundary_range(f: const RegFunction&, prepared_pc: i64) -> i64, i64, i64, bool {
    if prepared_pc < 0 || prepared_pc >= f.events.len { return -1, 0, 0, false; }
    let ev = f.events[prepared_pc];
    let s = ev.stack_start as i64;
    let e = ev.stack_end as i64;
    if s > e || e > f.stack_slots.len { return -1, 0, 0, false; }
    return ev.source_pc, s, e, true;
}

fn reg_materialization_range(eng: const Engine&, m: ModuleHandle, f: const RegFunction&, prepared_pc: i64) -> i64, i64, i64, bool {
    if !reg_function_matches(eng, m, f) { return -1, 0, 0, false; }
    return reg_boundary_range(f, prepared_pc);
}
