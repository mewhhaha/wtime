namespace wrt;

import std;
import binary;
import types.error;
import types.features;
import types.types;
import decode.module;
import decode.decoder;
import validate.subtype;
import validate.validator;

import runtime.engine;
import runtime.perf;
import runtime.diagnostics;
import runtime.view_io;
import runtime.canonical;

fn eng_mod_slice(eng: const Engine&, mod_id: i64, sp: wtype::Span) -> const u8[:] {
    let base = eng.modules[mod_id].bytes_start;
    eng.pool.bytes[base + sp.start..base + sp.end]
}

// The pool and per-body metadata use the same indices in both compile paths.
fn register_body(eng: Engine&, body: wdec::FunctionBodyRec) {
    var register_candidate = false;
    // A loop or ordinary call ends the side-effect-free entry path.
    var has_entry_tail = false;
    for ip in body.insns_start..body.insns_start+body.insns_len {
        let op = eng.pool.insns[ip].opcode;
        if op == 0x0E || op == 0xfc0a { register_candidate = true; }
        if op == 0x03 || op == 0x10 || op == 0x11 { register_candidate = true; break; }
        if op == 0x12 || op == 0x15 { has_entry_tail = true; }
    }
    var i32_locals = body.locals_len > 0;
    for i in body.locals_len {
        if eng.pool.local_types[body.locals_start+i].kind != wtype::ValKind.I32 { i32_locals = false; break; }
    }
    eng.fast_fns.push(FastFunction { i32_locals: i32_locals, register_candidate: register_candidate, has_entry_tail: has_entry_tail, .. });
}

fn frame_body(eng: const Engine&, s: const Store&, frame: CallFrame) -> i64 {
    return eng.modules[frame.mod_id].bodies_start + s.funcs[frame.func_addr].local_idx;
}

// Only the first structured control lookup pays for this body's map. Keep
// arena offsets so compiling more modules cannot invalidate a saved label.
fn ensure_controls(eng: Engine&, bi: i64) {
    if eng.fast_fns[bi].control_start >= 0 { return; }
    let body = eng.pool.bodies[bi];
    let base = eng.controls.len;
    eng.controls.resize(base+body.insns_len,ControlEntry {});
    var open: i64[>..<] = [];
    for off in 0..body.insns_len {
        let op = eng.pool.insns[body.insns_start+off].opcode;
        if op == 0x02 || op == 0x03 || op == 0x04 || op == 0x1F {
            open.push(off);
        } else if op == 0x05 {
            eng.controls[base+open[open.len-1]].other = off as u32;
        } else if op == 0x0B && open.len > 0 {
            let top = base+open.pop();
            eng.controls[top].end = off as u32;
        }
    }
    eng.fast_fns[bi].control_start = base;
}

fn control_end(eng: const Engine&, bi: i64, ip: i64) -> i64 {
    let first = eng.pool.bodies[bi].insns_start;
    let off = eng.controls[eng.fast_fns[bi].control_start+(ip-first)].end;
    return first+off;
}

fn control_else(eng: const Engine&, bi: i64, ip: i64) -> i64 {
    let first = eng.pool.bodies[bi].insns_start;
    let off = eng.controls[eng.fast_fns[bi].control_start+(ip-first)].other;
    return if off == 0xffffffff { -1 } else { first+off };
}

fn module_entry(m: const wdec::Module&) -> ModuleEntry {
    ModuleEntry {
        bytes_len: m.bytes.len,
        subtypes_len: m.subtypes.len,
        val_types_len: m.val_types.len,
        fields_len: m.fields.len,
        imports_len: m.imports.len,
        functions_len: m.functions.len,
        tables_len: m.tables.len,
        memories_len: m.memories.len,
        globals_len: m.globals.len,
        customs_len: m.customs.len,
        exports_len: m.exports.len,
        has_start: m.has_start,
        start_func: m.start_func,
        elements_len: m.elements.len,
        elem_exprs_len: m.elem_exprs.len,
        data_len: m.data.len,
        bodies_len: m.bodies.len,
        tags_len: m.tags.len,
        insns_len: m.insns.len,
        imported_funcs: m.imported_funcs,
        imported_tables: m.imported_tables,
        imported_memories: m.imported_memories,
        imported_globals: m.imported_globals,
        imported_tags: m.imported_tags,
        ..
    }
}

// Single-module tools own a fresh engine for one invocation. Decode directly
// into its pool so neither the bytes nor decoded instructions need copying.
// On failure the caller discards the engine with its partially filled pool.
fn engine_compile_single(eng: Engine&, raw: const u8[:], codegen: bool = false, fuel: bool = false) -> i64, wtype::Error {
    let mid, err, _ = engine_compile_single_stage(eng, raw, codegen, fuel);
    return mid, err;
}

// Hosts distinguish invalid input from an error while interning the types
// of an already valid module. Preserve that distinction without parsing text.
enum CompileStage { Decode, Validate, Intern, Ready }

fn engine_compile_single_stage(eng: Engine&, raw: const u8[:], codegen: bool, fuel: bool,
                               native_boxes: bool = false) -> i64, wtype::Error, CompileStage {
    let ed = wdec::decode_module(raw, eng.config.features, eng.config.limits, eng.pool);
    if !wtype::err_is_ok(ed) { return -1, ed, CompileStage.Decode; }
    return validate_single(eng,codegen,fuel,native_boxes);
}

// Complete a freshly decoded module. Failed codegen validation never
// publishes partial bounds, so an interpreter can retry on the same input.
fn validate_single(eng: Engine&, codegen: bool, fuel: bool, native_boxes: bool) -> i64, wtype::Error, CompileStage {
    let ev = if codegen { wval::validate_for_codegen(eng.pool,eng.config.features,eng.config.limits,fuel,native_boxes) }
        else { wval::validate_for_runtime(eng.pool, eng.config.features, eng.config.limits) };
    if !wtype::err_is_ok(ev) { return -1, ev, CompileStage.Validate; }
    let ec = intern_module_types(eng, eng.pool);
    if !wtype::err_is_ok(ec) { return -1, ec, CompileStage.Intern; }
    for bi in eng.pool.bodies.len {
        register_body(eng,eng.pool.bodies[bi]);
    }
    eng.modules.push(module_entry(eng.pool));
    return 0, wtype::err_ok(), CompileStage.Ready;
}

fn engine_compile_module(eng: Engine&, raw: const u8[:]) -> ModuleHandle, wtype::Error {
    if eng.module_pool_id == 0 {
        return ModuleHandle {}, wtype::err_new(wtype::ErrorKind.Host,"uninitialized engine");
    }
    let index,err = engine_compile_index(eng,raw);
    if !wtype::err_is_ok(err) { return ModuleHandle {},err; }
    return ModuleHandle { eng.module_pool_id,index },err;
}

fn module_handle_valid(eng: const Engine&, m: ModuleHandle) -> bool {
    m.pool != 0 && m.index >= 0 && m.index < eng.modules.len &&
        (m.pool == eng.module_pool_id || (m.pool == eng.borrowed_module.pool && m.index == eng.borrowed_module.index))
}

// Only engine-local structures such as component plans and script bindings
// store bare indices. Embedders use engine_compile_module.
fn engine_compile_index(eng: Engine&, raw: const u8[:]) -> i64, wtype::Error {
    var m = wdec::Module {};
    let e_dec = wdec::decode_module(raw, eng.config.features, eng.config.limits, m);
    if !wtype::err_is_ok(e_dec) { return -1, e_dec; }
    let e_val = wval::validate_for_runtime(m, eng.config.features, eng.config.limits);
    if !wtype::err_is_ok(e_val) { return -1, e_val; }

    let ec = intern_module_types(eng, m);
    if !wtype::err_is_ok(ec) { return -1, ec; }
    let mod_id = eng.modules.len;
    let b_base = eng.pool.bytes.len;
    let st_base = eng.pool.subtypes.len;
    let vt_base = eng.pool.val_types.len;
    let fld_base = eng.pool.fields.len;
    let imp_base = eng.pool.imports.len;
    let fn_base = eng.pool.functions.len;
    let tb_base = eng.pool.tables.len;
    let mem_base = eng.pool.memories.len;
    let gl_base = eng.pool.globals.len;
    let custom_base = eng.pool.customs.len;
    let exp_base = eng.pool.exports.len;
    let el_base = eng.pool.elements.len;
    let ee_base = eng.pool.elem_exprs.len;
    let da_base = eng.pool.data.len;
    let bo_base = eng.pool.bodies.len;
    let tg_base = eng.pool.tags.len;
    let in_base = eng.pool.insns.len;
    let u32_base = eng.pool.u32_pool.len;
    let cat_base = eng.pool.catches.len;
    let res_base = eng.pool.resume_handlers.len;
    let loc_base = eng.pool.local_types.len;

    eng.pool.bytes.append(m.bytes);
    let group_base = eng.pool.type_groups.len as u32;
    for st in m.subtypes {
        var r = st;
        r.group_idx += group_base;
        if r.comp_kind == wtype::CompositeKind.Func {
            r.start1 += vt_base;
            r.start2 += vt_base;
        } else if r.comp_kind == wtype::CompositeKind.Struct || r.comp_kind == wtype::CompositeKind.Array {
            r.start1 += fld_base;
        }
        eng.pool.subtypes.push(r);
    }
    for tg in m.type_groups {
        var group = tg;
        group.start += st_base;
        eng.pool.type_groups.push(group);
    }
    eng.pool.val_types.append(m.val_types);
    eng.pool.fields.append(m.fields);
    eng.pool.imports.append(m.imports);
    eng.pool.functions.append(m.functions);
    for tb in m.tables {
        var r = tb;
        r.init.start += in_base;
        eng.pool.tables.push(r);
    }
    eng.pool.memories.append(m.memories);
    for gl in m.globals {
        var r = gl;
        r.init.start += in_base;
        eng.pool.globals.push(r);
    }
    eng.pool.customs.append(m.customs);
    eng.pool.exports.append(m.exports);
    for el in m.elements {
        var r = el;
        r.offset_expr.start += in_base;
        r.items_start += ee_base;
        eng.pool.elements.push(r);
    }
    for ee in m.elem_exprs {
        eng.pool.elem_exprs.push(wdec::ExprSpan { start: ee.start + in_base, len: ee.len });
    }
    for d in m.data {
        var r = d;
        r.offset_expr.start += in_base;
        eng.pool.data.push(r);
    }
    for b in m.bodies {
        var r = b;
        r.locals_start += loc_base;
        r.insns_start += in_base;
        eng.pool.bodies.push(r);
    }
    eng.pool.tags.append(m.tags);
    for ins in m.insns {
        var r = ins;
        if r.imm_kind == wdec::IMM_BR_TABLE { wdec::set_pool_start(r, wdec::pool_start(r) + u32_base); }
        else if r.imm_kind == wdec::IMM_TYPES { wdec::set_pool_start(r, wdec::pool_start(r) + vt_base); }
        else if r.imm_kind == wdec::IMM_TRY_TABLE { wdec::set_pool_start(r, wdec::pool_start(r) + cat_base); }
        else if r.imm_kind == wdec::IMM_RESUME { wdec::set_pool_start(r, wdec::pool_start(r) + res_base); }
        eng.pool.insns.push(r);
    }
    eng.pool.u32_pool.append(m.u32_pool);
    eng.pool.catches.append(m.catches);
    eng.pool.resume_handlers.append(m.resume_handlers);
    eng.pool.local_types.append(m.local_types);

    for bi in bo_base..eng.pool.bodies.len {
        register_body(eng,eng.pool.bodies[bi]);
    }

    var entry = module_entry(m);
    entry.bytes_start = b_base;
    entry.subtypes_start = st_base;
    entry.val_types_start = vt_base;
    entry.fields_start = fld_base;
    entry.imports_start = imp_base;
    entry.functions_start = fn_base;
    entry.tables_start = tb_base;
    entry.memories_start = mem_base;
    entry.globals_start = gl_base;
    entry.customs_start = custom_base;
    entry.exports_start = exp_base;
    entry.elements_start = el_base;
    entry.elem_exprs_start = ee_base;
    entry.data_start = da_base;
    entry.bodies_start = bo_base;
    entry.tags_start = tg_base;
    entry.insns_start = in_base;
    entry.u32_pool_start = u32_base;
    entry.catches_start = cat_base;
    entry.resume_start = res_base;
    entry.locals_start = loc_base;
    // Keep source offsets for lazy inspection only where they are needed.
    for section in m.customs {
        if wdec::mod_slice(m,section.name) == "metadata.code.branch_hint" {
            entry.hint_offsets_start = eng.hint_offsets.len;
            eng.hint_offsets.append(m.insn_offsets);
            break;
        }
    }
    eng.modules.push(entry);
    return mod_id, wtype::err_ok();
}

// ---- Runtime Store structures ----

struct ExternVal {
    kind: wtype::ExternalKind = wtype::ExternalKind.Func,
    addr: u32 = 0,
}

let HOST_NONE: u32 = 0;
let HOST_SPECTEST: u32 = 1;
let HOST_WASI: u32 = 2;
let HOST_GOOSE: u32 = 3;
let HOST_COMPONENT: u32 = 4;
let HOST_INTERRUPT: u32 = 5;
let HOST_NATIVE: u32 = 6;

struct InstantiationCheckpoint {
    exposed: bool = false,
    link_revision: u64 = 0,
    funcs: i64 = 0,
    mems: i64 = 0,
    tables: i64 = 0,
    globals: i64 = 0,
    tags: i64 = 0,
    instances: i64 = 0,
    exceptions: u64 = 0,
    elems: i64 = 0,
    elem_vals: i64 = 0,
    datas: i64 = 0,
    exports: i64 = 0,
    names: i64 = 0,
    addresses: i64 = 0,
    slots: i64 = 0,
    chunks: i64 = 0,
    end_funcs: i64 = 0,
    end_mems: i64 = 0,
    end_tables: i64 = 0,
    end_globals: i64 = 0,
    end_tags: i64 = 0,
}

// Keep only the indices needed for lazy name resolution. The callback
// that receives a nested error may outlive the faulting instance.
struct TrapFrame {
    mod_id: i64 = 0,
    inst_id: i64 = 0,
    local_idx: i64 = 0,
    token: u64 = 0,
}

struct FuncInst {
    generation: u64 = 1,
    is_host: bool = false,
    mod_id: i64 = 0,
    inst_id: i64 = 0,
    local_idx: i64 = 0,
    type_idx: u32 = 0,       // module-local type idx (for guest)
    host_canonical: u32 = 0,
    host_kind: u32 = 0,
    host_id: u32 = 0,
    host_params_start: i64 = 0,
    host_params_len: i64 = 0,
    host_results_start: i64 = 0,
    host_results_len: i64 = 0,
}

struct SparsePage {
    addr: u32,
    index: u64,
    start: i64,
}

struct MemInst {
    generation: u64 = 1,
    concurrent: bool = false,
    // Atomic loads, stores and RMW promote the access rules of a private
    // memory without changing its declared type or making it exportable
    // as shared memory. The Store serializes private instructions.
    atomic_private: bool = false,
    view_base: i64 = 0,
    ty: wtype::MemoryType = wtype::MemoryType {},
    cur_pages: u64 = 0,
    byte_len: u64 = 0,
    is_flat0: bool = false,
}

struct TableInst {
    generation: u64 = 1,
    mod_id: i64 = -1,
    // A live table's type reports its current length as the minimum.
    // The module keeps the original declaration.
    ty: wtype::TableType = wtype::TableType {},
    slots_start: i64 = 0,
    slots_end: i64 = 0, // Exclusive end of reserved storage.
}

struct GlobalInst {
    generation: u64 = 1,
    mod_id: i64 = -1,
    ty: wtype::GlobalType = wtype::GlobalType {},
    val: wtype::Value = wtype::Value {},
}

struct TagInst {
    generation: u64 = 1,
    mod_id: i64 = -1,
    type_idx: u32 = 0,
    host_signature: wtype::SubTypeRec = wtype::SubTypeRec {},
}

struct DataInst {
    mod_id: i64 = 0,
    span: wtype::Span = wtype::Span {},
    dropped: bool = false,
}

struct ElemInst {
    ref_type: wtype::RefType = wtype::RefType {},
    start: i64 = 0,
    len: i64 = 0,
    dropped: bool = false,
}

struct InstExport {
    name_start: i64 = 0,
    name_len: i64 = 0,
    val: ExternVal = ExternVal {},
}

struct InstanceRec {
    generation: u64 = 1,
    mod_id: i64 = 0,
    funcs_start: i64 = 0,
    funcs_len: i64 = 0,
    tables_start: i64 = 0,
    tables_len: i64 = 0,
    mems_start: i64 = 0,
    mems_len: i64 = 0,
    globals_start: i64 = 0,
    globals_len: i64 = 0,
    tags_start: i64 = 0,
    tags_len: i64 = 0,
    datas_start: i64 = 0,
    datas_len: i64 = 0,
    elems_start: i64 = 0,
    elems_len: i64 = 0,
    exports_start: i64 = 0,
    exports_len: i64 = 0,
}

struct AtomicWaiter {
    parked_start: i64 = 0,
    parked_len: i64 = 0,
    blocked: bool = false,
    memory: u32 = 0,
    address: u64 = 0,
    deadline: i64 = -1,
    result: u32 = 0,
}

struct LinkEntry {
    scope: i64 = 0,
    mod_start: i64 = 0,
    mod_len: i64 = 0,
    name_start: i64 = 0,
    name_len: i64 = 0,
    val: ExternVal = ExternVal {},
}

// Weak references use the same two reachability conditions as an
// ephemeron, but have no value edge. Slot generations invalidate copies
// of a handle on removal, even when the owner and target are still live.
struct WeakHandle {
    store: u64 = 0,
    slot: u32 = 0,
    generation: u64 = 0,
}

struct WeakEntry {
    generation: u64 = 1,
    owner: wtype::RefVal = wtype::RefVal {},
    key: wtype::RefVal = wtype::RefVal {},
    value: wtype::RefVal = wtype::RefVal {},
    weak: bool = false,
    live: bool = false,
}

struct GcObjRec {
    // Nonzero for byte arrays. fields_start indexes byte_pages instead
    // of gc_vals. Guest arrays use BYTE_GUEST and host handles are even.
    byte_handle: u32 = 0,
    // Set only for guest arrays whose declared elements cannot hold references.
    numeric_array: bool = false,
    weak_table: bool = false,
    continuation: bool = false,
    is_array: bool = false,
    mod_id: i64 = 0,
    type_idx: u32 = 0,
    fields_start: i64 = 0,
    fields_len: i64 = 0,
    has_desc: bool = false,
    desc_ref: wtype::RefVal = wtype::RefVal {},
    gen: u64 = 1,
    alive: bool = true,
}

struct ExternalObject {
    identity: u32 = 0,
    generation: u64 = 1,
    alive: bool = true,
    owned: bool = false,
    resource: u64 = 0,
}

struct ReleasedExternal {
    identity: u32,
    resource: u64,
}

struct RootToken {
    store: u64 = 0,
    id: u64 = 0,
}

struct RootEntry {
    id: u64,
    value: wtype::Value,
    registrations: i64 = 1,
    object_only: bool = false,
}

struct ExnRec {
    serial: u64 = 0,
    gen: u64 = 1,
    alive: bool = true,
    tag_addr: u32 = 0,
    vals_start: i64 = 0,
    vals_len: i64 = 0,
}

// Logical vector capacities for the 64-bit default Rust embedding ABI.
// A host invocation owns its stacks even when nested inside another call.
struct CaptureCaps {
    frames: i64 = 1,
    operands: i64 = 0,
    prompts: i64 = 0,
}

struct ContRec {
    header_bytes: i64 = 208,
    segment_bytes: i64 = 0,
    bound_capacity: i64 = 0,
    synthetic: bool = false,
    param_owner: i64 = -1,
    param_start: i64 = 0,
    param_len: i64 = 0,
    canonical: u32 = 0,
    gc_slot: u32 = 0,
    gen: u64 = 1,
    alive: bool = true,
    func_addr: u32 = 0,
    mod_id: i64 = 0,
    type_idx: u32 = 0,
    used: bool = false,
    suspended: bool = false,
    // Saved frame / bound arguments
    bound_start: i64 = 0,
    bound_len: i64 = 0,
    saved_frames_start: i64 = 0,
    saved_frames_len: i64 = 0,
    saved_labels_start: i64 = 0,
    saved_labels_len: i64 = 0,
    saved_stack_start: i64 = 0,
    saved_stack_len: i64 = 0,
    saved_locals_start: i64 = 0,
    saved_locals_len: i64 = 0,
    fuel_active: bool = false,
    fuel_remaining: u64 = 0,
}

struct CallFrame {
    fast_return: i64 = -1, // restored caller awaiting results at a register return PC
    label_capacity: i64 = 0,
    paused_caps: CaptureCaps = CaptureCaps {},
    func_addr: u32 = 0,
    mod_id: i64 = 0,
    inst_id: i64 = 0,
    ip: i64 = 0,
    entry_ip: i64 = 0,
    end_ip: i64 = 0,
    locals_base: i64 = 0,
    locals_count: i64 = 0,
    stack_base: i64 = 0,
    labels_base: i64 = 0,
    arity: i64 = 0,
    is_cont_root: bool = false,
    cont_idx: u32 = 0,
    resume_ins_ip: i64 = 0,
}

struct LabelFrame {
    opcode: u16 = 0,
    stack_height: i64 = 0,
    arity: i64 = 0,
    target_ip: i64 = 0,      // loop start or block end
    open_ip: i64 = -1,        // block signature and try_table handlers
}

// Host handles keep identical numeric slots in different stores distinct.
// The guest interpreter uses the local address after checking the handle.
struct HostHandle {
    store: u64 = 0,
    kind: wtype::ExternalKind = wtype::ExternalKind.Func,
    addr: u32 = 0,
    generation: u64 = 0,
}

fn external_generation(s: const Store&, kind: wtype::ExternalKind, addr: u32) -> u64 {
    match kind {
        Func => { if addr < s.funcs.len { return s.funcs[addr].generation; } },
        Memory => { if addr < s.mems.len { return s.mems[addr].generation; } },
        Table => { if addr < s.tables.len { return s.tables[addr].generation; } },
        Global => { if addr < s.globals.len { return s.globals[addr].generation; } },
        Tag => { if addr < s.tags.len { return s.tags[addr].generation; } },
    }
    return 0;
}

fn handle(s: const Store&, kind: wtype::ExternalKind, addr: u32) -> HostHandle {
    HostHandle { s.store_id,kind,addr,external_generation(s,kind,addr) }
}

fn external_valid(s: const Store&, h: HostHandle) -> bool {
    h.store == s.store_id && h.generation != 0 && h.generation == external_generation(s,h.kind,h.addr)
}

fn handle_valid(s: const Store&, h: HostHandle, kind: wtype::ExternalKind, len: i64) -> bool {
    h.kind == kind && h.addr < len && external_valid(s,h)
}

// Both host reflection and the collector check references before
// accessing arena slots, including values converted to externref.
fn external_valid(s: const Store&, r: wtype::RefVal) -> bool {
    r.kind == wtype::RefKind.Extern && r.owner == s.store_id && r.idx < s.externs.len
        && s.externs[r.idx].alive && r.gen == s.externs[r.idx].generation
}

fn gc_ref(r: wtype::RefVal) -> bool {
    r.kind == wtype::RefKind.Struct || r.kind == wtype::RefKind.Array
}

fn gc_check(s: const Store&, r: wtype::RefVal) -> wtype::Error {
    if r.owner != s.store_id { return wtype::err_new(wtype::ErrorKind.Host, "foreign GC reference"); }
    if !gc_ref(r) || r.idx >= s.gc_objs.len { return wtype::err_new(wtype::ErrorKind.Host, "invalid GC reference"); }
    let obj = s.gc_objs[r.idx];
    if obj.continuation || !obj.alive || obj.gen != r.gen || obj.is_array != (r.kind == wtype::RefKind.Array) {
        return wtype::err_new(wtype::ErrorKind.Host, "stale GC reference");
    }
    return wtype::err_ok();
}

fn exception_valid(s: const Store&, r: wtype::RefVal) -> bool {
    r.kind == wtype::RefKind.Exn && r.owner == s.store_id && r.idx < s.exns.len && s.exns[r.idx].alive && s.exns[r.idx].gen == r.gen
}

fn continuation_valid(s: const Store&, r: wtype::RefVal) -> bool {
    r.kind == wtype::RefKind.Cont && r.owner == s.store_id && r.idx < s.conts.len
        && s.conts[r.idx].alive && r.gen == s.conts[r.idx].gen
}

fn validate_reference(s: const Store&, r: wtype::RefVal) -> wtype::Error {
    if gc_ref(r) { return gc_check(s, r); }
    // Continuations have GC identity even after resume. Their handles
    // index the continuation registry, not the struct/array arena.
    if r.kind == wtype::RefKind.Cont {
        if r.owner != s.store_id { return wtype::err_new(wtype::ErrorKind.Host, "foreign GC reference"); }
        if r.idx >= s.conts.len { return wtype::err_new(wtype::ErrorKind.Host, "invalid GC reference"); }
        if !continuation_valid(s,r) { return wtype::err_new(wtype::ErrorKind.Host, "stale GC reference"); }
        return wtype::err_ok();
    }
    if (r.kind == wtype::RefKind.Extern && !external_valid(s, r))
        || (r.kind == wtype::RefKind.Exn && !exception_valid(s, r))
        || (r.kind == wtype::RefKind.Func && (r.owner != s.store_id || r.idx >= s.funcs.len || r.gen != s.funcs[r.idx].generation)) {
        return wtype::err_new(wtype::ErrorKind.Host, "foreign or stale handle");
    }
    return wtype::err_ok();
}

// Invocation and exception creation validate every supplied handle before
// checking the signature. A wrong arity must not hide a stale reference.
fn validate_value(s: const Store&, v: wtype::Value) -> wtype::Error {
    if v.kind == wtype::ValKind.Ref { return validate_reference(s,v.ref_val); }
    return wtype::err_ok();
}

fn validate_values(s: const Store&, values: const wtype::Value[:]) -> wtype::Error {
    for v in values {
        if v.kind != wtype::ValKind.Ref { continue; }
        let valid = validate_reference(s,v.ref_val);
        if !wtype::err_is_ok(valid) { return valid; }
    }
    return wtype::err_ok();
}

enum OutcomeKind {
    Returned,
    Exception,
    Suspended,
    Paused,
    Error,
}

struct RunOutcome {
    kind: OutcomeKind = OutcomeKind.Returned,
    results_start: i64 = 0,
    results_len: i64 = 0,
    exception: wtype::RefVal = wtype::RefVal {},
    tag: HostHandle = HostHandle {},
    continuation: wtype::RefVal = wtype::RefVal {},
    err: wtype::Error = wtype::Error {},
}

let MEM_CHUNK_SHIFT: u32 = 16;
let MEM_CHUNK_SIZE: i64 = 65536;

struct ExecutionLimits {
    // Optional stable native interrupt word supplied by an embedding
    // using Engine epochs independently of the CLI wall clock.
    interrupt_word: u64 = 0,
    has_fuel: bool = false,
    fuel: u64 = 0,
    timeout_ns: i64 = -1,
}

root struct Store {
    // The Store owns these reservations until the end of its key lease. Guest
    // pointers must never outlive their protection key, even on errors.
    private_key: i64 = 0,
    key_thread: i64 = 0,
    keyed_worker: bool = false,
    // Linux x64 and ARM64 opt-in. Run each native segment in a joined task
    // sharing Store mappings but owning its fault handlers.
    native_signal_recovery: bool = false,
    keyed_bases: i64[>..<] = [],
    keyed_scope: bool = false,
    keyed_paused: bool = false,
    keyed_stack: i64 = 0,
    keyed_frames: i64 = 0,
    keyed_locals: i64 = 0,
    keyed_labels: i64 = 0,

    // Allocate one stable slot on first use. Read-only Store APIs can
    // update the event sink without acquiring write access to guest state.
    counter_storage: CounterSnapshot[>..] = [],
    perf: CounterSnapshot&? = null,
    opcode_words: u64[>..] = [],
    store_id: u64 = 0,
    features: wtype::FeatureSet = wtype::FeatureSet {},
    engine_id: u64 = 0,
    limits: wtype::ResourceLimits = wtype::ResourceLimits {},

    // Advance on rollback. Surviving slots retain their own generation.
    slot_generation: u64 = 1,
    funcs: FuncInst[>..] = [],
    host_val_types: wtype::ValType[>..] = [],
    mems: MemInst[>..] = [],
    // Sparse pages are packed in allocation order. Only the last page
    // of a memory can be short. Bucket zero is empty, others hold id+1.
    fast_mem0: u32[>..] = [],
    mem0_pages: i64[>..] = [],
    mem_chunks: u8[>..] = [],
    mem_pages: SparsePage[>..<] = [],
    mem_buckets: i64[>..<] = [],
    total_mem_bytes: u64 = 0,
    max_declared_memory_bytes: i64 = -1,
    has_concurrent_memory: bool = false,

    tables: TableInst[>..] = [],
    table_slots: wtype::RefVal[>..] = [],
    total_table_elems: u64 = 0,

    globals: GlobalInst[>..] = [],
    tags: TagInst[>..] = [],
    datas: DataInst[>..] = [],
    elems: ElemInst[>..] = [],
    elem_vals: wtype::RefVal[>..] = [],

    instances: InstanceRec[>..] = [],
    inst_u32s: u32[>..] = [],
    inst_exports: InstExport[>..] = [],
    name_bytes: u8[>..] = [],

    // Cooperative workers have private link scopes and operand stacks.
    // Memory addresses stay stable when a shared export crosses scopes.
    scope: i64 = 0,
    quantum: i64 = 0,
    // At a quantum boundary ask the embedding whether to interrupt,
    // instead of handing the stacks to the cooperative scheduler.
    poll_interrupt: bool = false,
    pause_after_host: bool = false,
    waiters: AtomicWaiter[>..] = [],
    parked_values: wtype::Value[>..] = [],
    link_revision: u64 = 0,
    links: LinkEntry[>..] = [],
    link_bytes: u8[>..] = [],

    // GC & Exceptions & Continuations
    gc_objs: GcObjRec[>..] = [],
    gc_vals: wtype::Value[>..] = [],
    gc_free: u32[>..] = [],
    weak_entries: WeakEntry[>..] = [],
    weak_free: u32[>..] = [],
    gc_order: u32[>..] = [],
    gc_bytes: i64 = 0,
    gc_trigger: i64 = 0, // zero leaves collection under embedder control
    gc_promoted: i64 = 0,
    gc_major_count: u64 = 0,
    gc_minor_count: u64 = 0,
    byte_pages: i64[>..] = [],
    byte_data: u8[>..] = [],
    byte_free: i64[>..] = [],
    byte_old: u32[>..] = [],
    byte_old_free: u32[>..] = [],
    byte_young: u32[>..] = [],
    host_nursery_limit: i64 = 0,
    host_nursery_used: i64 = 0,
    root_serial: u64 = 0,
    roots: RootEntry[>..] = [],
    published: wtype::Value[>..] = [],
    active_roots: wtype::Value[>..] = [],
    externs: ExternalObject[>..] = [],
    extern_free: u32[>..] = [],
    extern_live: i64 = 0,
    released_externs: ReleasedExternal[>..] = [],
    exn_serial: u64 = 0,
    exns: ExnRec[>..] = [],
    exn_order: u32[>..] = [],
    exn_free: u32[>..] = [],
    exn_vals: wtype::Value[>..] = [],
    conts: ContRec[>..] = [],
    retained_continuation_bytes: i64 = 0,
    cont_free: u32[>..] = [],
    cont_vals: wtype::Value[>..] = [],
    cont_frames: CallFrame[>..] = [],
    cont_labels: LabelFrame[>..] = [],

    cursor_request: CursorRequest = CursorRequest {},
    snapshot: DiagnosticHeader = DiagnosticHeader {},
    snapshot_frames: DiagnosticFrame[>..] = [],
    snapshot_locals: DiagnosticValue[>..] = [],
    snapshot_labels: DiagnosticLabel[>..] = [],
    snapshot_operands: DiagnosticValue[>..] = [],
    snapshot_prompt_depths: PromptDepth[>..] = [],
    snapshot_memory_lengths: u64[>..] = [],
    snapshot_memory_prefixes: u8[>..] = [],
    snapshot_globals: DiagnosticValue[>..] = [],
    snapshot_table_prefixes: DiagnosticValue[>..] = [],
    snapshot_table_prefix_lengths: i64[>..] = [],
    snapshot_ready: bool = false,
    roundtrips: u64 = 0,
    active_root_groups: i64 = 0,

    // Execution stacks
    stack: wtype::Value[>..<] = [],
    locals: wtype::Value[>..<] = [],
    frames: CallFrame[>..<] = [],
    labels: LabelFrame[>..<] = [],
    trap_funcs: TrapFrame[>..] = [],
    callback_traps: TrapFrame[>..] = [],
    last_results: wtype::Value[>..] = [],

    // Fast register-bytecode execution stacks
    fast_regs: u64[>..] = [],
    fast_ret_ip: i64[>..] = [],
    fast_ret_fp: i64[>..] = [],
    fast_ret_dst: i64[>..] = [],

    cancelled: bool = false,
    memory_worker: bool = false,
    // Optional borrowed stop word for a scoped native worker group.
    group_interrupt: i64 = 0,
    // Optional one-shot cancellation at a committed bulk operation boundary.
    bulk_cancel_after: u64 = 0,

    budget: ExecutionLimits = ExecutionLimits {},
    async_fuel_interval: u64 = 0,
    budget_active: bool = false,
    epoch_deadline: i64 = -1,
    native_epoch: i64 = 0,
    native_epoch_node: u64 = 0,

    // Per-invocation source instruction fuel
    fuel_active: bool = false,
    fuel_remaining: u64 = 0,

    // Host I/O / WASI / Goose state
    wasi_memory: i64 = -1,
    wasi_env: u8[>..] = [],
    wasi_env_starts: i64[>..] = [],
    wasi_stdin: u8[>..] = [],
    wasi_stdin_pos: i64 = 0,
    wasi_inherit_stdin: bool = true,
    wasi_clock_origin: u64 = 0,
    wasi_virtual_clock: bool = false,
    wasi_realtime: u64 = 0,
    wasi_monotonic: u64 = 0,
    wasi_resolution: u64 = 1000,
    wasi_auto_step: u64 = 0,
    wasi_seeded: bool = false,
    wasi_seed: u64 = 0,
    // These are instance data even when multiple Stores share one linker.
    wasi_insecure_state: u64 = 0,
    wasi_p3_seeded: bool = false,
    wasi_p3_seed_pair: u64[2] = [0; 2],
    wasi_p3_insecure: u64 = 0,
    wasi_has_seed_pair: bool = false,
    wasi_seed_pair: u64[2] = [0; 2],
    wasi_exited: bool = false,
    wasi_exit_code: i32 = 0,
    host_args_bytes: u8[>..] = [],
    host_args_starts: i64[>..] = [],
    host_args_lens: i64[>..] = [],
    host_preopen_bytes: u8[>..] = [],
    host_preopen_starts: i64[>..] = [],
    host_preopen_lens: i64[>..] = [],
    host_stdout: u8[>..] = [],
    host_stderr: u8[>..] = [],
    host_capture_stdio: bool = false,
    // Per-stream overrides for embedders using host_capture_stdio.
    // 0 captures, 1 discards and 2 inherits the process descriptor.
    wasi_stdout_mode: u64 = 0,
    wasi_stderr_mode: u64 = 0,
    wasi_stdout_limit: i64 = -1,
    wasi_stderr_limit: i64 = -1,
    // Goose host runtime buffers
    goose_scratch: u8[>..] = [],
    goose_mem_idx: u32 = 0,
    goose_has_mem: bool = false,
    goose_inst_id: i64 = 0,
}

fn record_trap_frame(s: Store&, fi: FuncInst) {
    s.trap_funcs.push(TrapFrame {mod_id: fi.mod_id,inst_id: fi.inst_id,local_idx: fi.local_idx,..});
}

fn performance_counters(s: const Store&) -> CounterSnapshot {
    let c = s.perf;
    if c { return c; }
    return CounterSnapshot {};
}

// The first reset opts this Store into source-level event collection.
// Subsequent resets start a fresh measurement without changing guest state.
fn reset_performance_counters(s: Store&) {
    if s.counter_storage.len == 0 { s.counter_storage.push(CounterSnapshot {}); }
    else { s.counter_storage[0] = CounterSnapshot {}; }
    s.perf .= &s.counter_storage[0];
}

fn disable_performance_counters(s: Store&) {
    s.perf .= null;
    s.opcode_words.clear();
}

// Coverage observes dispatched instructions in this Store, including traps
// and worker invocations. Keep it separate from resets of the event totals.
fn clear_opcode_coverage(s: Store&) {
    if s.perf == null { reset_performance_counters(s); }
    s.opcode_words.clear();
    s.opcode_words.resize(1024, 0);
}

fn record_opcode(s: Store&, op: u16) {
    if s.opcode_words.len > 0 {
        s.opcode_words[op >> 6] |= (1 as u64) << ((op & 63) as u32);
    }
}

fn opcode_coverage(s: const Store&, out: u16[>..]&) {
    opcode_keys(s.opcode_words, out);
}

fn opcode_keys(words: const u64[:], out: u16[>..]&) {
    out.clear();
    for i in words.len {
        let bits = words[i];
        if bits == 0 { continue; }
        for j in 64 {
            if (bits & ((1 as u64) << (j as u32))) != 0 { out.push((i*64+j) as u16); }
        }
    }
}

fn store_init(s: Store&, eng: const Engine&) {
    disable_performance_counters(s);
    s.budget = ExecutionLimits {};
    s.budget_active = false;
    s.epoch_deadline = -1;
    s.store_id = next_runtime_id;
    next_runtime_id += 1;
    s.engine_id = eng.engine_id;
    s.features = eng.config.features;
    s.limits = eng.config.limits;
    s.max_declared_memory_bytes = if eng.pool_limits.enabled { eng.pool_limits.max_memory_size } else { -1 };
    s.fuel_active = s.limits.has_fuel;
    s.fuel_remaining = s.limits.fuel;
}

// ---- Paged Memory Map helpers ----

fn mem_map_hash(k: u64) -> u64 {
    var x = k ^ (k >> 33);
    x *= 0xFF51AFD7ED558CCD;
    x ^= x >> 33;
    x *= 0xC4CEB9FE1A85EC53;
    return x ^ (x >> 33);
}

fn mem_bucket(s: const Store&, addr: u32, index: u64) -> i64 {
    let mask = s.mem_buckets.len - 1;
    var b = (mem_map_hash(((addr as u64) << 32) ^ index) as i64) & mask;
    while s.mem_buckets[b] != 0 {
        let page = s.mem_pages[s.mem_buckets[b]-1];
        if page.addr == addr && page.index == index { break; }
        b = (b+1) & mask;
    }
    return b;
}

fn rebuild_mem_map(s: Store&, capacity: i64) {
    s.mem_buckets.clear();
    s.mem_buckets.resize(capacity,0);
    for page,i in s.mem_pages {
        let b = mem_bucket(s,page.addr,page.index);
        s.mem_buckets[b] = i+1;
    }
}

fn mem_page_end(s: const Store&, id: i64) -> i64 {
    if id+1 < s.mem_pages.len { return s.mem_pages[id+1].start; }
    return s.mem_chunks.len;
}

fn mem0_page_set(s: Store&, index: u64, off: i64) {
    if index >= 65536 { return; }
    let idx = index as i64;
    if idx >= s.mem0_pages.len { s.mem0_pages.resize(idx + 1, -1); }
    s.mem0_pages[idx] = off;
}

fn mem_find_chunk(s: const Store&, addr: u32, index: u64) -> i64 {
    if addr == 0 && index < 65536 {
        let idx = index as i64;
        return if idx < s.mem0_pages.len { s.mem0_pages[idx] } else { -1 };
    }
    if s.mem_pages.len == 0 { return -1; }
    let id = s.mem_buckets[mem_bucket(s,addr,index)]-1;
    if id < 0 { return -1; }
    return s.mem_pages[id].start;
}

fn mem_ensure_chunk(s: Store&, addr: u32, index: u64) -> i64 {
    if (s.mem_pages.len+1)*3 >= s.mem_buckets.len*2 {
        rebuild_mem_map(s,max(64,s.mem_buckets.len*2));
    }
    let b = mem_bucket(s,addr,index);
    let id = s.mem_buckets[b]-1;
    if id >= 0 { return s.mem_pages[id].start; }
    let off = s.mem_chunks.len;
    let left = s.mems[addr].byte_len - (index << MEM_CHUNK_SHIFT);
    s.mem_chunks.resize(off + (min(left,MEM_CHUNK_SIZE as u64) as i64),0);
    s.mem_pages.push(SparsePage {addr,index,off});
    s.mem_buckets[b] = s.mem_pages.len;
    if addr == 0 { mem0_page_set(s, index, off); }
    return off;
}

// A custom one-byte page size can expose a few more bytes at a time.
// Double the storage for a written tail up to 64 KiB, leaving unwritten
// pages sparse. Offsets can move, but the hash table uses stable page IDs.
fn extend_sparse_tail(s: Store&, addr: u32, length: u64) {
    let old = s.mems[addr].byte_len;
    if old == length || (old & 65535) == 0 || s.mem_pages.len == 0 { return; }
    let index = old >> MEM_CHUNK_SHIFT;
    let id = s.mem_buckets[mem_bucket(s,addr,index)]-1;
    if id < 0 { return; }
    let end = mem_page_end(s,id);
    let cap = end - s.mem_pages[id].start;
    let need = min(length - (index << MEM_CHUNK_SHIFT),MEM_CHUNK_SIZE as u64) as i64;
    if need <= cap { return; }
    let extra = min(MEM_CHUNK_SIZE,max(need,cap*2)) - cap;
    let size = s.mem_chunks.len;
    s.mem_chunks.resize(size+extra,0);
    if end < size {
        s.mem_chunks[end+extra..].move_from(s.mem_chunks[end..size]);
        for j in end..end+extra { s.mem_chunks[j] = 0; }
        for j in id+1..s.mem_pages.len {
            s.mem_pages[j].start += extra;
            if s.mem_pages[j].addr == 0 { mem0_page_set(s, s.mem_pages[j].index, s.mem_pages[j].start); }
        }
    }
}

// The mapping header is authoritative while other Stores are active.
// Keep the local accounting snapshot separate from the published length.
fn mem_byte_length(s: const Store&, addr: u32) -> u64 {
    let mem = s.mems[addr];
    if mem.concurrent { return view_io(9,mem.view_base,0,0) as u64; }
    return mem.byte_len;
}

fn sync_view_length(s: Store&, addr: u32) -> bool {
    let mem = s.mems[addr];
    let length = mem_byte_length(s,addr);
    if length < mem.byte_len || length > s.limits.max_memory_bytes
        || length-mem.byte_len > s.limits.max_store_memory_bytes-s.total_mem_bytes { return false; }
    s.total_mem_bytes += length-mem.byte_len;
    // Publish the snapshot to every alias in this Store so subsequent
    // growth via any of them charges the same backing exactly once.
    for i in s.mems.len {
        if s.mems[i].view_base == mem.view_base {
            s.mems[i].byte_len = length;
            s.mems[i].cur_pages = length >> mem.ty.page_size_log2;
        }
    }
    return true;
}

fn sync_memory_usage(s: Store&) -> bool {
    if !s.has_concurrent_memory { return true; }
    for i in s.mems.len {
        if s.mems[i].concurrent && s.mems[i].byte_len != mem_byte_length(s,i as u32)
            && !sync_view_length(s,i as u32) { return false; }
    }
    return true;
}

fn grow_shared_view(s: Store&, addr: u32, delta: u64) -> u64,bool {
    loop {
        if !sync_memory_usage(s) { return 0,false; }
        let mem = s.mems[addr];
        let shift = mem.ty.page_size_log2;
        if delta > mem.ty.limits.max-mem.cur_pages || delta > ((4294967296-mem.byte_len) >> shift)
            || mem.cur_pages > s.limits.max_memory_pages
            || delta > s.limits.max_memory_pages-mem.cur_pages { return 0,false; }
        let add = delta << shift;
        let length = mem.byte_len+add;
        if length > s.limits.max_memory_bytes || add > s.limits.max_store_memory_bytes-s.total_mem_bytes { return 0,false; }
        let seen = view_io(11,mem.view_base,mem.byte_len as i64,length as i64);
        if seen < 0 { return 0,false; }
        if (seen as u64) != mem.byte_len { continue; }
        let _ = sync_view_length(s,addr);
        return mem.cur_pages,true;
    }
}

fn mem_check_range(s: const Store&, mem_addr: u32, ea: u64, size: u64) -> bool {
    let blen = mem_byte_length(s,mem_addr);
    if ea > blen { return false; }
    return size <= blen - ea;
}

fn mem_effective_addr(base: u64, offset: u64, is_mem64: bool) -> u64, bool {
    let b = if is_mem64 { base } else { base & 0xFFFFFFFF };
    let sum = b + offset;
    if sum < b { return 0, false; }
    return sum, true;
}

fn synchronized_access(mem: MemInst) -> bool {
    mem.ty.shared || mem.atomic_private
}

// Private notify uses ordinary memory bounds. All other admitted atomic
// operations use shared-memory access rules, even on private storage.
fn check_atomic_range(s: Store&, mem_addr: u32, ea: u64, ok: bool, width: u64, sub: u32) -> wtype::Error {
    let shared = s.mems[mem_addr].ty.shared;
    if (sub == 1 || sub == 2) && !shared {
        return wtype::err_trap(wtype::TrapCode.Other, "atomic wait needs shared memory");
    }
    if sub >= 0x10 && !shared && !s.mems[mem_addr].atomic_private {
        let mt = s.mems[mem_addr].ty;
        let maximum = if mt.limits.has_max { mt.limits.max } else { s.limits.max_memory_pages };
        if maximum > ((0xffffffffffffffff as u64) >> mt.page_size_log2) {
            return wtype::err_new(wtype::ErrorKind.ResourceLimit,"memory maximum");
        }
        if s.mems[mem_addr].byte_len > SHARED_DIRECTORY_BYTES {
            return wtype::err_new(wtype::ErrorKind.ResourceLimit,"shared memory allocation failed");
        }
        s.mems[mem_addr].atomic_private = true;
    }
    if !ok { return wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "address overflow"); }
    let private_notify = sub == 0 && !shared;
    if (ea & (width - 1)) != 0 {
        if private_notify { return wtype::err_trap(wtype::TrapCode.UnalignedAtomic, "unaligned atomic"); }
        return wtype::err_trap(wtype::TrapCode.UnalignedAtomic, "unaligned atomic memory access");
    }
    if !mem_check_range(s, mem_addr, ea, width) {
        if private_notify { return wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "out of bounds"); }
        if ea + width < ea { return wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "memory address overflow"); }
        return wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "out of bounds shared memory access");
    }
    return wtype::err_ok();
}

fn mem_read_u8(s: const Store&, mem_addr: u32, ea: u64) -> u8 {
    if s.mems[mem_addr].view_base != 0 {
        return view_io(3,s.mems[mem_addr].view_base,ea as i64,0) as! u8;
    }
    if mem_addr == 0 && s.mems[0].is_flat0 {
        let w = s.fast_mem0[(ea >> 2) as i64];
        return ((w >> (((ea & 3) * 8) as u32)) & 0xFF) as! u8;
    }
    let cidx = ea >> MEM_CHUNK_SHIFT;
    let coff = (ea & 0xFFFF) as i64;
    let base = mem_find_chunk(s, mem_addr, cidx);
    if base < 0 { return 0; }
    return s.mem_chunks[base + coff];
}

fn mem_write_u8(s: Store&, mem_addr: u32, ea: u64, val: u8) {
    if s.mems[mem_addr].view_base != 0 {
        let _ = view_io(4,s.mems[mem_addr].view_base,ea as i64,val);
        return;
    }
    if mem_addr == 0 && s.mems[0].is_flat0 {
        let wi = (ea >> 2) as i64;
        let sh = ((ea & 3) * 8) as u32;
        let mask = ~((0xFF as u32) << sh);
        s.fast_mem0[wi] = (s.fast_mem0[wi] & mask) | ((val as u32) << sh);
        return;
    }
    let cidx = ea >> MEM_CHUNK_SHIFT;
    let coff = (ea & 0xFFFF) as i64;
    let existing = mem_find_chunk(s, mem_addr, cidx);
    if existing < 0 {
        if val == 0 { return; }
        let base = mem_ensure_chunk(s, mem_addr, cidx);
        s.mem_chunks[base + coff] = val;
        return;
    }
    s.mem_chunks[existing + coff] = val;
}

fn mem_load_u8(s: const Store&, mem_addr: u32, ea: u64) -> u8, wtype::Error {
    if !mem_check_range(s, mem_addr, ea, 1) {
        return 0, wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "out of bounds");
    }
    return mem_read_u8(s, mem_addr, ea), wtype::err_ok();
}

fn mem_load_u16(s: const Store&, mem_addr: u32, ea: u64) -> u16, wtype::Error {
    if !mem_check_range(s, mem_addr, ea, 2) {
        return 0, wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "out of bounds");
    }
    let b0: u16 = mem_read_u8(s, mem_addr, ea);
    let b1: u16 = mem_read_u8(s, mem_addr, ea + 1);
    return b0 | (b1 << 8), wtype::err_ok();
}

inline fn write_slice_u32(data: u8[:], at: i64, v: u32) {
    let b = data[at..];
    assert(b.len >= 4);
    b[0] = v as! u8;
    b[1] = (v >> 8) as! u8;
    b[2] = (v >> 16) as! u8;
    b[3] = (v >> 24) as! u8;
}

inline fn write_slice_u64(data: u8[:], at: i64, v: u64) {
    let b = data[at..];
    assert(b.len >= 8);
    b[0] = v as! u8;
    b[1] = (v >> 8) as! u8;
    b[2] = (v >> 16) as! u8;
    b[3] = (v >> 24) as! u8;
    b[4] = (v >> 32) as! u8;
    b[5] = (v >> 40) as! u8;
    b[6] = (v >> 48) as! u8;
    b[7] = (v >> 56) as! u8;
}

fn write_chunk_u32(s: Store&, p: i64, v: u32) {
    write_slice_u32(s.mem_chunks, p, v);
}

fn mem_load_u32(s: const Store&, mem_addr: u32, ea: u64) -> u32, wtype::Error {
    let v,ok = mem_try_load_u32(s,mem_addr,ea);
    if !ok { return 0,mem_bounds_error(); }
    return v,wtype::err_ok();
}

// A checked word access can fail only on its range check. Keep the
// diagnostic off the register interpreter's successful path.
fn mem_bounds_error() -> wtype::Error {
    return wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "out of bounds");
}

fn mem_try_load_u32(s: const Store&, mem_addr: u32, ea: u64) -> u32, bool {
    if !mem_check_range(s, mem_addr, ea, 4) {
        return 0, false;
    }
    if mem_addr == 0 && s.mems[0].is_flat0 {
        let wi = (ea >> 2) as i64;
        let rem = (ea & 3) as u32;
        if rem == 0 {
            return s.fast_mem0[wi], true;
        }
        let sh = rem * 8;
        let lo = s.fast_mem0[wi] >> sh;
        let hi = s.fast_mem0[wi + 1] << (32 - sh);
        return lo | hi, true;
    }
    let cidx = ea >> MEM_CHUNK_SHIFT;
    let coff = (ea & 0xFFFF) as i64;
    if coff <= 65532 && s.mems[mem_addr].view_base == 0 {
        let base = mem_find_chunk(s, mem_addr, cidx);
        if base < 0 { return 0, true; }
        let p = base + coff;
        return binary::u32le(s.mem_chunks,p), true;
    }
    var v: u32 = 0;
    for i in 4 {
        v |= (mem_read_u8(s, mem_addr, ea + (i as u64)) as u32) << ((i * 8) as u32);
    }
    return v, true;
}

fn mem_load_u64(s: const Store&, mem_addr: u32, ea: u64) -> u64, wtype::Error {
    if !mem_check_range(s, mem_addr, ea, 8) {
        return 0, wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "out of bounds");
    }
    if mem_addr == 0 && s.mems[0].is_flat0 && (ea & 3) == 0 {
        let wi = (ea >> 2) as i64;
        return (s.fast_mem0[wi] as u64) | ((s.fast_mem0[wi + 1] as u64) << 32), wtype::err_ok();
    }
    if !s.mems[mem_addr].is_flat0 && s.mems[mem_addr].view_base == 0 && (ea & 65535) <= 65528 {
        let base = mem_find_chunk(s,mem_addr,ea >> MEM_CHUNK_SHIFT);
        if base < 0 { return 0,wtype::err_ok(); }
        return binary::u64le(s.mem_chunks,base+((ea & 65535) as i64)),wtype::err_ok();
    }
    let lo, e1 = mem_load_u32(s, mem_addr, ea);
    if !wtype::err_is_ok(e1) { return 0, e1; }
    let hi, e2 = mem_load_u32(s, mem_addr, ea + 4);
    if !wtype::err_is_ok(e2) { return 0, e2; }
    return (lo as u64) | ((hi as u64) << 32), wtype::err_ok();
}

fn mem_store_u8(s: Store&, mem_addr: u32, ea: u64, v: u8) -> wtype::Error {
    if !mem_check_range(s, mem_addr, ea, 1) {
        return wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "out of bounds");
    }
    mem_write_u8(s, mem_addr, ea, v);
    return wtype::err_ok();
}

fn mem_store_u16(s: Store&, mem_addr: u32, ea: u64, v: u16) -> wtype::Error {
    if !mem_check_range(s, mem_addr, ea, 2) {
        return wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "out of bounds");
    }
    mem_write_u8(s, mem_addr, ea, v as! u8);
    mem_write_u8(s, mem_addr, ea + 1, (v >> 8) as! u8);
    return wtype::err_ok();
}

fn mem_store_u32(s: Store&, mem_addr: u32, ea: u64, v: u32) -> wtype::Error {
    if !mem_try_store_u32(s,mem_addr,ea,v) { return mem_bounds_error(); }
    return wtype::err_ok();
}

fn mem_try_store_u32(s: Store&, mem_addr: u32, ea: u64, v: u32) -> bool {
    if !mem_check_range(s, mem_addr, ea, 4) {
        return false;
    }
    if mem_addr == 0 && s.mems[0].is_flat0 {
        let wi = (ea >> 2) as i64;
        let rem = (ea & 3) as u32;
        if rem == 0 {
            s.fast_mem0[wi] = v;
            return true;
        }
        let sh = rem * 8;
        let inv = 32 - sh;
        let lo_mask = ((1 as u32) << sh) - 1;
        s.fast_mem0[wi] = (s.fast_mem0[wi] & lo_mask) | (v << sh);
        s.fast_mem0[wi + 1] = (s.fast_mem0[wi + 1] & ~lo_mask) | (v >> inv);
        return true;
    }
    let cidx = ea >> MEM_CHUNK_SHIFT;
    let coff = (ea & 0xFFFF) as i64;
    if coff <= 65532 && s.mems[mem_addr].view_base == 0 {
        let base = if v == 0 { mem_find_chunk(s,mem_addr,cidx) } else { mem_ensure_chunk(s,mem_addr,cidx) };
        if base < 0 { return true; }
        let p = base + coff;
        write_chunk_u32(s,p,v);
        return true;
    }
    for i in 4 {
        mem_write_u8(s, mem_addr, ea + (i as u64), (v >> ((i * 8) as u32)) as! u8);
    }
    return true;
}

fn mem_store_u64(s: Store&, mem_addr: u32, ea: u64, v: u64) -> wtype::Error {
    if !mem_check_range(s, mem_addr, ea, 8) {
        return wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "out of bounds");
    }
    if mem_addr == 0 && s.mems[0].is_flat0 && (ea & 3) == 0 {
        let wi = (ea >> 2) as i64;
        s.fast_mem0[wi] = v as! u32;
        s.fast_mem0[wi + 1] = (v >> 32) as! u32;
        return wtype::err_ok();
    }
    if !s.mems[mem_addr].is_flat0 && s.mems[mem_addr].view_base == 0 && (ea & 65535) <= 65528 {
        let idx = ea >> MEM_CHUNK_SHIFT;
        let base = if v == 0 { mem_find_chunk(s,mem_addr,idx) } else { mem_ensure_chunk(s,mem_addr,idx) };
        if base < 0 { return wtype::err_ok(); }
        let p = base+((ea & 65535) as i64);
        write_slice_u64(s.mem_chunks, p, v);
        return wtype::err_ok();
    }
    let e1 = mem_store_u32(s, mem_addr, ea, v as! u32);
    if !wtype::err_is_ok(e1) { return e1; }
    return mem_store_u32(s, mem_addr, ea + 4, (v >> 32) as! u32);
}

fn append_sparse(s: const Store&, mem_addr: u32, ea: u64, len: u64, out: u8[>..]&) {
    var i: u64 = 0;
    // Resolve each sparse page once and leave holes unallocated.
    while i < len {
        let addr = ea+i;
        let base = mem_find_chunk(s,mem_addr,addr >> MEM_CHUNK_SHIFT);
        let off = (addr & 65535) as i64;
        let n = min(len-i,(MEM_CHUNK_SIZE-off) as u64) as i64;
        if base < 0 { out.resize(out.len+n,0); }
        else { out.append(s.mem_chunks[base+off..base+off+n]); }
        i += n as u64;
    }
}

fn mem_read_slice(s: const Store&, mem_addr: u32, ea: u64, len: u64, out: u8[>..]&) -> wtype::Error {
    if !mem_check_range(s, mem_addr, ea, len) {
        // The shared backend diagnoses read overflow separately. Host
        // writes use the common range check before entering that backend.
        if synchronized_access(s.mems[mem_addr]) {
            if len > (0xffffffffffffffff as u64) - ea {
                return wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "memory address overflow");
            }
            return wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "out of bounds shared memory access");
        }
        return wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "out of bounds");
    }
    var i: u64 = 0;
    let mem = s.mems[mem_addr];
    let private = !synchronized_access(mem) && mem.view_base == 0;
    if private && mem.is_flat0 && len >= 4 {
        // Keep the existing output prefix. Only the two edges need byte reads.
        while ((ea+i) & 3) != 0 {
            out.push(mem_read_u8(s,mem_addr,ea+i));
            i += 1;
        }
        let start = out.len;
        let size = ((len-i) & ~3) as i64;
        out.resize(start+size,0);
        let words = ((ea+i) >> 2) as i64;
        for j in (size >> 2) {
            let word = s.fast_mem0[words+j];
            let at = start+(j<<2);
            out[at] = word as! u8;
            out[at+1] = (word >> 8) as! u8;
            out[at+2] = (word >> 16) as! u8;
            out[at+3] = (word >> 24) as! u8;
        }
        i += size as u64;
    } else if private && !mem.is_flat0 {
        append_sparse(s,mem_addr,ea,len,out);
        return wtype::err_ok();
    }
    while i < len {
        out.push(mem_read_u8(s,mem_addr,ea+i));
        i += 1;
    }
    return wtype::err_ok();
}

// A zero write to an absent page must leave it unallocated. Check the
// source before growing mem_chunks, since the source may itself live there.
fn sparse_target(s: Store&, dest: u32, addr: u64, data: const u8[:]) -> i64 {
    let page = addr >> MEM_CHUNK_SHIFT;
    var base = mem_find_chunk(s,dest,page);
    if base < 0 {
        var i: i64 = 0;
        while i < data.len && data[i] == 0 { i += 1; }
        if i == data.len { return -1; }
        base = mem_ensure_chunk(s,dest,page);
    }
    return base + ((addr & 65535) as i64);
}

fn mem_write_slice(s: Store&, mem_addr: u32, ea: u64, data: const u8[:]) -> wtype::Error {
    if !mem_check_range(s,mem_addr,ea,data.len as u64) {
        return wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "out of bounds");
    }
    let mem = s.mems[mem_addr];
    let private = !synchronized_access(mem) && mem.view_base == 0;
    if private && !mem.is_flat0 {
        var at: i64 = 0;
        while at < data.len {
            let addr = ea + (at as u64);
            let n = min(data.len-at,MEM_CHUNK_SIZE-((addr & 65535) as i64));
            let to = sparse_target(s,mem_addr,addr,data[at..at+n]);
            if to >= 0 { s.mem_chunks[to..to+n].move_from(data[at..at+n]); }
            at += n;
        }
        return wtype::err_ok();
    }
    var i: i64 = 0;
    if private && data.len >= 4 {
        while ((ea+(i as u64)) & 3) != 0 {
            mem_write_u8(s,mem_addr,ea+(i as u64),data[i]);
            i += 1;
        }
        let start = ((ea+(i as u64)) >> 2) as i64;
        let n = (data.len-i)>>2;
        for j in n {
            // The pinned compiler keeps the generic reader call in this loop.
            let at = i+(j<<2);
            s.fast_mem0[start+j] = (data[at] as u32) | ((data[at+1] as u32)<<8)
                | ((data[at+2] as u32)<<16) | ((data[at+3] as u32)<<24);
        }
        i += n<<2;
    }
    while i < data.len {
        mem_write_u8(s,mem_addr,ea+(i as u64),data[i]);
        i += 1;
    }
    return wtype::err_ok();
}

let BULK_CHUNK: u64 = 65536;

fn bulk_committed(s: Store&, done: u64) {
    if s.bulk_cancel_after > 0 && done >= s.bulk_cancel_after {
        s.bulk_cancel_after = 0;
        store_cancel(s);
    }
}

// Double the initialized prefix with bulk moves for both bytes and words.
fn fill_span<T>(buf: T[:], value: T) {
    if buf.len == 0 { return; }
    buf[0] .= value;
    var n: i64 = 1;
    while n < buf.len {
        let width = min(n,buf.len-n);
        buf[n..n+width].move_from(buf[..width]);
        n += width;
    }
}

fn fill_sparse_span(s: Store&, dest: u32, addr: u64, byte: u8, n: i64) {
    let page = addr >> MEM_CHUNK_SHIFT;
    var base = mem_find_chunk(s,dest,page);
    if base < 0 {
        if byte == 0 { return; }
        base = mem_ensure_chunk(s,dest,page);
    }
    let at = base + ((addr & 65535) as i64);
    fill_span(s.mem_chunks[at..at+n],byte);
}

fn copy_bytes(s: Store&, dest: u32, dst: u64, source: u32, src: u64, n: u64) {
    for j in n {
        let i = if dst > src { n-j-1 } else { j };
        let byte = mem_read_u8(s,source,src+i);
        mem_write_u8(s,dest,dst+i,byte);
    }
}

// Both ranges have been checked. Align the destination, copying the two
// edges in memmove order so a short overlap cannot clobber unread bytes.
fn copy_flat(s: Store&, dst: u64, src: u64, count: u64) {
    let head = min(count,(4-(dst & 3)) & 3);
    let n = ((count-head) >> 2) as i64;
    let end = head + ((n as u64) << 2);
    if dst > src { copy_bytes(s,0,dst+end,0,src+end,count-end); }
    else { copy_bytes(s,0,dst,0,src,head); }

    let from = ((src+head) >> 2) as i64;
    let to = ((dst+head) >> 2) as i64;
    let shift = (((src+head) & 3)*8) as u32;
    let words: u32[:] = s.fast_mem0;
    if shift == 0 {
        words[to..to+n].move_from(words[from..from+n]);
    } else if dst > src {
        // An unaligned source word always spans two backing words.
        var i = n;
        while i > 0 {
            i -= 1;
            words[to+i] = (words[from+i] >> shift) | (words[from+i+1] << (32-shift));
        }
    } else {
        for i in n {
            words[to+i] = (words[from+i] >> shift) | (words[from+i+1] << (32-shift));
        }
    }

    if dst > src { copy_bytes(s,0,dst,0,src,head); }
    else { copy_bytes(s,0,dst+end,0,src+end,count-end); }
}

fn copy_private(s: Store&, dest: u32, dst: u64, source: u32, src: u64, count: u64) -> bool {
    if s.mems[dest].view_base != 0 || s.mems[source].view_base != 0 { return false; }
    if s.mems[dest].is_flat0 || s.mems[source].is_flat0 {
        if dest != source { return false; }
        if ((dst | src | count) & 3) != 0 {
            copy_flat(s,dst,src,count);
            return true;
        }
        let from = (src >> 2) as i64;
        let to = (dst >> 2) as i64;
        let n = (count >> 2) as i64;
        s.fast_mem0[to..to+n].move_from(s.fast_mem0[from..from+n]);
        return true;
    }

    // Split a cancellation chunk at both page boundaries. Keep the outer
    // copy direction across spans and let move_from handle overlap within one.
    var lo: u64 = 0;
    var hi = count;
    while lo < hi {
        var start = lo;
        var end = hi;
        if dst > src {
            let last = hi-1;
            let room = 1 + min((dst+last) & 65535,(src+last) & 65535);
            start = hi - min(hi-lo,room);
        } else {
            let room = 65536 - max((dst+lo) & 65535,(src+lo) & 65535);
            end = lo + min(hi-lo,room);
        }
        let n = (end-start) as i64;
        let base = mem_find_chunk(s,source,(src+start) >> MEM_CHUNK_SHIFT);
        if base < 0 {
            fill_sparse_span(s,dest,dst+start,0,n);
        } else {
            // Keep an offset, not a slice, across possible page allocation.
            let from = base + (((src+start) & 65535) as i64);
            let to = sparse_target(s,dest,dst+start,s.mem_chunks[from..from+n]);
            if to >= 0 { s.mem_chunks[to..to+n].move_from(s.mem_chunks[from..from+n]); }
        }
        if dst > src { hi = start; } else { lo = end; }
    }
    return true;
}

fn mem_copy(s: Store&, dest: u32, dst: u64, source: u32, src: u64, n: u64) -> wtype::Error {
    if !mem_check_range(s,dest,dst,n) || !mem_check_range(s,source,src,n) {
        return wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds,"out of bounds");
    }
    // Distinct handles can import the same backing memory. Copy from the
    // far end whenever dst > src, even across different index spaces.
    let shared = synchronized_access(s.mems[dest]) || synchronized_access(s.mems[source]);
    let mixed = s.mems[dest].is_flat0 != s.mems[source].is_flat0
        && s.mems[dest].view_base == 0 && s.mems[source].view_base == 0;
    var scratch: u8[>..] = [];
    var done: u64 = 0;
    while done < n {
        if store_is_cancelled(s) { return wtype::err_new(wtype::ErrorKind.ResourceLimit,"execution cancelled"); }
        let count = min(n - done,BULK_CHUNK);
        let start = if dst > src { n - done - count } else { done };
        let counters = s.perf;
        if counters {
            if shared { counter_add(counters.read_vec_operations,1); }
            else { counter_add(counters.bulk_slice_chunks,1); }
        }
        if shared || mixed {
            // Reuse one chunk across storage layouts. For shared memory the
            // entire chunk must be read before publishing any writes.
            scratch.clear();
            let read = mem_read_slice(s,source,src + start,count,scratch);
            if !wtype::err_is_ok(read) { return read; }
            let write = mem_write_slice(s,dest,dst + start,scratch);
            if !wtype::err_is_ok(write) { return write; }
        } else if !copy_private(s,dest,dst+start,source,src+start,count) {
            copy_bytes(s,dest,dst+start,source,src+start,count);
        }
        done += count;
        bulk_committed(s,done);
    }
    return wtype::err_ok();
}

fn mem_fill(s: Store&, dest: u32, dst: u64, byte: u8, n: u64) -> wtype::Error {
    if !mem_check_range(s,dest,dst,n) {
        return wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds,"out of bounds");
    }
    let mem = s.mems[dest];
    let private = !synchronized_access(mem);
    var done: u64 = 0;
    while done < n {
        if store_is_cancelled(s) { return wtype::err_new(wtype::ErrorKind.ResourceLimit,"execution cancelled"); }
        let counters = s.perf;
        if counters && private { counter_add(counters.bulk_slice_chunks,1); }
        let end = done + min(n-done,BULK_CHUNK);
        if private && mem.view_base == 0 && !mem.is_flat0 {
            while done < end {
                let addr = dst+done;
                let width = min(end-done,65536-(addr & 65535));
                fill_sparse_span(s,dest,addr,byte,width as i64);
                done += width;
            }
        } else if private && mem.view_base == 0 {
            // Only the unaligned edges need byte writes.
            while done < end && ((dst+done) & 3) != 0 {
                mem_write_u8(s,dest,dst+done,byte);
                done += 1;
            }
            let start = ((dst+done) >> 2) as i64;
            let words = ((end-done) >> 2) as i64;
            fill_span(s.fast_mem0[start..start+words],(byte as u32)*0x01010101);
            done += (words as u64)*4;
        }
        while done < end {
            mem_write_u8(s,dest,dst + done,byte);
            done += 1;
        }
        bulk_committed(s,done);
    }
    return wtype::err_ok();
}

// Rust's shared backing addresses 2^26 chunks of 64 KiB, independent
// of the guest's page size. A larger declared maximum is still legal.
let SHARED_DIRECTORY_BYTES: u64 = (1 as u64) << 42;

fn mem_alloc(s: Store&, mt: wtype::MemoryType, mapped: bool = false) -> u32, wtype::Error {
    if s.max_declared_memory_bytes != -1 {
        let problem = pool_memory_error(s.max_declared_memory_bytes,mt);
        if problem.len != 0 { return 0,wtype::err_new(wtype::ErrorKind.ResourceLimit,problem); }
    }
    let page_limit = (0xffffffffffffffff as u64) >> mt.page_size_log2;
    if mt.limits.min > page_limit {
        return 0, wtype::err_new(wtype::ErrorKind.ResourceLimit, "memory allocation overflow");
    }
    let byte_len = mt.limits.min << mt.page_size_log2;
    if mt.limits.min > s.limits.max_memory_pages || byte_len > s.limits.max_memory_bytes {
        return 0, wtype::err_new(wtype::ErrorKind.ResourceLimit, "memory limit");
    }
    if !sync_memory_usage(s) || s.total_mem_bytes > s.limits.max_store_memory_bytes
        || byte_len > s.limits.max_store_memory_bytes - s.total_mem_bytes {
        return 0, wtype::err_new(wtype::ErrorKind.ResourceLimit, "Store memory byte budget");
    }
    if mt.shared {
        if mt.limits.has_max && mt.limits.max > page_limit {
            return 0, wtype::err_new(wtype::ErrorKind.ResourceLimit, "shared memory maximum");
        }
        if byte_len > SHARED_DIRECTORY_BYTES {
            return 0, wtype::err_new(wtype::ErrorKind.ResourceLimit, "shared memory allocation failed");
        }
    }
    let addr = s.mems.len as u32;
    var flat0 = false;
    // Eager dense allocation is reserved for small memory32 modules; memory64
    // starts sparse (4 KiB demand chunks) to avoid zeroing unused 64 KiB pages.
    if !mapped && addr == 0 && mt.index_type == wtype::IndexType.I32 && byte_len <= 1048576 && (byte_len & 3) == 0 {
        flat0 = true;
        s.fast_mem0.resize((byte_len >> 2) as i64, 0);
    }
    s.mems.push(MemInst { generation: s.slot_generation, ty: mt, cur_pages: mt.limits.min, byte_len: byte_len, is_flat0: flat0, .. });
    s.total_mem_bytes += byte_len;
    return addr, wtype::err_ok();
}

fn mem_grow(s: Store&, mem_addr: u32, delta: u64) -> u64, bool {
    if s.mems[mem_addr].concurrent { return grow_shared_view(s,mem_addr,delta); }
    let mi = s.mems[mem_addr];
    let old_pages = mi.cur_pages;
    let new_pages = old_pages + delta;
    if new_pages < old_pages { return 0, false; }
    let max_addr = wtype::memory_addressable_pages(mi.ty);
    if new_pages > max_addr { return 0, false; }
    if mi.ty.limits.has_max && new_pages > mi.ty.limits.max { return 0, false; }
    if new_pages > s.limits.max_memory_pages { return 0, false; }
    let page_bytes: u64 = (1 as u64) << mi.ty.page_size_log2;
    if delta > 0 && page_bytes > (s.limits.max_memory_bytes - mi.byte_len) / delta { return 0, false; }
    let add_bytes = delta * page_bytes;
    let new_bytes = mi.byte_len + add_bytes;
    if new_bytes > s.limits.max_memory_bytes || (synchronized_access(mi) && new_bytes > SHARED_DIRECTORY_BYTES) { return 0, false; }
    if !sync_memory_usage(s) || s.total_mem_bytes > s.limits.max_store_memory_bytes
        || add_bytes > s.limits.max_store_memory_bytes - s.total_mem_bytes { return 0, false; }
    if mi.view_base != 0 && (new_bytes > 4294967296 || view_io(1,mi.view_base,new_bytes as i64,0) != 0) {
        return 0,false;
    }
    if !mi.is_flat0 && mi.view_base == 0 { extend_sparse_tail(s,mem_addr,new_bytes); }
    // A dense to sparse migration allocates using the new visible length.
    s.mems[mem_addr].byte_len = new_bytes;
    if mem_addr == 0 && mi.is_flat0 {
        if new_bytes <= 1048576 && (new_bytes & 3) == 0 {
            s.fast_mem0.resize((new_bytes >> 2) as i64, 0);
        } else {
            // Allocate each chunk once, on its first nonzero word.
            s.mems[0].is_flat0 = false;
            var base: i64 = -1;
            for wi in s.fast_mem0.len {
                let pos = (wi << 2) & (MEM_CHUNK_SIZE-1);
                if pos == 0 { base = -1; }
                let w = s.fast_mem0[wi];
                if w != 0 {
                    if base < 0 { base = mem_ensure_chunk(s,0,((wi as u64) << 2) >> MEM_CHUNK_SHIFT); }
                    write_chunk_u32(s,base+pos,w);
                }
            }
            s.fast_mem0.clear();
        }
    }
    s.mems[mem_addr].cur_pages = new_pages;
    s.total_mem_bytes += add_bytes;
    return old_pages, true;
}

// ---- Table helpers ----

fn table_alloc(s: Store&, tt: wtype::TableType, init_val: wtype::RefVal) -> u32, wtype::Error {
    if tt.limits.min > s.limits.max_table_elements || s.total_table_elems + tt.limits.min > s.limits.max_store_table_elements {
        return 0, wtype::err_new(wtype::ErrorKind.ResourceLimit, "table element limit exceeded");
    }
    let start = s.table_slots.len;
    let n = tt.limits.min as i64;
    s.table_slots.resize(start+n,init_val);
    let addr = s.tables.len as u32;
    s.tables.push(TableInst { generation: s.slot_generation, mod_id: -1, ty: tt, slots_start: start, slots_end: start+n });
    s.total_table_elems += tt.limits.min;
    return addr, wtype::err_ok();
}

// The caller checks both ranges before making any references visible.
fn table_init_range(s: Store&, addr: u32, dst: u64, from: i64, count: i64) {
    let to = s.tables[addr].slots_start + (dst as i64);
    s.table_slots[to..to+count].move_from(s.elem_vals[from..from+count]);
}

fn table_get(s: const Store&, tbl_addr: u32, idx: u64) -> wtype::RefVal, wtype::Error {
    let t = s.tables[tbl_addr];
    if idx >= t.ty.limits.min {
        return wtype::RefVal {}, wtype::err_trap(wtype::TrapCode.TableOutOfBounds, "table out of bounds");
    }
    return s.table_slots[t.slots_start + (idx as i64)], wtype::err_ok();
}

fn table_set(s: Store&, tbl_addr: u32, idx: u64, v: wtype::RefVal) -> wtype::Error {
    let t = s.tables[tbl_addr];
    if idx >= t.ty.limits.min {
        return wtype::err_trap(wtype::TrapCode.TableOutOfBounds, "table out of bounds");
    }
    s.table_slots[t.slots_start + (idx as i64)] = v;
    return wtype::err_ok();
}

fn table_grow(s: Store&, tbl_addr: u32, delta: u64, init_val: wtype::RefVal) -> u64, bool {
    let t = s.tables[tbl_addr];
    let old_len = t.ty.limits.min;
    let new_len = old_len + delta;
    if new_len < old_len { return 0, false; }
    if t.ty.index_type == wtype::IndexType.I32 && new_len > 0xFFFFFFFF { return 0, false; }
    if t.ty.limits.has_max && new_len > t.ty.limits.max { return 0, false; }
    if new_len > s.limits.max_table_elements || s.total_table_elems + delta > s.limits.max_store_table_elements {
        return 0, false;
    }
    if delta == 0 { return old_len, true; }
    let old_end = t.slots_start + (old_len as i64);
    let new_end = t.slots_start + (new_len as i64);
    let tail = s.table_slots.len;
    if new_end <= t.slots_end || t.slots_end == tail {
        if new_end > tail {
            s.table_slots.resize(new_end,init_val);
            s.tables[tbl_addr].slots_end = new_end;
        }
        // resize only initializes new storage. Previously reserved entries
        // must receive the initializer from this particular grow.
        if old_end < t.slots_end {
            fill_span(s.table_slots[old_end..min(new_end,t.slots_end)],init_val);
        }
    } else {
        // Alternating grows would otherwise relocate the entire table every time.
        // Reserve extra slots only on relocation, bounded by the table's limits.
        var limit = min(s.limits.max_table_elements,s.limits.max_store_table_elements-s.total_table_elems+old_len);
        if t.ty.limits.has_max { limit = min(limit,t.ty.limits.max); }
        let capacity = max(new_len,min(old_len*2,limit)) as i64;
        s.table_slots.resize(tail+capacity,wtype::RefVal {});
        let split = tail+(old_len as i64);
        s.table_slots[tail..split].move_from(s.table_slots[t.slots_start..old_end]);
        fill_span(s.table_slots[split..tail+(new_len as i64)],init_val);
        s.tables[tbl_addr].slots_start = tail;
        s.tables[tbl_addr].slots_end = tail+capacity;
    }
    s.tables[tbl_addr].ty.limits.min = new_len;
    s.total_table_elems += delta;
    return old_len, true;
}

// ---- Linker & Export helpers ----

// A batch sees one scope and stable link indices. During registration new
// names need no index updates because a module's export names are unique.
root struct LinkBatch {
    remaining: i64,
    scanned: i64 = 0,
    slots: u32[>..] = [],
}

fn link_bucket(group: const u8[:], name: const u8[:], mask: i64) -> i64 {
    (((hash(group) << 1) ^ hash(name)) & (mask as u64)) as i64
}

fn index_links(s: const Store&, slots: u32[>..]&) {
    var size: i64 = 128;
    while size < 2*s.links.len { size *= 2; }
    slots.resize(size,0);
    for link,i in s.links {
        if link.scope != s.scope { continue; }
        let group = s.link_bytes[link.mod_start..link.mod_start+link.mod_len];
        let name = s.link_bytes[link.name_start..link.name_start+link.name_len];
        var k = link_bucket(group,name,size-1);
        while slots[k] != 0 { k = (k+1) & (size-1); }
        slots[k] = (i+1) as u32;
    }
}

fn find_link(s: const Store&, mod_name: const u8[:], item_name: const u8[:],
    hint: i64 = -1, batch: LinkBatch&? = null) -> i64 {
    fn matches(i: i64) -> bool {
        let l = s.links[i];
        return l.scope == s.scope && s.link_bytes[l.mod_start..l.mod_start + l.mod_len] == mod_name
            && s.link_bytes[l.name_start..l.name_start + l.name_len] == item_name;
    }
    if batch { batch.remaining -= 1; }
    if hint >= 0 && hint < s.links.len && matches(hint) { return hint; }
    if batch {
        // Repeated hits near the front cost less than building an index.
        // Wait for two full scans' worth of work and at least seven more lookups.
        if batch.slots.len == 0 && s.links.len >= 64 && s.links.len <= 0xffffffff
            && batch.scanned >= 2*s.links.len && batch.remaining >= 7 {
            index_links(s,batch.slots);
        }
        if batch.slots.len > 0 {
            let mask = batch.slots.len-1;
            var k = link_bucket(mod_name,item_name,mask);
            while batch.slots[k] != 0 {
                let i = (batch.slots[k] as i64)-1;
                if matches(i) { return i; }
                k = (k+1) & mask;
            }
            return -1;
        }
    }
    for i in s.links.len {
        if matches(i) {
            if batch { batch.scanned += i+1; }
            return i;
        }
    }
    if batch { batch.scanned += s.links.len; }
    return -1;
}

fn store_define_link(s: Store&, mod_name: const u8[:], item_name: const u8[:], val: ExternVal,
    hint: i64 = -1, batch: LinkBatch&? = null) {
    let i = find_link(s, mod_name, item_name, hint, batch);
    if i < 0 {
        append_link(s, mod_name, item_name, val);
        return;
    }
    s.link_revision += 1;
    s.links[i].val = val;
}

fn append_link(s: Store&, mod_name: const u8[:], item_name: const u8[:], val: ExternVal) {
    s.link_revision += 1;
    let ms = s.link_bytes.len;
    s.link_bytes.append(mod_name);
    let ns = s.link_bytes.len;
    s.link_bytes.append(item_name);
    s.links.push(LinkEntry {
        scope: s.scope,
        mod_start: ms,
        mod_len: mod_name.len,
        name_start: ns,
        name_len: item_name.len,
        val: val,
    });
}

fn store_lookup_link(s: const Store&, mod_name: const u8[:], item_name: const u8[:], batch: LinkBatch&? = null) -> ExternVal, bool {
    let i = find_link(s, mod_name, item_name, -1, batch);
    if i >= 0 { return s.links[i].val, true; }
    return ExternVal {}, false;
}

fn reserve_objects(s: const Store&, count: i64) -> wtype::Error {
    let n = s.funcs.len + s.mems.len + s.tables.len + s.globals.len + s.instances.len
        + s.tags.len + s.exn_order.len + s.gc_order.len + s.extern_live;
    if n + count > s.limits.max_store_objects {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit, "Store object budget");
    }
    return wtype::err_ok();
}

fn append_host_func(s: Store&, fi: FuncInst, params: const wtype::ValType[:], results: const wtype::ValType[:]) -> u32 {
    var host = fi;
    host.is_host = true;
    host.generation = s.slot_generation;
    host.host_params_start = s.host_val_types.len;
    host.host_params_len = params.len;
    s.host_val_types.append(params);
    host.host_results_start = s.host_val_types.len;
    host.host_results_len = results.len;
    s.host_val_types.append(results);
    let addr = s.funcs.len as u32;
    s.funcs.push(host);
    return addr;
}

fn store_create_host_func(eng: Engine&, s: Store&, kind: u32, id: u32,
    params: const wtype::ValType[:], results: const wtype::ValType[:]) -> u32, wtype::Error {
    if eng.engine_id != s.engine_id { return 0, wtype::err_new(wtype::ErrorKind.Host, "store belongs to another engine"); }
    let limit = reserve_objects(s, 1);
    if !wtype::err_is_ok(limit) { return 0, limit; }
    let index, err = intern_host_signature(eng, params, results);
    if !wtype::err_is_ok(err) { return 0, err; }
    let fi = FuncInst { mod_id: -1, inst_id: -1, host_canonical: index, host_kind: kind, host_id: id, .. };
    return append_host_func(s, fi, params, results), wtype::err_ok();
}

fn store_create_module_host_func(eng: const Engine&, s: Store&, m: ModuleHandle, type_idx: u32,
        kind: u32, id: u32) -> u32, wtype::Error {
    if !module_handle_valid(eng,m) {
        return 0,wtype::err_new(wtype::ErrorKind.Host,"module belongs to another engine");
    }
    return store_create_module_host_func(eng,s,m.index,type_idx,kind,id);
}

fn store_create_module_host_func(eng: const Engine&, s: Store&, mod_id: i64, type_idx: u32, kind: u32, id: u32) -> u32, wtype::Error {
    if eng.engine_id != s.engine_id { return 0, wtype::err_new(wtype::ErrorKind.Host, "module belongs to another engine"); }
    let limit = reserve_objects(s, 1);
    if !wtype::err_is_ok(limit) { return 0, limit; }
    if mod_id < 0 || mod_id >= eng.modules.len || type_idx >= eng.modules[mod_id].subtypes_len {
        return 0, wtype::err_new(wtype::ErrorKind.Host, "host function type index");
    }
    let st = eng.pool.subtypes[eng.modules[mod_id].subtypes_start + type_idx];
    if st.comp_kind != wtype::CompositeKind.Func {
        return 0, wtype::err_new(wtype::ErrorKind.Host, "host function requires function type");
    }
    let fi = FuncInst { mod_id: mod_id, inst_id: -1, type_idx: type_idx,
        host_canonical: canonical_id(eng, mod_id, type_idx).index, host_kind: kind, host_id: id, .. };
    return append_host_func(s, fi, eng.pool.val_types[st.start1..st.start1 + st.len1],
                            eng.pool.val_types[st.start2..st.start2 + st.len2]), wtype::err_ok();
}

fn store_create_typed_host_func(eng: const Engine&, s: Store&, inst_id: i64, type_idx: u32, kind: u32, id: u32) -> u32, wtype::Error {
    if inst_id < 0 || inst_id >= s.instances.len {
        return 0, wtype::err_new(wtype::ErrorKind.Host, "invalid instance");
    }
    let addr, err = store_create_module_host_func(eng, s, s.instances[inst_id].mod_id, type_idx, kind, id);
    if wtype::err_is_ok(err) { s.funcs[addr].inst_id = inst_id; }
    return addr, err;
}

fn store_add_host_func(eng: Engine&, s: Store&, mod_name: const u8[:], item_name: const u8[:],
    kind: u32, id: u32, params: const wtype::ValType[:], results: const wtype::ValType[:]) -> wtype::Error {
    let addr, err = store_create_host_func(eng, s, kind, id, params, results);
    if !wtype::err_is_ok(err) { return err; }
    store_define_link(s, mod_name, item_name, ExternVal { kind: wtype::ExternalKind.Func, addr: addr });
    return wtype::err_ok();
}

fn store_instance_export(s: const Store&, inst_id: i64, name: const u8[:]) -> ExternVal, bool {
    let inst = s.instances[inst_id];
    for i in inst.exports_start..inst.exports_start + inst.exports_len {
        let ex = s.inst_exports[i];
        let nm = s.name_bytes[ex.name_start..ex.name_start + ex.name_len];
        if nm == name {
            return ex.val, true;
        }
    }
    return ExternVal {}, false;
}

fn store_register_instance(s: Store&, inst_id: i64, as_name: const u8[:]) {
    let inst = s.instances[inst_id];
    // Validation guarantees unique export names. Only an existing
    // namespace can require replacing an earlier definition.
    var start: i64 = -1;
    for link,i in s.links {
        if link.scope == s.scope && s.link_bytes[link.mod_start..link.mod_start+link.mod_len] == as_name {
            start = i;
            break;
        }
    }
    var batch = LinkBatch { remaining: inst.exports_len, .. };
    for i in inst.exports_len {
        let ex = s.inst_exports[inst.exports_start + i];
        let name = s.name_bytes[ex.name_start..ex.name_start + ex.name_len];
        // Repeated registrations usually keep their export order. Check
        // the candidate slot before falling back to a full name search.
        if start >= 0 { store_define_link(s, as_name, name, ex.val, start + i, batch); }
        else { append_link(s, as_name, name, ex.val); }
    }
}

fn store_inst_func(s: const Store&, inst_id: i64, idx: u32) -> u32 {
    s.inst_u32s[s.instances[inst_id].funcs_start + (idx as i64)]
}
fn store_inst_table(s: const Store&, inst_id: i64, idx: u32) -> u32 {
    s.inst_u32s[s.instances[inst_id].tables_start + (idx as i64)]
}
fn store_inst_mem(s: const Store&, inst_id: i64, idx: u32) -> u32 {
    s.inst_u32s[s.instances[inst_id].mems_start + (idx as i64)]
}
fn store_inst_global(s: const Store&, inst_id: i64, idx: u32) -> u32 {
    s.inst_u32s[s.instances[inst_id].globals_start + (idx as i64)]
}
fn store_inst_tag(s: const Store&, inst_id: i64, idx: u32) -> u32 {
    s.inst_u32s[s.instances[inst_id].tags_start + (idx as i64)]
}
fn store_inst_data(s: const Store&, inst_id: i64, idx: u32) -> u32 {
    s.inst_u32s[s.instances[inst_id].datas_start + (idx as i64)]
}
fn store_inst_elem(s: const Store&, inst_id: i64, idx: u32) -> u32 {
    s.inst_u32s[s.instances[inst_id].elems_start + (idx as i64)]
}

fn store_func_ref(s: const Store&, addr: u32) -> wtype::RefVal {
    var r = wtype::ref_func(addr);
    r.owner = s.store_id;
    if addr < s.funcs.len { r.gen = s.funcs[addr].generation; }
    return r;
}

// The reference runtime accounts for live locals and control labels
// independently, at 32 bytes per Value and 64 bytes per Label on 64-bit.
fn active_limit(limits: const wtype::ResourceLimits&, width: u64) -> i64 {
    let count = if limits.max_locals > limits.max_total_locals { limits.max_locals } else { limits.max_total_locals };
    let by_bytes = (limits.max_store_memory_bytes / width) as i64;
    return if count < by_bytes { count } else { by_bytes };
}

fn local_slot_limit(limits: const wtype::ResourceLimits&) -> i64 { active_limit(limits,32) }
fn control_label_limit(limits: const wtype::ResourceLimits&) -> i64 { active_limit(limits,64) }

// Goose keeps one function-return sentinel per frame outside this budget.
fn remaining_labels(s: const Store&) -> i64 {
    return control_label_limit(s.limits) - (s.labels.len - s.frames.len);
}

fn store_cancel(s: Store&) { s.cancelled = true; }

// Only polled native lifts use this quantum. The synchronous execution
// path retains the full budget. Omit interval to disable periodic yields.
fn fuel_async_yield_interval(s: Store&, interval: const u64&? = null) -> wtype::Error {
    if !s.budget.has_fuel {
        return wtype::err_new(wtype::ErrorKind.Host,"fuel consumption is not configured on this Store");
    }
    if interval {
        if interval == 0 {
            return wtype::err_new(wtype::ErrorKind.Host,"fuel_async_yield_interval must be greater than zero");
        }
        s.async_fuel_interval = interval;
    } else { s.async_fuel_interval = 0; }
    return wtype::err_ok();
}
fn store_is_cancelled(s: const Store&) -> bool {
    return s.cancelled || (s.memory_worker && view_io(13,0,6,0) == 1)
        || (s.group_interrupt != 0 && view_atomic(s.group_interrupt,0,8,0,0,0) != 0);
}
fn store_reset_cancellation(s: Store&) {
    if s.memory_worker { let _ = view_io(13,0,7,0); }
    // Acknowledge a terminated group for this Store alone. The shared
    // word stays set for siblings and future spawn attempts.
    if s.group_interrupt != 0 && view_atomic(s.group_interrupt,0,8,0,0,0) != 0 { s.group_interrupt = 0; }
    s.cancelled = false;
}

// Reuse the interpreter slice boundary to poll native workers without
// exposing scheduler events to the guest or requiring a host callback.
fn execution_quantum(s: const Store&) -> i64 {
    if s.quantum > 0 { return s.quantum; }
    return if s.memory_worker || s.group_interrupt != 0 { 1024 } else { 0 };
}

fn eng_subtype(eng: const Engine&, mod_id: i64, tidx: u32) -> wtype::SubTypeRec {
    eng.pool.subtypes[eng.modules[mod_id].subtypes_start + (tidx as i64)]
}

fn block_param_result_counts(eng: const Engine&, mod_id: i64, ins: wdec::Instruction) -> i64, i64 {
    if ins.imm_kind == wdec::IMM_BLOCK_TYPE {
        return 0, 1;
    }
    if ins.imm_kind == wdec::IMM_TRY_TABLE {
        if ins.aux == 1 { return 0, 1; }
    }
    let bt = ins.u64_val as! i64;
    if bt == -64 { return 0, 0; }
    if bt < 0 { return 0, 1; }
    let st = eng_subtype(eng, mod_id, bt as u32);
    return st.len1, st.len2;
}
