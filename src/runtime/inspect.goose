namespace wrt;

import std;
import types.error;
import types.types;
import decode.module;
import decode.decoder;
import runtime.store;
import runtime.invoke;

// Visitors borrow names and signatures for the duration of the callback.
// Walk the validated declarations without linking imports or running start.
fn module_exports<Visit>(eng: const Engine&, m: ModuleHandle) -> wtype::Error {
    if !module_handle_valid(eng,m) {
        return wtype::err_new(wtype::ErrorKind.Host,"module belongs to another engine");
    }
    let entry = eng.modules[m.index];
    for ex in eng.pool.exports[entry.exports_start..entry.exports_start + entry.exports_len] {
        Visit(eng_mod_slice(eng,m.index,ex.name),ex.kind,ex.index);
    }
    return wtype::err_ok();
}

fn module_function_imports<Visit>(eng: const Engine&, m: ModuleHandle) -> wtype::Error {
    if !module_handle_valid(eng,m) {
        return wtype::err_new(wtype::ErrorKind.Host,"module belongs to another engine");
    }
    let entry = eng.modules[m.index];
    for imp in eng.pool.imports[entry.imports_start..entry.imports_start + entry.imports_len] {
        if imp.kind != wdec::ImportKindTag.Func && imp.kind != wdec::ImportKindTag.ExactFunc { continue; }
        let st = eng_subtype(eng,m.index,imp.type_idx);
        Visit(eng_mod_slice(eng,m.index,imp.module_span),eng_mod_slice(eng,m.index,imp.name_span),
            imp.type_idx,eng.pool.val_types[st.start1..st.start1 + st.len1],
            eng.pool.val_types[st.start2..st.start2 + st.len2]);
    }
    return wtype::err_ok();
}

fn module_branch_hints(eng: const Engine&, m: ModuleHandle, out: wdec::BranchHints&) -> wtype::Error {
    if !module_handle_valid(eng,m) {
        return wtype::err_new(wtype::ErrorKind.Host,"module belongs to another engine");
    }
    let e = eng.modules[m.index];
    let offsets = if e.hint_offsets_start < 0 { eng.pool.insn_offsets[..] }
        else { eng.hint_offsets[e.hint_offsets_start..e.hint_offsets_start + e.insns_len] };
    wdec::inspect_branch_hints_in(eng.pool,eng.pool.bytes[e.bytes_start..e.bytes_start + e.bytes_len],
        eng.pool.customs[e.customs_start..e.customs_start + e.customs_len],
        eng.pool.bodies[e.bodies_start..e.bodies_start + e.bodies_len],e.imported_funcs,offsets,e.insns_start,out);
    return wtype::err_ok();
}

fn store_instance_function(s: const Store&, inst: i64, index: u32) -> FuncHandle,wtype::Error {
    if inst < 0 || inst >= s.instances.len {
        return FuncHandle {},wtype::err_new(wtype::ErrorKind.Host,"invalid instance");
    }
    if index >= s.instances[inst].funcs_len {
        return FuncHandle {},wtype::err_new(wtype::ErrorKind.Host,"function index out of bounds");
    }
    return func_handle(s,store_inst_func(s,inst,index)),wtype::err_ok();
}

// A snapshot of one external. Func and Tag use the parameter and result
// vectors. The minimum of a memory or table is its current live size.
root struct ExternalType {
    kind: wtype::ExternalKind = wtype::ExternalKind.Func,
    params: wtype::ValType[>..] = [],
    results: wtype::ValType[>..] = [],
    memory: wtype::MemoryType = wtype::MemoryType {},
    table: wtype::TableType = wtype::TableType {},
    global_type: wtype::GlobalType = wtype::GlobalType {},
}

fn copy_signature(out: ExternalType&, values: const wtype::ValType[:], st: wtype::SubTypeRec) {
    out.params.append(values[st.start1..st.start1 + st.len1]);
    out.results.append(values[st.start2..st.start2 + st.len2]);
}

fn store_external_type(eng: const Engine&, s: const Store&, h: HostHandle, out: ExternalType&) -> wtype::Error {
    if eng.engine_id != s.engine_id || !external_valid(s,h) {
        return wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle");
    }
    out.params.clear();
    out.results.clear();
    out.kind = h.kind;
    if h.kind == wtype::ExternalKind.Func && h.addr < s.funcs.len {
        let f = s.funcs[h.addr];
        if f.is_host {
            out.params.append(s.host_val_types[f.host_params_start..f.host_params_start + f.host_params_len]);
            out.results.append(s.host_val_types[f.host_results_start..f.host_results_start + f.host_results_len]);
        } else {
            copy_signature(out,eng.pool.val_types,eng_subtype(eng,f.mod_id,f.type_idx));
        }
    } else if h.kind == wtype::ExternalKind.Tag && h.addr < s.tags.len {
        let tag = s.tags[h.addr];
        if tag.mod_id < 0 { copy_signature(out,s.host_val_types,tag.host_signature); }
        else { copy_signature(out,eng.pool.val_types,eng_subtype(eng,tag.mod_id,tag.type_idx)); }
    } else if h.kind == wtype::ExternalKind.Memory && h.addr < s.mems.len {
        out.memory = s.mems[h.addr].ty;
        out.memory.limits.min = mem_byte_length(s,h.addr) >> out.memory.page_size_log2;
    } else if h.kind == wtype::ExternalKind.Table && h.addr < s.tables.len {
        out.table = s.tables[h.addr].ty;
        out.table.limits.min = s.tables[h.addr].cur_len;
    } else if h.kind == wtype::ExternalKind.Global && h.addr < s.globals.len {
        out.global_type = s.globals[h.addr].ty;
    } else {
        return wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle");
    }
    return wtype::err_ok();
}

fn store_instance_exports<Visit>(s: const Store&, inst: i64) -> wtype::Error {
    if inst < 0 || inst >= s.instances.len {
        return wtype::err_new(wtype::ErrorKind.Host,"invalid instance");
    }
    let entry = s.instances[inst];
    for ex in s.inst_exports[entry.exports_start..entry.exports_start + entry.exports_len] {
        Visit(s.name_bytes[ex.name_start..ex.name_start + ex.name_len],handle(s,ex.val.kind,ex.val.addr));
    }
    return wtype::err_ok();
}

fn module_source_bytes(eng: const Engine&, m: ModuleHandle) -> i64,wtype::Error {
    if !module_handle_valid(eng,m) {
        return 0,wtype::err_new(wtype::ErrorKind.Host,"module belongs to another engine");
    }
    return eng.modules[m.index].bytes_len,wtype::err_ok();
}

fn module_lowered_control_bytes(eng: const Engine&, m: ModuleHandle) -> i64,wtype::Error {
    if !module_handle_valid(eng,m) {
        return 0,wtype::err_new(wtype::ErrorKind.Host,"module belongs to another engine");
    }
    let me = eng.modules[m.index];
    var bytes: i64 = 0;
    for bi in me.bodies_start..me.bodies_start+me.bodies_len {
        if eng.fast_fns[bi].control_start >= 0 {
            bytes += eng.pool.bodies[bi].insns_len * 8;
        }
    }
    return bytes,wtype::err_ok();
}

fn module_function_plan_bytes(eng: const Engine&, m: ModuleHandle) -> i64,wtype::Error {
    if !module_handle_valid(eng,m) {
        return 0,wtype::err_new(wtype::ErrorKind.Host,"module belongs to another engine");
    }
    // The validated stack and nesting bounds remain even if preparation
    // of optional label and layout information was declined.
    let me = eng.modules[m.index];
    let extra = if me.plan_index < 0 { 0 } else { eng.plans[me.plan_index].retained_bytes };
    return me.bodies_len * 16 + extra,wtype::err_ok();
}
