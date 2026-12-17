namespace wrt;

import std;
import types.error;
import types.types;
import runtime.store;
import runtime.links;
import runtime.exec;
import runtime.invoke;
import runtime.inspect;

fn linker_define(l: Linker&, group: const u8[:], field: const u8[:], f: FuncHandle) -> wtype::Error {
    return linker_define(l,group,field,HostHandle {f.store,wtype::ExternalKind.Func,f.addr,f.generation});
}

fn linker_instantiate_with_host<H>(l: const Linker&, eng: Engine&, s: Store&, m: ModuleHandle) -> InstanceHandle,wtype::Error {
    if !module_handle_valid(eng,m) || l.pool != eng.module_pool_id {
        return InstanceHandle {},wtype::err_new(wtype::ErrorKind.Link,"engine mismatch");
    }
    let index,e = instantiate_resolved(eng,s,m.index,l,false,H);
    if !wtype::err_is_ok(e) { return InstanceHandle {},e; }
    return instance_handle(s,index),e;
}

fn linker_instantiate(l: const Linker&, eng: Engine&, s: Store&, m: ModuleHandle) -> InstanceHandle,wtype::Error {
    linker_instantiate_with_host(l,eng,s,m) { kind,id =>
        let _ = kind;
        let _ = id;
        wtype::err_new(wtype::ErrorKind.Host,"unhandled host function")
    }
}

fn store_export_handle(s: const Store&, inst: InstanceHandle, name: const u8[:]) -> HostHandle,wtype::Error {
    if !instance_valid(s,inst) { return HostHandle {},wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle"); }
    return store_export_handle(s,inst.index,name);
}

fn store_export_func(s: const Store&, inst: InstanceHandle, name: const u8[:]) -> FuncHandle,wtype::Error {
    if !instance_valid(s,inst) { return FuncHandle {},wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle"); }
    return store_export_func(s,inst.index,name);
}

fn store_instance_exports<Visit>(s: const Store&, inst: InstanceHandle) -> wtype::Error {
    if !instance_valid(s,inst) { return wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle"); }
    return store_instance_exports(s,inst.index,Visit);
}

fn store_instance_function(s: const Store&, inst: InstanceHandle, index: u32) -> FuncHandle,wtype::Error {
    if !instance_valid(s,inst) { return FuncHandle {},wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle"); }
    return store_instance_function(s,inst.index,index);
}
