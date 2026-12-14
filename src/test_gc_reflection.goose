import std;
import os;
import types.types;
import types.features;
import types.error;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.invoke;
import runtime.gc;
import runtime.host;
import runtime.host_gc;
import runtime.externals;

fn ok(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

fn inspect(s: const wrt::Store&, name: const u8[:], v: wtype::Value) {
    var line: u8[>..] = [];
    format(line,name," ");
    let id,found,e = wrt::extern_identity(s,v);
    if !wtype::err_is_ok(e) { wtype::format_error(line,e); }
    else if found { format(line,id); }
    else { line.append("-"); }
    let kinds: wtype::HeapKind[16] = [wtype::HeapKind.Func,wtype::HeapKind.Extern,wtype::HeapKind.Any,wtype::HeapKind.Eq,
        wtype::HeapKind.I31,wtype::HeapKind.Struct,wtype::HeapKind.Array,wtype::HeapKind.None,
        wtype::HeapKind.NoFunc,wtype::HeapKind.NoExtern,wtype::HeapKind.Exn,wtype::HeapKind.NoExn,
        wtype::HeapKind.Cont,wtype::HeapKind.NoCont,wtype::HeapKind.Defined,wtype::HeapKind.ExactDefined];
    for k in kinds {
        let matched,err = wrt::reference_matches(s,v,wtype::HeapType {kind:k,..});
        if wtype::err_is_ok(err) { format(line," ",matched as u8); }
        else {
            line.append(" [");
            wtype::format_error(line,err);
            line.append("]");
        }
    }
    print(line);
}

fn main() {
    var bytes: u8[>..] = [];
    assert(read_file(args()[1],bytes));
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    ok(wrt::engine_init(eng,wtype::config_default()));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var foreign = wrt::Store {};
    wrt::store_init(foreign,eng);
    let m,ec = wrt::engine_compile_module(eng,bytes);
    ok(ec);
    let i,ei = wrt::instantiate_module(eng,s,m);
    ok(ei);
    fn invoke(name: const u8[:], argv: const wtype::Value[:]) -> wrt::RunOutcome {
        let f,e = wrt::store_export_func(s,i,name);
        ok(e);
        return wrt::invoke_handle(eng,s,f,argv);
    }
    fn run(name: const u8[:], argv: const wtype::Value[:]) -> wtype::Value {
        let out = invoke(name,argv);
        ok(out.err);
        assert(out.kind == wrt::OutcomeKind.Returned && out.results_len == 1);
        return s.last_results[out.results_start];
    }
    let empty: wtype::Value[0] = [];
    let f,ef = wrt::store_export_func(s,i,"struct");
    ok(ef);
    let func = wtype::val_ref(wrt::store_func_ref(s,f.addr));
    let st = run("struct",empty);
    var root,er = wrt::gc_root(s,st.ref_val);
    ok(er);
    wrt::release_published(s,[st]);
    let first,e1 = wrt::store_collect(s);
    ok(e1);
    assert(first.live == 1);
    let raw,e2 = wrt::root_ref(s,root);
    ok(e2);
    assert(raw == st.ref_val);
    assert(run("read",[st]) == wtype::val_i32(-1));
    let arr = run("array",empty);
    assert(run("index",[arr,wtype::val_i32(2)]) == wtype::val_i32(2));
    let bad = invoke("index",[arr,wtype::val_i32(3)]);
    print("index ",wtype::error_kind_name(bad.err.kind)," ",bad.err.trap_code," ",bad.err.msg);
    let traps: const u8[:][13] = ["bad-set","bad-fill","bad-src","bad-dst","bad-init","bad-data",
        "bad-elem","null-len","null-get","null-field","null-i31","null-desc","bad-cast"];
    for name,j in traps {
        let failed = if j < 6 { invoke(name,[arr]) } else { invoke(name,empty) };
        print(name," ",wtype::error_kind_name(failed.err.kind)," ",failed.err.trap_code," ",failed.err.msg);
    }
    assert(run("index",[arr,wtype::val_i32(2)]) == wtype::val_i32(2));
    let v = run("i31",empty);
    var token,etok = wrt::root_value(s,wtype::val_i32(-42));
    ok(etok);
    var clone,ecopy = wrt::clone_root(s,token);
    ok(ecopy);
    ok(wrt::release_root(s,token));
    let held,eheld = wrt::rooted_value(s,clone);
    ok(eheld);
    assert(held == wtype::val_i32(-42));
    let _,wrong = wrt::rooted_value(foreign,clone);
    assert(wrong.kind == wtype::ErrorKind.Host);
    let expired = clone;
    ok(wrt::release_root(s,clone));
    let _,stale = wrt::rooted_value(s,expired);
    assert(stale.kind == wtype::ErrorKind.Host);
    assert(run("signed",[v]) == wtype::val_i32(-1));
    assert(run("unsigned",[v]) == wtype::val_i32(2147483647));
    let ext,ee = wrt::create_extern_ref(s,37);
    ok(ee);
    let internal = run("internal",[ext]);
    assert(run("external",[internal]) == ext);
    let external = run("external",[st]);
    let number = run("external",[v]);
    let one = run("descriptor",empty);
    let obj = run("object",[one]);
    let two = run("descriptor",empty);
    assert(one != two);
    var other = one.ref_val;
    other.owner = foreign.store_id;
    assert(!wrt::descriptor_matches(s,obj.ref_val,other));
    assert(run("get",[obj]) == one);
    assert(run("cast",[obj,one]) == obj);
    let fail = invoke("cast",[obj,two]);
    print("cast ",wtype::error_kind_name(fail.err.kind)," ",fail.err.trap_code," ",fail.err.msg);
    let types: wtype::ValType[0] = [];
    let tag,et = wrt::store_create_tag(s,types,types);
    ok(et);
    let exception,exerr = wrt::store_create_exception(eng,s,tag,empty);
    ok(exerr);
    let ex = wtype::val_ref(exception);
    let names: const u8[:][13] = ["scalar","null","func","struct","array","i31","host",
        "internal","external","number","exn","descriptor","object"];
    let nullval = wtype::val_ref(wtype::ref_null(wtype::heap_abstract(wtype::HeapKind.Any)));
    let values = [wtype::val_i32(3),nullval,func,st,arr,v,ext,internal,external,number,ex,one,obj];
    for x,j in values {
        inspect(s,names[j],x);
        inspect(foreign,names[j],x);
    }
    ok(wrt::release_root(s,root));
    wrt::release_published(s,[ex,arr,external,ext,ext,internal,one,one,two,obj,obj]);
    let stats,e3 = wrt::store_collect(s);
    ok(e3);
    print("collected ",stats.live," ",stats.reclaimed," ",s.gc_bytes);
    assert(!wrt::descriptor_matches(s,obj.ref_val,one.ref_val));
    for x in [st,arr,external,ext,internal,ex] { inspect(s,"stale",x); }
}
