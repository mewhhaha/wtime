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

fn u32_value(n: u64) -> wcomp::ComponentVal {
    return wcomp::ComponentVal { ty: wcomp::U32, bits: n, .. };
}

fn main() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    let a = args();
    check(a.len == 4,"expected wrapper, host name and mode");
    let path = a[1];
    let sync = a[2] == "bonus";
    let native = a[3] == "native";
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var raw: u8[>..] = [];
    check(read_file(path, raw), "missing async fixture");
    var l = wcomp::ComponentLinker {};
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    let group = wcomp::linker_instance(l,0,if sync { "demo:host/async@0.1.0" } else { "demo:async/host@0.1.0" });
    success(wcomp::linker_func(l,group,a[2],[wcomp::U32],wcomp::U32,1,!sync,["x"]));
    var yields: i64 = 0;
    var fault = false;
    var cancelled = false;
    var abort = false;
    let limit: i64 = if sync { 3 } else { 2 };
    let n: u64 = if sync { 9 } else { 5 };
    fn host(event: wcomp::ComponentHostCall, params: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
        check(event.id == 1 && params.len == 1 && params[0].bits == n,"wrong argument");
        check(event.poll == yields && (yields == 0 || event.token == 73),"poll state lost");
        if abort { cancelled = true; return wcomp::ComponentError {}; }
        if fault && yields == 1 { return wcomp::canon_error("bonus failure"); }
        if yields < limit {
            yields += 1;
            result.pending = true;
            result.bits = 73;
        } else { result = u32_value(n*(if sync { 2 } else { 4 })); }
        return wcomp::ComponentError {};
    }
    var linked = wcomp::ComponentError {};
    var c = wcomp::Component {};
    var imports = wcomp::ComponentLinker {};
    var plan = wcomp::ComponentPre { component: c, host: imports, .. };
    if native {
        var msg: u8[>..] = [];
        check(wwasi::load_trusted_component(eng,raw,s.budget,false,plan,msg),msg);
        linked = wcomp::prelink_component(eng,l,plan);
    } else {
        linked = wcomp::prepare_component(eng,l,raw,plan);
    }
    if linked.kind == wcomp::ComponentErrorKind.None {
        linked = wcomp::instantiate_prepared(eng,s,plan,inst) { event, params, out => host(event,params,out) };
        check((inst.native_modules.len > 0) == native,"unexpected execution mode");
    }
    success(linked);
    var result = wcomp::ComponentVal {};
    let interface = if sync { "demo:pipe/api@0.1.0" } else { "demo:async/entry@0.1.0" };
    let method = if sync { "op" } else { "run" };
    // One callback YIELD in the async chain adds a turn to its two host yields.
    fn attempt(pass: i64) {
        var turns: i64 = 0;
        yields = 0;
        fault = pass == 2;
        var error = wcomp::ComponentError {};
        for _ in 12 {
            abort = pass == 1 && yields == 1;
            s.cancelled = abort;
            let due, err = wcomp::poll_lift(eng,s,inst,interface,method,[u32_value(n)],result,sync,host);
            error = err;
            if due < 0 { break; }
            success(err);
            turns += 1;
        }
        s.cancelled = false;
        if pass == 1 {
            check(cancelled && error.message == "execution cancelled","cancellation failed");
        } else if fault {
            check(error.message == "bonus failure","lost child error");
        } else {
            success(error);
            check(result.ty == wcomp::U32 && result.bits == (if sync { 35 } else { 127 }),"wrong result");
            check(yields == limit && turns == 3,"suspension count");
        }
        check(!inst.parked && inst.tasks.len == 0 && inst.arguments.len == 0 && inst.parents.len == 0 &&
            inst.native_depth == 0 && !inst.native_poll.waiting && inst.transfers.len == 0 && inst.native_active == -1 &&
            s.stack.len == 0 && s.locals.len == 0 && s.frames.len == 0 && s.labels.len == 0,"parked frames leaked");
    }
    for pass in 4 { attempt(pass); }
    print(a[2]," result=",result.bits," yields=",yields," cancellation, trap and reuse passed");
}
