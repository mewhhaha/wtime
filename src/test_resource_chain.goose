// Resolve the Store dependencies before the component linker. Otherwise
// goosew v2026.6-2 exhausts its 2 GiB data stack during type checking.
import wasi.store_machine;
import std;
import os;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import component.linker;
import component.resource;
import component.canonical;
import component.instance;
import component.context;
import component.channels;
import component.channel_host;
import component.tasks;
import component.error;
import component.native;
import component.binary;
import wasi.store_component;
import types.types;
import types.error;
import component.validation_canon;
import component.waitables;
import component.objects;
import runtime.host;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print(label); exit(1); }
}

fn success(e: wcomp::ComponentError) {
    if e.kind != wcomp::ComponentErrorKind.None { print(e.kind, " ", e.message); exit(1); }
}

fn main() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    let a = args();
    check(a.len == 5,"expected component, mode, consumer and scenario");
    let path = a[1];
    let native = a[2] == "native";
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var raw: u8[>..] = [];
    check(read_file(path, raw), "missing resource fixture");
    var l = wcomp::ComponentLinker {};
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    fn host(event: wcomp::ComponentHostCall, params: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
        if event.id != 0 { exit(12); }
        return wcomp::ComponentError {};
    }
    var c = wcomp::Component {};
    var imports = wcomp::ComponentLinker {};
    var plan = wcomp::ComponentPre { component: c, host: imports, .. };
    if native {
        var msg: u8[>..] = [];
        check(wwasi::load_trusted_component(eng,raw,s.budget,false,plan,msg),msg);
    } else { success(wcomp::compile_component(eng,raw,plan)); }
    if a[4] == "counter" {
        success(wcomp::prelink_component(eng,l,plan));
        success(wcomp::instantiate_prepared(eng,s,plan,inst,host));
    } else {
        var other = wcomp::Component {};
        var other_host = wcomp::ComponentLinker {};
        var peer = wcomp::ComponentPre { component: other, host: other_host, .. };
        raw.clear();
        check(read_file(a[3],raw),"missing consumer");
        if native {
            var msg: u8[>..] = [];
            check(wwasi::load_trusted_component(eng,raw,s.budget,false,peer,msg),msg);
        } else { success(wcomp::compile_component(eng,raw,peer)); }
        let name = "demo:res/counters@0.1.0";
        success(wcomp::begin_context(eng,s.store_id,l,inst));
        if native {
            var simulated = wcomp::ComponentLinker {};
            var registry = wcomp::ResourceTable {};
            var scratch = wcomp::ComponentInstance { bindings: simulated, resources: registry, .. };
            var batch = wcomp::ContextImages {};
            success(wcomp::begin_context(eng,0,l,scratch));
            success(wcomp::plan_context_member(eng,scratch,plan,batch));
            success(wcomp::define_instance_from(scratch,name,0,name));
            success(wcomp::plan_context_member(eng,scratch,peer,batch));
            success(wcomp::reserve_context(eng,inst,batch));
            check(wcomp::instantiate_with_context(eng,s,inst,peer,host).kind == wcomp::ComponentErrorKind.Link,"wrong reservation");
        }
        success(wcomp::instantiate_with_context(eng,s,inst,plan,host));
        check(wcomp::define_instance_from(inst,name,0,"missing").kind == wcomp::ComponentErrorKind.Link,"missing export");
        success(wcomp::define_instance_from(inst,name,0,name));
        check(wcomp::define_instance_from(inst,name,0,name).kind == wcomp::ComponentErrorKind.Link,"duplicate import");
        let err = wcomp::prelink_component(eng,bindings,peer);
        check(err.kind == wcomp::ComponentErrorKind.Link && find(err.message,"Store-bound") >= 0,"bound prelink");
        var wrong = wrt::Store {};
        wrt::store_init(wrong,eng);
        check(wcomp::instantiate_with_context(eng,wrong,inst,peer,host).kind == wcomp::ComponentErrorKind.Link,"wrong Store");
        success(wcomp::instantiate_with_context(eng,s,inst,peer,host));
        check(inst.context_exports.len == 2 && inst.context_exports[0] != inst.context_exports[1],"distinct instances");
    }
    check((inst.native_modules.len > 0) == native,"unexpected execution mode");
    var result = wcomp::ComponentVal {};
    let none: wcomp::ComponentVal[0] = [];
    success(wcomp::call_interface(eng,s,inst,"","run",none,result,host));
    check(result.ty == wcomp::U32 && result.bits == 2201 && table.handles.count == 0,"wrong count");
    print(a[4]," ",a[2]," counter ",result.bits);
    if native { wcomp::release_native(inst); }
}
