namespace wrt;

import std;
import binary;
import types.error;
import types.features;
import types.parallel_io;
import decode.module;
import runtime.engine;
import runtime.store;

// A native thread has its own Wasm address space. Publish one immutable
// image of the admitted definitions until all readers join. No Store,
// host pointers, mutable cache entries or user-provided images cross the
// boundary. The representation is private to the running executable.
const MODULE_JOB: i64 = 0x4d4f44;

struct ModuleWorkerHeader {
    module: ModuleHandle,
    config: wtype::Config,
    canonical_bytes: i64,
}

// Position -1 writes. Reading always starts with a fresh engine. The
// array encoding includes a variable-width count, so frame each payload.
fn worker_array<T>(data: u8[>..]&, pos: i64&, values: T[>..]&) -> bool {
    if pos < 0 {
        let start = data.len;
        binary::write_u64le(data,0);
        to_bytes(values,data);
        let len = data.len-start-8;
        for i in 8 { data[start+i] = (len >> (8*i)) as! u8; }
        return true;
    }
    let len,ok = binary::read_u64le(data,pos);
    if !ok || len > (data.len-pos-8) as u64 { return false; }
    pos += 8;
    var items,valid = from_bytes<T[>..]>(data[pos..pos+(len as i64)]);
    if !valid { return false; }
    values.append(items);
    pos += len as i64;
    return true;
}

// Keep one field list for both directions. The engine pools use absolute
// indices, so a module compiled after other modules needs the same bases.
fn worker_definitions(eng: Engine&, m: ModuleHandle, data: u8[>..]&) -> bool {
    var pos: i64 = -1;
    var header: ModuleWorkerHeader[>..] = [];
    if m.pool != 0 {
        if !module_handle_valid(eng,m) { return false; }
        header.push(ModuleWorkerHeader { m,eng.config,eng.canonical_bytes });
    } else {
        if wtype::map_control(13,0,1,0) != MODULE_JOB || eng.engine_id != 0 { return false; }
        let queue = wtype::map_control(13,0,3,0);
        let size = wtype::map_input(data,queue);
        if size <= 0 { return false; }
        data.resize(size,0);
        if wtype::map_input(data,queue) != size { return false; }
        pos = 0;
    }
    if !worker_array(data,pos,header) || header.len != 1 { return false; }
    if !worker_array(data,pos,eng.modules)
        || !worker_array(data,pos,eng.hint_offsets)
        || !worker_array(data,pos,eng.plans)
        || !worker_array(data,pos,eng.function_plans)
        || !worker_array(data,pos,eng.label_plans)
        || !worker_array(data,pos,eng.canonical_ids)
        || !worker_array(data,pos,eng.canonical_parents)
        || !worker_array(data,pos,eng.canonical_groups)
        || !worker_array(data,pos,eng.canonical_keys)
        || !worker_array(data,pos,eng.canonical_buckets) { return false; }
    let p = eng.pool;
    if !worker_array(data,pos,p.bytes)
        || !worker_array(data,pos,p.customs)
        || !worker_array(data,pos,p.subtypes)
        || !worker_array(data,pos,p.type_groups)
        || !worker_array(data,pos,p.val_types)
        || !worker_array(data,pos,p.fields)
        || !worker_array(data,pos,p.imports)
        || !worker_array(data,pos,p.functions)
        || !worker_array(data,pos,p.tables)
        || !worker_array(data,pos,p.memories)
        || !worker_array(data,pos,p.globals)
        || !worker_array(data,pos,p.exports)
        || !worker_array(data,pos,p.elements)
        || !worker_array(data,pos,p.elem_exprs)
        || !worker_array(data,pos,p.data)
        || !worker_array(data,pos,p.bodies)
        || !worker_array(data,pos,p.tags)
        || !worker_array(data,pos,p.insns)
        || !worker_array(data,pos,p.insn_offsets)
        || !worker_array(data,pos,p.u32_pool)
        || !worker_array(data,pos,p.catches)
        || !worker_array(data,pos,p.resume_handlers)
        || !worker_array(data,pos,p.local_types)
        || !worker_array(data,pos,p.root_maps)
        || !worker_array(data,pos,p.root_words) { return false; }
    if pos < 0 { return true; }
    if pos != data.len { return false; }
    let err = engine_init(eng,header[0].config);
    if !wtype::err_is_ok(err) { return false; }
    eng.borrowed_module = header[0].module;
    eng.canonical_bytes = header[0].canonical_bytes;
    for body in p.bodies { register_body(eng,body); }
    return module_handle_valid(eng,eng.borrowed_module);
}

// Call from main before processing command-line arguments. Only the
// originating pool and index can be used as the inherited handle.
fn dispatch_module_worker<Run>() -> bool {
    if wtype::map_control(13,0,1,0) != MODULE_JOB { return false; }
    next_runtime_id = (wtype::map_control(15,0,0,0) as u64) << 32;
    var pool = wdec::Module {};
    var eng = Engine { pool: pool, .. };
    var data: u8[>..] = [];
    var result: i64 = -1;
    if worker_definitions(eng,ModuleHandle {},data) {
        result = Run(eng,eng.borrowed_module,wtype::map_control(13,0,2,0),wtype::map_control(13,0,4,0));
    }
    let _ = wtype::map_control(13,0,5,result);
    return true;
}

// Each lane returns a nonnegative value. Join every started lane before
// releasing the input, even if a later launch or a callback fails.
fn run_module_workers(eng: Engine&, m: ModuleHandle, count: i64, results: i64[>..]&, tag: i64 = 0) -> wtype::Error {
    results.clear();
    if !module_handle_valid(eng,m) { return wtype::err_new(wtype::ErrorKind.Link,"engine mismatch"); }
    if count < 1 { return wtype::err_new(wtype::ErrorKind.Host,"expected at least one module worker"); }
    var data: u8[>..] = [];
    if !worker_definitions(eng,m,data) { return wtype::err_new(wtype::ErrorKind.Host,"cannot publish module"); }
    let queue = wtype::map_open(data,1,1);
    if queue <= 0 { return wtype::err_new(wtype::ErrorKind.Host,"module workers unavailable"); }
    var workers: i64[>..] = [];
    for lane in count {
        let control = wtype::map_spawn(MODULE_JOB,lane,queue,tag);
        if control <= 0 { break; }
        workers.push(control);
    }
    var ok = workers.len == count;
    for worker in workers {
        let value = wtype::map_join(worker);
        if value < 0 { ok = false; }
        results.push(value);
    }
    var unused: u64[1] = [0];
    if wtype::map_close(unused,queue) != 0 || !ok {
        results.clear();
        return wtype::err_new(wtype::ErrorKind.Host,"module worker failed");
    }
    return wtype::err_ok();
}
