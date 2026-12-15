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
import component.channels;
import component.waitables;
import component.transfers;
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

// component_async.rs::remediation_per_instance_async_handle_isolation_type_checking_and_transfer
fn isolation() {
    var l = wcomp::ComponentLinker {};
    var resources = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: l, resources: resources, .. };
    l.fields.push(wcomp::TypeField { ty: wcomp::U32, .. });
    let ty = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x65, end: 1, .. });
    l.fields.push(wcomp::TypeField { ty: wcomp::STRING, .. });
    let other = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x65, first: 1, end: 2, .. });
    let i, created = wcomp::new_channel(inst, ty, 1);
    success(created);
    let r = inst.channels[i].reader;
    let w = inst.channels[i].writer;
    check(wcomp::find_channel(inst,ty,r,true,2) < 0, "foreign future");
    check(wcomp::find_channel(inst,other,r,true,1) < 0, "wrong payload");
    let _, bad = wcomp::transfer_reader(inst,other,r,1,2);
    check(bad.message == "future transfer: payload type mismatch (expected Some(String), handle has Some(U32))", "transfer diagnostic");
    let moved, e = wcomp::transfer_reader(inst,ty,r,1,2);
    success(e);
    wcomp::finish_transfers(inst,0,false);
    check(moved == r && wcomp::find_channel(inst,ty,r,true,1) < 0, "old reader retained");
    let writer = wcomp::find_channel(inst,ty,w,false,1);
    let reader = wcomp::find_channel(inst,ty,moved,true,2);
    check(writer == i && reader == i, "endpoint scope");
    let code, sent = wcomp::resolve_future(inst,writer,wcomp::ComponentVal { ty: wcomp::U32, bits: 555, .. });
    success(sent);
    let value, received = wcomp::take_future(inst,reader);
    success(received);
    check(code == 0 && value.ty == wcomp::U32 && value.bits == 555, "future delivery");
    wcomp::close_endpoint(inst,reader,true);
    wcomp::close_endpoint(inst,writer,false);
    check(inst.live_handles == 0, "future leak");
}

fn readers(eng: wrt::Engine&, s: wrt::Store&, inst: wcomp::ComponentInstance&, ty: i64) {
    let i, e = wcomp::new_channel(inst, ty, wcomp::HOST_CONTEXT_SCOPE);
    success(e);
    let r = inst.channels[i].reader;
    let w = inst.channels[i].writer;
    var calls: i64 = 0;
    var result = wcomp::ComponentVal {};
    let arg = wcomp::ComponentVal { ty: ty, bits: r, .. };
    fn echo(ev: wcomp::ComponentHostCall, args: const wcomp::ComponentVal[:], out: wcomp::ComponentVal&) -> wcomp::ComponentError {
        calls += 1;
        check(ev.id == 1 && args.len == 1 && args[0].ty == ty, "unexpected call");
        check(args[0].bits == 3, "missing transfer to echo");
        out = args[0];
        return wcomp::ComponentError {};
    }
    inst.limits.max_resource_handles = 2;
    success(wcomp::call_interface(eng,s,inst,"","run",[arg],result) { ev, args, out => echo(ev,args,out) });
    check(calls == 1 && result.ty == ty && result.bits == 4, "missing return transfer");
    check(inst.live_handles == 2 && inst.channels[i].writer == w && inst.channels[i].reader == 4, "endpoints");
    let err = wcomp::call_interface(eng,s,inst,"","run",[arg],result) { ev, args, out => echo(ev,args,out) };
    check(err.kind == wcomp::ComponentErrorKind.Resource && calls == 1, "stale readable");
    inst.limits.max_resource_handles = 8;
    let scope = wcomp::HOST_CONTEXT_SCOPE;
    let set, created = wcomp::new_object(inst,scope,true,"");
    success(created);
    success(wcomp::join_waitable(inst,scope,4,set));
    let _, joined = wcomp::transfer_reader(inst,ty,4,scope,0);
    check(joined.kind == wcomp::ComponentErrorKind.Resource, "moved joined reader");
    success(wcomp::join_waitable(inst,scope,4,0));
    inst.channels[i].read.pending = true;
    let _, pending = wcomp::transfer_reader(inst,ty,4,scope,0);
    check(pending.kind == wcomp::ComponentErrorKind.Resource, "moved blocked reader");
    inst.channels[i].read.pending = false;

    // A completed read can leave a notification behind. Transfer and
    // roll it back with a numerically identical handle in a peer.
    let code: u32 = if inst.bindings.types[ty-128].tag == 0x65 { 4 } else { 2 };
    for peer in [scope, 42] {
        wcomp::enqueue_event(inst,wcomp::WaitEvent { scope: peer, handle: 4, code: code, .. });
    }
    let id, moved = wcomp::transfer_reader(inst,ty,4,scope,0);
    success(moved);
    check(inst.events.len == 2 && inst.events[0].scope == 0 && inst.events[0].handle == id, "undelivered event");
    wcomp::finish_transfers(inst,0,true);
    success(wcomp::join_waitable(inst,scope,4,set));
    let ev, polled = wcomp::next_event(s,inst,set,false,scope);
    success(polled);
    check(ev.code == code && ev.handle == 4 && inst.events.len == 1 && inst.events[0].scope == 42, "event rollback");
    success(wcomp::join_waitable(inst,scope,4,0));
    success(wcomp::drop_object(inst,scope,set,true));
    wcomp::close_endpoint(inst,i,true);
    wcomp::close_endpoint(inst,i,false);
    check(inst.live_handles == 0, "leaked endpoint");
}

enum Guest { Aggregate, Context, Reader, Payload }

fn exercise(path: const u8[:], n: i64, native: bool, guest: Guest) {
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
    if guest == Guest.Reader {
        l.fields.push(wcomp::TypeField { ty: wcomp::U32, .. });
        ty = wcomp::intern_type(l, wcomp::RuntimeType { tag: if n == 0 { 0x65 } else { 0x66 }, end: 1, .. });
    } else if guest == Guest.Context {
        if n > 0 {
            for _ in n { l.fields.push(wcomp::TypeField { ty: wcomp::ERROR_CONTEXT, .. }); }
            ty = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x6f, end: n, .. });
        }
    } else if guest == Guest.Aggregate {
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
    if guest != Guest.Payload { success(wcomp::linker_func(l,0,"echo",[ty],ty,1)); }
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
    if guest == Guest.Payload {
        var received = wcomp::ComponentVal {};
        let unit: wcomp::ComponentVal[0] = [];
        for _ in 2 {
            success(wcomp::call_interface(eng,s,inst,"","run",unit,received) { event, params, out =>
                wcomp::link_error("unexpected import")
            });
            let expected: u64 = if n < 2 { 64 } else { 0x64636261 };
            check(received.ty == wcomp::U32 && received.bits == expected,"future payload");
            check(inst.live_handles == 0 && inst.buffered_items == 0 && inst.events.len == 0,"future handles");
            check(inst.future_values.len == 0 && inst.future_bytes.len == 0 && inst.bytes.len == 0 &&
                  inst.children.len == 0,"retained future data");
        }
        if native { wcomp::release_native(inst); }
        print("passed payload ",n);
        return;
    }
    if guest == Guest.Context || guest == Guest.Reader {
        if guest == Guest.Reader { readers(eng, s, inst, ty); }
        else { contexts(eng, s, inst, n, ty); }
        if native { wcomp::release_native(inst); }
        if guest == Guest.Reader { print("passed ", if n == 0 { "future" } else { "stream" }); }
        else { print("passed context ",n); }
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
    isolation();
    let a = args();
    let native = a[1] == "--allow-precompiled";
    let at = if native { 2 } else { 1 };
    let sizes: i64[8] = [0,1,5,32,64,65,512,513];
    check(a.len == at+sizes.len+3+2+8,"expected all component inputs");
    for i in sizes.len {
        exercise(a[at+i],sizes[i],native,Guest.Aggregate);
    }
    let extra = at+sizes.len;
    for i in 3 { exercise(a[extra+i],i,native,Guest.Context); }
    for i in 2 { exercise(a[extra+3+i],i,native,Guest.Reader); }
    for i in 8 { exercise(a[extra+5+i],i,native,Guest.Payload); }
}
