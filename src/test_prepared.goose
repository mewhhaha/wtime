// Port of tools/wtime-aot/host/tests/prepared_snapshot.rs.
import std;
import os;
import types.error;
import types.types;
import types.features;
import runtime.store;
import decode.module;
import component.linker;
import component.native;
import component.native_snapshot;
import component.resource;
import component.error;
import component.scope;
import aot.serialized;

fn check(e: wcomp::ComponentError) {
    if e.kind != wcomp::ComponentErrorKind.None { write_stderr(e.message); exit(6); }
}

fn run(eng: wrt::Engine&, bytes: const u8[:], images: const waot::ModuleImage[:],
    snap: wcomp::NativeSnapshot&, initial: i32, mismatch: bool = false) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings,resources: table, .. };
    check(wcomp::native_modules(eng,inst,bytes,images,[0]));
    let group = wcomp::new_bag(inst.bindings);
    var counter = initial;
    fn next(kind: u32, addr: u32) -> wtype::Error {
        if kind != wrt::HOST_COMPONENT || addr != 0 || s.stack.len != 0 { exit(7); }
        counter += 1;
        s.stack.push(wtype::val_i32(counter));
        return wtype::err_ok();
    }
    let ty: wtype::ValType[1] = [wtype::vt_i32()];
    let err = wrt::store_add_host_func(eng,s,"h","next",wrt::HOST_COMPONENT,0,[],ty);
    if !wtype::err_is_ok(err) { exit(8); }
    if mismatch {
        let e = wcomp::instantiate_native_prepared(eng,s,inst,group,snap);
        if e.message != "snapshot requires a fresh Store and matching prepared modules" ||
            counter != initial || inst.native_layouts.len != 0 || s.mems.len != 0 { exit(14); }
    } else if initial == 10 {
        check(wcomp::bind_native(eng,s,inst,0,group,next));
        if counter != 11 { exit(9); }
        check(wcomp::capture_native_snapshot(s,inst,snap));
    } else {
        check(wcomp::instantiate_native_prepared(eng,s,inst,group,snap));
        if counter != initial { exit(10); }
        let pos = wcomp::binding_index(inst.bindings,group,"run",wcomp::CORE_FUNC,false);
        if pos < 0 { exit(11); }
        let func = s.funcs[inst.bindings.members[pos].index];
        let called = wcomp::native_export(s,inst,func.host_id,next);
        if !wtype::err_is_ok(called) { write_stderr(called.msg); exit(12); }
        if counter != initial+1 || s.stack.len != 1 || wtype::val_as_i32(s.stack[0]) != initial+21 { exit(13); }
        let value = wtype::val_as_i32(s.stack[0]);
        let reuse = wcomp::binding_index(inst.bindings,group,"reuse",wcomp::CORE_FUNC,false);
        if reuse >= 0 {
            let again = s.funcs[inst.bindings.members[reuse].index];
            s.stack.clear();
            let trap = wcomp::native_export(s,inst,again.host_id,next);
            let expected = "out of bounds memory access";
            if trap.msg.len < expected.len || trap.msg[..expected.len] != expected { exit(15); }
            print("data dropped");
        }
        let busy = wcomp::instantiate_native_prepared(eng,s,inst,group,snap);
        if busy.message != "snapshot requires a fresh Store and matching prepared modules" { exit(16); }
        print("restored ",initial," -> ",counter," result ",value);
    }
    wcomp::release_native(inst);
}

fn main() {
    let argv = args();
    if argv.len != 4 || argv[1] != "--allow-precompiled" { exit(2); }
    var version: u8[>..] = [];
    waot::store_version(waot::StoreProfile {},version);
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    var original = wcomp::NativeSnapshot {};
    var grown = wcomp::NativeSnapshot {};
    for path,i in argv[2..] {
        var bytes: u8[>..] = [];
        if !read_file(path,bytes) { exit(3); }
        var image = waot::ModuleImage {};
        let e = waot::module_envelope(bytes,version,image);
        if e.len != 0 { write_stderr(e); exit(4); }
        let images: waot::ModuleImage[1] = [image];
        if i == 0 {
            run(eng,bytes,images,original,10);
            run(eng,bytes,images,original,20);
            run(eng,bytes,images,original,30);
        } else {
            run(eng,bytes,images,original,20,true);
            run(eng,bytes,images,grown,10);
            run(eng,bytes,images,grown,20);
            run(eng,bytes,images,grown,30);
        }
    }
}
