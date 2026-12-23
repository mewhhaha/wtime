namespace wrt;

import types.types;
import decode.module;
import runtime.store;
import runtime.effects;

enum SlotClass { Numeric, Vector, Reference }

fn slot_class(t: wtype::ValType) -> SlotClass {
    if t.kind == wtype::ValKind.V128 { return SlotClass.Vector; }
    if t.kind == wtype::ValKind.Ref { return SlotClass.Reference; }
    return SlotClass.Numeric;
}

fn opens_label(op: u16) -> bool {
    return (op >= 2 && op <= 4) || op == 6 || op == 0x1f;
}

// Preflight the entire request before publishing anything. Validated
// indices and body sizes fit u32. All charges below use 64-bit counts.
fn prepare_function_plans(eng: Engine&, m: ModuleHandle, max_work: i64 = 100000,
    max_bytes: i64 = 1048576) -> bool {
    if !module_handle_valid(eng,m) { return false; }
    let me = eng.modules[m.index];
    if me.plan_index >= 0 {
        let saved = eng.plans[me.plan_index];
        return saved.work <= max_work && saved.retained_bytes <= max_bytes;
    }
    var work = me.bodies_len;
    // Five i64s for the directory, eight per body and five per label.
    var bytes = 40+64*me.bodies_len;
    if work > max_work || bytes > max_bytes { return false; }
    for i in me.bodies_len {
        let b = eng.pool.bodies[me.bodies_start+i];
        let ty = eng_subtype(eng,m.index,eng.pool.functions[me.functions_start+i]);
        let cost = 3*b.insns_len+b.locals_len+ty.len1+ty.len2;
        if cost > max_work-work { return false; }
        work += cost;
        for pc in b.insns_start..b.insns_start+b.insns_len {
            if opens_label(eng.pool.insns[pc].opcode) {
                if max_bytes-bytes < 40 { return false; }
                bytes += 40;
            }
        }
    }

    let plans = FunctionPlans { eng.function_plans.len,me.bodies_len,eng.label_plans.len,bytes,work };
    for i in me.bodies_len {
        let b = eng.pool.bodies[me.bodies_start+i];
        let tid = eng.pool.functions[me.functions_start+i];
        let ty = eng_subtype(eng,m.index,tid);
        let start = eng.label_plans.len;
        for pc in b.insns_len {
            let ins = eng.pool.insns[b.insns_start+pc];
            if !opens_label(ins.opcode) { continue; }
            let params,results = block_param_result_counts(eng,m.index,ins);
            let catches = ins.imm_kind == wdec::IMM_TRY_TABLE;
            eng.label_plans.push(LabelPlan {
                source_pc: pc, params: params, results: results,
                handlers_start: if catches { wdec::pool_start(ins) } else { 0 },
                handlers_len: if catches { wdec::pool_len(ins) } else { 0 },
            });
        }
        eng.function_plans.push(FunctionPlan {
            body: i, type_index: tid, local_count: ty.len1+b.locals_len,
            stack_peak: b.stack_peak, maximum_nesting: b.maximum_nesting,
            locals_start: b.locals_start, labels_start: start, labels_len: eng.label_plans.len-start,
        });
    }
    eng.modules[m.index].plan_index = eng.plans.len;
    eng.plans.push(plans);
    return true;
}

fn function_plan_index(eng: const Engine&, m: ModuleHandle, body: i64) -> i64 {
    if module_body_index(eng,m,body) < 0 { return -1; }
    let pi = eng.modules[m.index].plan_index;
    if pi < 0 { return -1; }
    return eng.plans[pi].functions_start+body;
}

// Borrow the admitted type and local slices for the duration of a visit.
// An imported function has no body and cannot be used as a layout.
fn function_layout<Visit>(eng: const Engine&, m: ModuleHandle, body: i64) -> bool {
    let pi = function_plan_index(eng,m,body);
    if pi < 0 { return false; }
    let plan = eng.function_plans[pi];
    let ty = eng_subtype(eng,m.index,plan.type_index as u32);
    Visit(eng.pool.val_types[ty.start1..ty.start1+ty.len1],
        eng.pool.local_types[plan.locals_start..plan.locals_start+plan.local_count-ty.len1],
        eng.pool.val_types[ty.start2..ty.start2+ty.len2]);
    return true;
}

fn control_destination(eng: Engine&, m: ModuleHandle, body: i64, label: i64) -> ControlEntry,bool {
    let pi = function_plan_index(eng,m,body);
    if pi < 0 || label < 0 || label >= eng.function_plans[pi].labels_len { return ControlEntry {},false; }
    let pc = eng.label_plans[eng.function_plans[pi].labels_start+label].source_pc;
    let bi = eng.modules[m.index].bodies_start+body;
    ensure_controls(eng,bi);
    return eng.controls[eng.fast_fns[bi].control_start+pc],true;
}

fn planned_instruction(eng: const Engine&, m: ModuleHandle, body: i64, pc: i64) -> i64 {
    if function_plan_index(eng,m,body) < 0 { return -1; }
    let b = eng.pool.bodies[eng.modules[m.index].bodies_start+body];
    if pc < 0 || pc >= b.insns_len { return -1; }
    return b.insns_start+pc;
}

fn planned_effect(eng: const Engine&, m: ModuleHandle, body: i64, pc: i64) -> Effect,bool {
    let ip = planned_instruction(eng,m,body,pc);
    if ip < 0 { return source_effect(0xffff),false; }
    return source_effect(eng.pool.insns[ip].opcode),true;
}

// Return the range in the appropriate engine pool. The opcode determines
// whether this is a range of catches or of continuation handlers.
fn handler_range(eng: const Engine&, m: ModuleHandle, body: i64, pc: i64) -> i64,i64,bool {
    let ip = planned_instruction(eng,m,body,pc);
    if ip < 0 { return 0,0,false; }
    let ins = eng.pool.insns[ip];
    if ins.imm_kind != wdec::IMM_TRY_TABLE && ins.imm_kind != wdec::IMM_RESUME { return 0,0,false; }
    return wdec::pool_start(ins),wdec::pool_len(ins),true;
}
