// Feed the same trusted images to both hosts with bounded module declarations.
import std;
import os;
import types.error;
import types.features;
import decode.module;
import runtime.host;
import runtime.store;
import component.linker;
import component.native;
import component.resource;
import component.error;
import aot.serialized;

fn reject(kind: u32, addr: u32) -> wtype::Error {
    return wtype::err_new(wtype::ErrorKind.Host,"unexpected callback");
}

fn main() {
    var module = wdec::Module {};
    var eng = wrt::Engine { pool: module, .. };
    let err = wrt::engine_init(eng,wtype::config_all_phase3());
    if !wtype::err_is_ok(err) { exit(1); }
    let argv = args();
    if argv.len < 3 { exit(2); }
    eng.pool_limits.enabled = true;
    if argv[1] == "memory" { eng.pool_limits.max_memory_size = 196608; }
    else if argv[1] == "small" { eng.pool_limits.max_memory_size = 3; }
    else if argv[1] == "table" { eng.pool_limits.table_elements = 2; }
    else if argv[1] == "counts" {
        eng.pool_limits.max_memories_per_module = 1;
        eng.pool_limits.max_tables_per_module = 1;
    } else if argv[1] == "context" { eng.pool_limits.max_core_instance_size = 1; }
    else { exit(2); }
    if argv[1] == "memory" {
        var s = wrt::Store {};
        wrt::store_init(s,eng);
        for shared in [false,true] {
            for n in 3..5 {
                let ty = wtype::MemoryType { limits: wtype::Limits { 1,true,n as u64 }, shared: shared, .. };
                let _, e = wrt::store_create_memory(s,ty);
                if n == 3 && !wtype::err_is_ok(e) { exit(3); }
                if n == 4 && e.msg != "pool requires a declared memory maximum within max_memory_size" { exit(4); }
            }
        }
        if s.mems.len != 2 || s.total_mem_bytes != 131072 { exit(5); }
    }
    var version: u8[>..] = [];
    waot::store_version(waot::StoreProfile {},version);
    for path in argv[2..] {
        var data: u8[>..] = [];
        var image = waot::ModuleImage {};
        if !read_file(path,data) || waot::module_envelope(data,version,image).len != 0 { exit(6); }
        var bindings = wcomp::ComponentLinker {};
        var table = wcomp::ResourceTable {};
        var inst = wcomp::ComponentInstance { bindings: bindings,resources: table, .. };
        let mapped = wcomp::native_modules(eng,inst,data,[image],[0]);
        if mapped.kind == wcomp::ComponentErrorKind.None {
            var s = wrt::Store {};
            wrt::store_init(s,eng);
            let group = wcomp::new_bag(inst.bindings);
            let bound = wcomp::bind_native(eng,s,inst,0,group,reject);
            if bound.kind != wcomp::ComponentErrorKind.None { print(bound.message); exit(7); }
            print("ok");
        } else { print(mapped.message); }
        wcomp::release_native(inst);
    }
}
