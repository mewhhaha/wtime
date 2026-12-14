namespace wcapi;

import std;
import types.types;
import runtime.store;
import decode.module;
import aot.store_layout;
import c_api.errors;
import c_api.native;
import c_api.modules;
import c_api.handles;

// Linkers own a list of function definitions. Each resolved import
// retains its definition independently until the owning Store dies.
let LINK_ENGINE: u64 = 0;
let DEFINITIONS: u64 = 8;
let NEXT_DEF: u64 = 0;
let OWNERS: u64 = 8;
let HOST_CALL: u64 = 16;
let USER: u64 = 24;
let FINALIZER: u64 = 32;
let PARAMS: u64 = 40;
let RESULTS: u64 = 48;
let GROUP_LEN: u64 = 56;
let FIELD_LEN: u64 = 64;
let SIGNATURE: u64 = 72;

export fn wtime_linker_new(eng: u64, err: u64) -> u64 {
    if err != 0 { save(err,0); }
    if eng == 0 { return fail(err,"null wtime_engine_t handle"); }
    let linker = alloc(16);
    if linker == 0 { return fail(err,"failed to allocate linker"); }
    retain_engine(eng);
    save(linker+LINK_ENGINE,eng);
    return linker;
}

fn drop_definition(def: u64) {
    let count = load(def+OWNERS)-1;
    if count > 0 { save(def+OWNERS,count); return; }
    let func = load(def+FINALIZER);
    if func != 0 { finalize(func,load(def+USER)); }
    release(def);
}

export fn wtime_linker_delete(linker: u64) {
    if linker == 0 { return; }
    var def = load(linker+DEFINITIONS);
    while def != 0 {
        let next = load(def+NEXT_DEF);
        drop_definition(def);
        def = next;
    }
    wtime_engine_delete(load(linker+LINK_ENGINE));
    release(linker);
}

fn definition(linker: u64, group: const u8[:], name: const u8[:]) -> u64 {
    var def = load(linker+DEFINITIONS);
    var buf: u8[>..] = [];
    while def != 0 {
        if load(def+GROUP_LEN) == group.len && load(def+FIELD_LEN) == name.len {
            buf.resize(group.len+name.len,0);
            copy_in(def+SIGNATURE+load(def+PARAMS)+load(def+RESULTS),buf);
            if buf[..group.len] == group && buf[group.len..] == name { return def; }
        }
        def = load(def+NEXT_DEF);
    }
    return 0;
}

export fn wtime_linker_define_func(linker: u64, module_name: u64, func_name: u64,
    pk: u64, np: u64, rk: u64, nr: u64, func: u64, user: u64, finalizer: u64) -> u64 {
    if linker == 0 { return error("null wtime_linker_t handle"); }
    if func == 0 { return error("null callback passed to wtime_linker_define_func"); }
    var group: u8[>..] = [];
    var name: u8[>..] = [];
    var params: u8[>..] = [];
    var results: u8[>..] = [];
    let a = read_string(module_name,"module_name",group);
    if a != 0 { return a; }
    let b = read_string(func_name,"func_name",name);
    if b != 0 { return b; }
    let c = read_slice(pk,np,"param_kinds",params);
    if c != 0 { return c; }
    let d = read_slice(rk,nr,"result_kinds",results);
    if d != 0 { return d; }
    params.append(results);
    for kind in params {
        if kind > 3 { return error(str("unsupported wtime_val_kind_t ",kind as u32)); }
    }
    if definition(linker,group,name) != 0 {
        return error(str("import of \x60",group,"::",name,"\x60 defined twice"));
    }
    params.append(group);
    params.append(name);
    let def = alloc(SIGNATURE+(params.len as u64));
    if def == 0 { return error("failed to allocate function definition"); }
    save(def+NEXT_DEF,load(linker+DEFINITIONS));
    save(def+OWNERS,1);
    save(def+HOST_CALL,func);
    save(def+USER,user);
    save(def+FINALIZER,finalizer);
    save(def+PARAMS,np);
    save(def+RESULTS,nr);
    save(def+GROUP_LEN,group.len as u64);
    save(def+FIELD_LEN,name.len as u64);
    copy_out(def+SIGNATURE,params);
    save(linker+DEFINITIONS,def);
    return 0;
}

// A bound import list contains a count followed by definition pointers
// in the same order as the frame's callback indices.
fn drop_bindings(bindings: u64) {
    if bindings == 0 { return; }
    for i in load(bindings) { drop_definition(load(bindings+8+8*(i as u64))); }
    release(bindings);
}

fn resolve_imports(linker: u64, m: const wdec::Module&, state: wrt::Store&, bindings: u64) -> u64 {
    // Linker name resolution precedes the instance type checks, so
    // missing definitions take precedence over a signature mismatch.
    var resolved: u64[>..] = [];
    for imp in m.imports {
        let group = wdec::mod_slice(m,imp.module_span);
        let name = wdec::mod_slice(m,imp.name_span);
        let def = definition(linker,group,name);
        if def == 0 { return error(str("unknown import \x60",group,"::",name,"\x60")); }
        resolved.push(def);
    }
    for imp,i in m.imports {
        let group = wdec::mod_slice(m,imp.module_span);
        let name = wdec::mod_slice(m,imp.name_span);
        let def = resolved[i];
        if imp.kind != wdec::ImportKindTag.Func { return error("expected a non-function import"); }
        let ty = m.subtypes[imp.type_idx];
        let np = load(def+PARAMS);
        let nr = load(def+RESULTS);
        var ok = np == (ty.len1 as u64) && nr == (ty.len2 as u64);
        if ok {
            var sig: u8[>..] = [];
            sig.resize(ty.len1+ty.len2,0);
            copy_in(def+SIGNATURE,sig);
            for j in ty.len1 {
                if waot::store_scalar(m.val_types[ty.start1+j].kind) != sig[j] { ok = false; }
            }
            for j in ty.len2 {
                if waot::store_scalar(m.val_types[ty.start2+j].kind) != sig[ty.len1+j] { ok = false; }
            }
        }
        if !ok { return error(str("incompatible function import #",i," (\x60",group,"::",name,"\x60)")); }
        let addr = wrt::append_host_func(state,wrt::FuncInst { host_kind: wrt::HOST_NATIVE,.. },
            m.val_types[ty.start1..ty.start1+ty.len1],m.val_types[ty.start2..ty.start2+ty.len2]);
        wrt::store_define_link(state,group,name,wrt::ExternVal { addr: addr,.. });
        save(def+OWNERS,load(def+OWNERS)+1);
        save(bindings+8+8*(i as u64),def);
        save(bindings,(i+1) as u64);
    }
    return 0;
}

fn call_host(f: u64, bindings: u64) -> u64 {
    return call_binding(bindings,load(f+264),load(f+272),load(f+280));
}

fn call_binding(bindings: u64, id: u64, args: u64, out: u64) -> u64 {
    if bindings == 0 || id >= load(bindings) { return error("invalid callback index"); }
    let def = load(bindings+8+8*id);
    let np = load(def+PARAMS);
    let nr = load(def+RESULTS);
    var sig: u8[>..] = [];
    sig.resize((np+nr) as i64,0);
    copy_in(def+SIGNATURE,sig);
    let buf = alloc(16*(np+nr));
    if buf == 0 { return error("failed to allocate callback values"); }
    for kind,i in sig {
        let ptr = buf+16*(i as u64);
        save(ptr,kind);
        if (i as u64) < np { save(ptr+8,load(args+8*(i as u64))); }
    }
    let params = if np == 0 { 0 as u64 } else { buf };
    let results = if nr == 0 { 0 as u64 } else { buf+16*np };
    let e = callback(load(def+HOST_CALL),load(def+USER),params,np,results,nr);
    if e != 0 { release(buf); return e; }
    for i in nr {
        let kind = sig[(np+i) as i64];
        let ptr = results+16*(i as u64);
        let actual = load(ptr)&255;
        if actual != kind {
            release(buf);
            return error(str("host callback result[",i,"] kind mismatch: expected ",kind as u32,", got ",actual));
        }
        let bits = load(ptr+8);
        save(out+8*(i as u64),if kind == 0 || kind == 2 { bits&0xffffffff } else { bits });
    }
    release(buf);
    return 0;
}
