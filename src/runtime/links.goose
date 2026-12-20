namespace wrt;

import std;
import types.error;
import types.types;
import runtime.store;

// Linkers own their names and hold Store-bound external handles. Check
// ownership on use, so an unused definition cannot prevent instantiation.
struct Definition {
    start: i64,
    field: i64,
    end: i64,
    item: HostHandle,
}

root struct Linker {
    pool: u64 = 0,
    names: u8[>..] = [],
    defs: Definition[>..] = [],
}

fn linker_init(l: Linker&, eng: const Engine&) {
    l.pool = eng.module_pool_id;
    l.names.clear();
    l.defs.clear();
}

fn linker_lookup(l: const Linker&, group: const u8[:], field: const u8[:]) -> HostHandle,bool {
    for d in l.defs {
        if l.names[d.start..d.field] == group && l.names[d.field..d.end] == field {
            return d.item,true;
        }
    }
    return HostHandle {},false;
}

fn linker_define(l: Linker&, group: const u8[:], field: const u8[:], item: HostHandle) -> wtype::Error {
    if l.pool == 0 { return wtype::err_new(wtype::ErrorKind.Link,"engine mismatch"); }
    let _,exists = linker_lookup(l,group,field);
    if exists { return wtype::err_new(wtype::ErrorKind.Link,"duplicate definition"); }
    let start = l.names.len;
    l.names.append(group);
    let pos = l.names.len;
    l.names.append(field);
    l.defs.push(Definition {start,pos,l.names.len,item});
    return wtype::err_ok();
}

struct InstanceHandle {
    store: u64 = 0,
    index: i64 = -1,
    generation: u64 = 0,
}

fn instance_handle(s: const Store&, index: i64) -> InstanceHandle {
    if index < 0 || index >= s.instances.len { return InstanceHandle {}; }
    return InstanceHandle {s.store_id,index,s.instances[index].generation};
}

fn instance_valid(s: const Store&, inst: InstanceHandle) -> bool {
    inst.store == s.store_id && inst.index >= 0 && inst.index < s.instances.len
        && inst.generation == s.instances[inst.index].generation
}

fn resolve_import(s: const Store&, l: const Linker&, group: const u8[:], field: const u8[:], batch: LinkBatch&) -> HostHandle,bool {
    if l.pool != 0 { return linker_lookup(l,group,field); }
    let value,ok = store_lookup_link(s,group,field,batch);
    if !ok { return HostHandle {},false; }
    return handle(s,value.kind,value.addr),true;
}
