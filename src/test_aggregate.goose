// Round-trip a component value through lift, a core adapter and lower.
import std;
import os;
import binary;
import types.features;
import runtime.store;
import runtime.exec;
import decode.module;
import component.binary;
import component.linker;
import component.instance;
import component.canonical;
import component.native;
import component.resource;
import component.error;
import component.objects;
import wasi.store_component;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print("aggregate ABI: ", label); exit(1); }
}

fn success(e: wcomp::ComponentError) {
    if e.kind != wcomp::ComponentErrorKind.None { print(e.kind, " ", e.message); exit(1); }
}

fn contexts(eng: wrt::Engine&, s: wrt::Store&, inst: wcomp::ComponentInstance&, n: i64, ty: i64) {
    var calls: i64 = 0;
    let h, created = wcomp::new_object(inst, wcomp::HOST_CONTEXT_SCOPE, false, "hello");
    success(created);
    var arg = wcomp::ComponentVal { ty: wcomp::ERROR_CONTEXT, bits: h, .. };
    if n > 0 {
        for _ in n { inst.children.push(arg); }
        arg = wcomp::ComponentVal { ty: ty, first: 0, length: n, .. };
    }
    fn verify(value: wcomp::ComponentVal, first: u32) {
        check(value.ty == ty && value.length == n,"wrong type or length");
        for i in (if n == 0 { 1 } else { n }) {
            let item = if n == 0 { value } else { inst.children[value.first+i] };
            check(item.ty == wcomp::ERROR_CONTEXT && item.bits == (first as u64)+(i as u64),"wrong handle");
            let index = wcomp::object_index(inst, wcomp::HOST_CONTEXT_SCOPE, item.bits as u32, false);
            check(index >= 0,"missing context");
            let obj = inst.objects[index];
            check(inst.debug_bytes[obj.start..obj.start+obj.length] == "hello","debug message");
        }
    }
    fn echo(event: wcomp::ComponentHostCall, params: const wcomp::ComponentVal[:], out: wcomp::ComponentVal&) -> wcomp::ComponentError {
        check(event.id == 1 && params.len == 1,"unexpected host call");
        verify(params[0], 2);
        calls += 1;
        out = params[0];
        return wcomp::ComponentError {};
    }
    var result = wcomp::ComponentVal {};
    success(wcomp::call_interface(eng,s,inst,"","run",[arg],result) { event, params, out => echo(event,params,out) });
    check(calls == 1,"missing host call");
    success(wcomp::drop_object(inst, wcomp::HOST_CONTEXT_SCOPE, h, false));
    verify(result, if n == 2 { 4 } else { 3 });

    // The guest and host names can collide. Only the last clone should
    // release the shared message.
    check(inst.debug_bytes.len == 5, "retained a copy for every clone");
    let last = if n == 2 { 5 } else { 3 };
    for i in 2..last+1 { success(wcomp::drop_object(inst,wcomp::HOST_CONTEXT_SCOPE,i as u32,false)); }
    for i in 1..last { success(wcomp::drop_object(inst,0,i as u32,false)); }
    check(inst.live_handles == 0 && inst.debug_bytes.len == 0,"live clones after drop");
    if n == 2 {
        let handle, made = wcomp::new_object(inst, wcomp::HOST_CONTEXT_SCOPE, false, "still live");
        success(made);
        inst.children[0].bits = handle;
        inst.children[1].bits = h;
        let err = wcomp::call_interface(eng,s,inst,"","run",[arg],result) { event, params, out =>
            echo(event,params,out)
        };
        check(err.kind == wcomp::ComponentErrorKind.Resource && err.message == "invalid error-context handle 1", "stale context");
        check(calls == 1 && inst.live_handles == 1 && inst.transfers.len == 0, "partial clone rollback");
        success(wcomp::drop_object(inst,wcomp::HOST_CONTEXT_SCOPE,handle,false));
        check(inst.debug_bytes.len == 0, "retained rolled-back context");
    }
}

fn exercise(path: const u8[:], n: i64, native: bool, context: bool) {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var l = wcomp::ComponentLinker {};
    var bindings = wcomp::ComponentLinker {};
    var resources = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: resources, .. };
    var raw: u8[>..] = [];
    check(read_file(path, raw),path);
    let item = if n == 0 { wcomp::F64 } else if n == 1 { wcomp::U64 } else { 0 };
    var ty = wcomp::ERROR_CONTEXT;
    if context {
        if n > 0 {
            for _ in n { l.fields.push(wcomp::TypeField { ty: wcomp::ERROR_CONTEXT, .. }); }
            ty = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x6f, end: n, .. });
        }
    } else {
        let tag: u8 = if n == 0 { 0x6f } else if n == 1 { 0x72 } else { 0x6e };
        for i in (if n < 2 { 1 } else { n }) {
            var label: u8[>..] = [];
            if n == 1 { label.append("x"); }
            if n > 1 { format(label,"f",i); }
            let name = wcomp::save_name(l,label);
            l.fields.push(wcomp::TypeField { name: name, ty: item });
        }
        ty = wcomp::intern_type(l,wcomp::RuntimeType { tag: tag, end: l.fields.len, .. });
    }
    success(wcomp::linker_func(l,0,"echo",[ty],ty,1));
    var calls: i64 = 0;
    var c = wcomp::Component {};
    var imports = wcomp::ComponentLinker {};
    var plan = wcomp::ComponentPre { component: c, host: imports, .. };
    if native {
        var msg: u8[>..] = [];
        check(wwasi::load_trusted_component(eng,raw,wrt::ExecutionLimits {},false,plan,msg),msg);
        success(wcomp::prelink_component(eng,l,plan));
    } else {
        success(wcomp::prepare_component(eng,l,raw,plan));
    }
    success(wcomp::instantiate_prepared(eng,s,plan,inst) { event, params, out =>
        wcomp::link_error("unexpected start call")
    });
    check((inst.native_modules.len > 0) == native,"unexpected execution mode");
    if context {
        contexts(eng, s, inst, n, ty);
        if native { wcomp::release_native(inst); }
        print("passed context ",n);
        return;
    }
    let bits: u64 = if n == 0 { binary::bits_of_f64(-12.5) } else { 0xf0123456789abcde };
    var arg = wcomp::ComponentVal { ty: ty, first: 0, length: 1, .. };
    if n < 2 {
        inst.children.push(wcomp::ComponentVal { ty: item, bits: bits, .. });
    } else if n <= 32 {
        arg = wcomp::ComponentVal { ty: ty, bits: 4294967295, .. };
    } else {
        arg.length = (n+31)/32;
        for i in arg.length {
            inst.children.push(wcomp::ComponentVal { ty: wcomp::U32, bits: 4294967295-2*(i as u64), .. });
        }
    }
    fn verify(value: wcomp::ComponentVal) {
        check(value.ty == ty,"wrong type");
        if n < 2 {
            check(value.length == 1 && value.first >= 0,"missing child");
            let child = inst.children[value.first];
            check(child.ty == item && child.bits == bits,"wrong child");
        } else if n <= 32 { check(value.bits == (if n == 5 { 31 } else { 4294967295 }),"flags padding"); }
        else {
            check(value.length == (n+31)/32 && value.first >= 0,"wrong flag count");
            for i in value.length {
                let word = inst.children[value.first+i];
                let expected: u64 = if i+1 == value.length && n%32 == 1 { 1 } else { 4294967295-2*(i as u64) };
                check(word.ty == wcomp::U32 && word.bits == expected,"wide flag word");
            }
        }
    }
    fn echo(event: wcomp::ComponentHostCall, params: const wcomp::ComponentVal[:], out: wcomp::ComponentVal&) -> wcomp::ComponentError {
        check(event.id == 1 && params.len == 1,"unexpected host call");
        verify(params[0]);
        calls += 1;
        out = params[0];
        return wcomp::ComponentError {};
    }
    var result = wcomp::ComponentVal {};
    success(wcomp::call_interface(eng,s,inst,"","run",[arg],result) { event, params, out => echo(event,params,out) });
    check(calls == 1,"missing host call");
    verify(result);
    if native { wcomp::release_native(inst); }
    print("passed ",n);
}

fn main() {
    let a = args();
    let native = a[1] == "--allow-precompiled";
    let at = if native { 2 } else { 1 };
    let sizes: i64[8] = [0,1,5,32,64,65,512,513];
    check(a.len == at+sizes.len+3,"expected all component inputs");
    for i in sizes.len {
        exercise(a[at+i],sizes[i],native,false);
    }
    for i in 3 { exercise(a[at+sizes.len+i],i,native,true); }
}
