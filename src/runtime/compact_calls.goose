namespace wrt;

import std;
import types.error;
import types.types;
import decode.module;
import runtime.store;
import runtime.canonical;
import runtime.links;
import runtime.invoke;
import runtime.compact;

struct CompactCallType {
    index: u32,
    expected: CanonicalTypeId,
    numeric: bool,
}

root struct CompactCallTypes {
    engine: u64 = 0,
    source: ModuleHandle = ModuleHandle {},
    work: i64 = 0,
    bytes: i64 = 0,
    entries: CompactCallType[>..<] = [],
}

fn compact_numeric(values: const wtype::ValType[:], p: i64, n: i64, r: i64, k: i64) -> bool {
    for v in values[p..p+n] { if v.kind == wtype::ValKind.Ref { return false; } }
    for v in values[r..r+k] { if v.kind == wtype::ValKind.Ref { return false; } }
    return true;
}

// The 64-bit reference charges capacity for every import, even though
// only function imports contribute entries to the function index space.
fn prepare_compact_call_types(eng: const Engine&, m: ModuleHandle, out: CompactCallTypes&,
        work_limit: i64 = COMPACT_WORK, byte_limit: i64 = COMPACT_BYTES) -> bool {
    out.entries.clear();
    out.engine = 0;
    out.source = ModuleHandle {};
    out.work = 0;
    out.bytes = 0;
    if !module_handle_valid(eng,m) { return false; }
    let me = eng.modules[m.index];
    let limit = min(work_limit,COMPACT_WORK);
    var work = me.imports_len+me.functions_len;
    let bytes = 40+32*work;
    if work > limit || bytes > min(byte_limit,COMPACT_BYTES) { return false; }
    for i in me.imports_len+me.functions_len {
        var index: u32 = 0;
        if i < me.imports_len {
            let imp = eng.pool.imports[me.imports_start+i];
            if imp.kind != wdec::ImportKindTag.Func && imp.kind != wdec::ImportKindTag.ExactFunc { continue; }
            index = imp.type_idx;
        } else {
            index = eng.pool.functions[me.functions_start+i-me.imports_len];
        }
        let ty = eng_subtype(eng,m.index,index);
        work += ty.len1+ty.len2;
        if work > limit { out.entries.clear(); return false; }
        let numeric = compact_numeric(eng.pool.val_types,ty.start1,ty.len1,ty.start2,ty.len2);
        out.entries.push(CompactCallType {index,canonical_id(eng,m.index,index),numeric});
    }
    out.engine = eng.engine_id;
    out.source = m;
    out.work = work;
    out.bytes = bytes;
    return true;
}

struct CompactTarget {
    function: FuncHandle = FuncHandle {},
    actual: CanonicalTypeId = CanonicalTypeId {0,0},
    params: i64 = 0,
    results: i64 = 0,
    host: bool = false,
}

// The caller checks the handle against the live Store before reading
// the record, including on an indirect cache hit.
fn compact_target(eng: const Engine&, s: const Store&, f: FuncHandle) -> CompactTarget {
    let fi = s.funcs[f.addr];
    if fi.is_host {
        let id = CanonicalTypeId {eng.engine_id,fi.host_canonical};
        return CompactTarget {f,id,fi.host_params_len,fi.host_results_len,true};
    }
    let ty = eng_subtype(eng,fi.mod_id,fi.type_idx);
    return CompactTarget {f,canonical_id(eng,fi.mod_id,fi.type_idx),ty.len1,ty.len2,false};
}

struct CompactBinding {
    target: CompactTarget = CompactTarget {},
    type_index: u32 = 0,
    expected: CanonicalTypeId = CanonicalTypeId {0,0},
}

root struct CompactBindings {
    instance: InstanceHandle = InstanceHandle {},
    engine: u64 = 0,
    source: ModuleHandle = ModuleHandle {},
    work: i64 = 0,
    retained_bytes: i64 = 0,
    entries: CompactBinding[>..<] = [],
}

// Run after linking. Expected and actual canonical IDs may differ for
// a valid imported subtype. Only numeric signatures get a binding.
fn prepare_compact_bindings(eng: const Engine&, s: const Store&, m: ModuleHandle, inst: InstanceHandle,
        out: CompactBindings&, work_limit: i64 = COMPACT_WORK, byte_limit: i64 = COMPACT_BYTES) -> bool {
    out.entries.clear();
    out.instance = InstanceHandle {};
    out.engine = 0;
    out.source = ModuleHandle {};
    out.work = 0;
    out.retained_bytes = 0;
    if eng.engine_id != s.engine_id || !instance_valid(s,inst) || s.instances[inst.index].mod_id != m.index { return false; }
    var types = CompactCallTypes {};
    let limit = min(work_limit,COMPACT_WORK);
    let bytes = min(byte_limit,COMPACT_BYTES);
    if !prepare_compact_call_types(eng,m,types,limit,bytes) { return false; }
    let count = s.instances[inst.index].funcs_len;
    var work = types.work+count+eng.modules[m.index].bodies_len;
    let retained = 72+88*count;
    if count != types.entries.len || work > limit || retained+types.bytes > bytes { return false; }
    for t,i in types.entries {
        let f = func_handle(s,store_inst_func(s,inst.index,i as u32));
        if !func_handle_valid(s,f) { out.entries.clear(); return false; }
        let target = compact_target(eng,s,f);
        work += target.params+target.results;
        if work > limit { out.entries.clear(); return false; }
        if !t.numeric { out.entries.push(CompactBinding {}); continue; }
        let fi = s.funcs[f.addr];
        let numeric = if fi.is_host {
            compact_numeric(s.host_val_types,fi.host_params_start,target.params,fi.host_results_start,target.results)
        } else {
            let ty = eng_subtype(eng,fi.mod_id,fi.type_idx);
            compact_numeric(eng.pool.val_types,ty.start1,target.params,ty.start2,target.results)
        };
        if !numeric { out.entries.clear(); return false; }
        out.entries.push(CompactBinding {target,t.index,t.expected});
    }
    out.instance = inst;
    out.engine = eng.engine_id;
    out.source = m;
    out.work = work;
    out.retained_bytes = retained;
    return true;
}

fn resolve_compact_binding(eng: const Engine&, s: const Store&, plan: const CompactBindings&,
        inst: InstanceHandle, index: u32) -> FuncHandle,i64,wtype::Error {
    let m = plan.source;
    if plan.engine != eng.engine_id || s.engine_id != eng.engine_id || !module_handle_valid(eng,m) ||
       inst != plan.instance || !instance_valid(s,inst) || s.instances[inst.index].mod_id != m.index ||
       plan.entries.len != s.instances[inst.index].funcs_len || plan.work < 0 || plan.work > COMPACT_WORK ||
       plan.retained_bytes != 72+88*plan.entries.len || plan.retained_bytes > COMPACT_BYTES {
        return FuncHandle {},0,wtype::err_trap(wtype::TrapCode.Other,"compact call binding identity");
    }
    if index >= plan.entries.len || plan.entries[index].target.function.store == 0 {
        return FuncHandle {},0,wtype::err_trap(wtype::TrapCode.Other,"missing compact call binding");
    }
    let binding = plan.entries[index];
    let f = binding.target.function;
    if f.addr != store_inst_func(s,inst.index,index) {
        return FuncHandle {},0,wtype::err_trap(wtype::TrapCode.Other,"compact call target identity");
    }
    if binding.type_index >= eng.modules[m.index].subtypes_len || canonical_id(eng,m.index,binding.type_index) != binding.expected {
        return FuncHandle {},0,wtype::err_trap(wtype::TrapCode.Other,"compact call expected signature identity");
    }
    if !func_handle_valid(s,f) {
        return FuncHandle {},0,wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle");
    }
    if compact_target(eng,s,f) != binding.target {
        return FuncHandle {},0,wtype::err_trap(wtype::TrapCode.Other,"compact call binding signature");
    }
    return f,binding.target.params,wtype::err_ok();
}
