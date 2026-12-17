namespace wrt;

import std;
import types.error;
import types.types;
import runtime.store;
import runtime.cursor;
import runtime.exec;

// A failed start function can leave a retained handle in application
// state. Rollback may later reuse its slot with a new generation.
struct FuncHandle {
    store: u64 = 0,
    addr: u32 = 0,
    generation: u64 = 0,
}

fn func_handle_valid(s: const Store&, f: FuncHandle) -> bool {
    f.store == s.store_id && f.addr < s.funcs.len && s.funcs[f.addr].generation == f.generation
}

fn func_handle(s: const Store&, addr: u32) -> FuncHandle {
    if addr >= s.funcs.len { return FuncHandle {}; }
    return FuncHandle { s.store_id,addr,s.funcs[addr].generation };
}

// Preserve the Store identity when returning an export to an embedder.
// The raw ExternVal below is local to this Store and is used by the linker.
fn store_export_handle(s: const Store&, inst_id: i64, name: const u8[:]) -> HostHandle,wtype::Error {
    if inst_id < 0 || inst_id >= s.instances.len {
        return HostHandle {},wtype::err_new(wtype::ErrorKind.Host,"invalid instance");
    }
    let v,found = store_instance_export(s,inst_id,name);
    if !found { return HostHandle {},wtype::err_new(wtype::ErrorKind.Link,"unknown export"); }
    return handle(s,v.kind,v.addr),wtype::err_ok();
}

fn store_export_func(s: const Store&, inst_id: i64, name: const u8[:]) -> FuncHandle,wtype::Error {
    let v,e = store_export_handle(s,inst_id,name);
    if !wtype::err_is_ok(e) { return FuncHandle {},e; }
    if v.kind != wtype::ExternalKind.Func {
        var msg: u8[>..] = [];
        format(msg,"export `",name,"` is not a function");
        return FuncHandle {},wtype::err_new(wtype::ErrorKind.Link,msg);
    }
    return func_handle(s,v.addr),wtype::err_ok();
}

fn invoke_handle_with_outcome<H>(eng: Engine&, s: Store&, f: FuncHandle, args: const wtype::Value[:]) -> RunOutcome {
    if !func_handle_valid(s,f) { return host_error("foreign or stale handle"); }
    return invoke_func_with_outcome(eng,s,f.addr,args,H);
}

fn invoke_handle(eng: Engine&, s: Store&, f: FuncHandle, args: const wtype::Value[:]) -> RunOutcome {
    if !func_handle_valid(s,f) { return host_error("foreign or stale handle"); }
    return invoke_func(eng,s,f.addr,args);
}

fn request_materialization_roundtrip_after_visits(eng: const Engine&, s: Store&, f: FuncHandle,
        source_pc: i64, skip: i64) -> wtype::Error {
    if eng.engine_id != s.engine_id || !func_handle_valid(s,f) {
        return wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle");
    }
    let fun = s.funcs[f.addr];
    if fun.is_host { return wtype::err_new(wtype::ErrorKind.Host,"host function has no guest cursor"); }
    let body = eng.pool.bodies[eng.modules[fun.mod_id].bodies_start+fun.local_idx];
    if source_pc < 0 || source_pc >= body.insns_len {
        return wtype::err_new(wtype::ErrorKind.Host,"source cursor out of bounds");
    }
    if skip < 0 || skip > 100000 {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit,"diagnostic source visit bound exceeded");
    }
    reset_snapshot(s);
    s.cursor_request = CursorRequest { true,f.addr,f.generation,source_pc,skip };
    return wtype::err_ok();
}

fn request_materialization_roundtrip(eng: const Engine&, s: Store&, f: FuncHandle, source_pc: i64) -> wtype::Error {
    request_materialization_roundtrip_after_visits(eng,s,f,source_pc,0)
}
