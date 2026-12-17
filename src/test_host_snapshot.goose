// Port of wave2_runtime::direct_to_old_los_bypasses_nursery_and_roundtrips_snapshot.
// The Rust test supplies its own snapshot and consumes the one written here.
import std;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.host_gc;
import runtime.gc;
import runtime.packed;
import runtime.host_snapshot;
import runtime.digest;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print("host snapshot: ",label); exit(1); }
}

fn expect(e: wtype::Error, label: const u8[:]) {
    if !wtype::err_is_ok(e) { print("host snapshot: ",label," ",e.msg); exit(1); }
}

fn main() {
    let argv = args();
    check(argv.len == 5,"expected output and input paths for both snapshots");
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    expect(wrt::engine_init(eng,wtype::config_all_phase3()),"engine");
    // Match the Rust engine's type registration order.
    let m,e = wrt::engine_compile_module(eng,[0,97,115,109,1,0,0,0,1,11,3,94,120,1,95,1,127,1,94,110,1]);
    expect(e,"layouts");
    let bytes,eb = wrt::gc_layout(eng,m,0);
    let record,er = wrt::gc_layout(eng,m,1);
    let array,ea = wrt::gc_layout(eng,m,2);
    expect(eb,"packed array");
    expect(er,"struct");
    expect(ea,"reference array");
    let size: i64 = 1024*1024;
    fn verify(store: wrt::Store&, t: wrt::RootToken) -> u32 {
        let o,eo = wrt::rooted_object(eng,store,t);
        expect(eo,"large object");
        check(o.fields_len == size && o.byte_handle != 0 && (o.byte_handle&wrt::BYTE_YOUNG) == 0,"old array");
        let a,first = wrt::host_field(eng,store,t,0);
        let b,last = wrt::host_field(eng,store,t,size-1);
        expect(first,"first byte");
        expect(last,"last byte");
        check(a.lo == 0x42 && b.lo == 0x42,"large object data");
        return o.byte_handle;
    }
    fn check_edge(store: wrt::Store&, t: wrt::RootToken) {
        let elem,get = wrt::host_field(eng,store,t,4999);
        expect(get,"last reference");
        let child,root = wrt::gc_root(store,elem.ref_val);
        expect(root,"root field");
        let v,read = wrt::host_field(eng,store,child,0);
        expect(read,"struct field");
        check(v.lo == 777,"retained child");
        expect(wrt::release_root(store,child),"release child");
    }
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    expect(wrt::set_host_nursery(s,128*1024),"nursery");
    var held = wrt::RootScope {};
    let big,alloc = wrt::scope_i8_fill(eng,s,held,bytes,size,0x42);
    expect(alloc,"large allocation");
    check(s.host_nursery_limit == 128*1024 && s.host_nursery_used == 0 && s.gc_bytes >= size,"bypass nursery");
    let raw = verify(s,big);
    let _,major = wrt::store_collect(s);
    expect(major,"major GC");
    check(verify(s,big) == raw,"pinned handle");
    var scope = wrt::RootScope {};
    let child,make = wrt::scope_object(eng,s,scope,record,[wtype::val_i32(777)]);
    expect(make,"young struct");
    let r,ref_err = wrt::root_ref(s,child);
    expect(ref_err,"young reference");
    var refs: wtype::Value[>..] = [];
    refs.resize(5000,wtype::val_ref(r));
    let arr,fill = wrt::scope_object(eng,s,scope,array,refs);
    expect(fill,"array of references");
    let owned,keep = wrt::clone_root(s,arr);
    expect(keep,"own array");
    expect(wrt::close_roots(s,scope),"close scope");
    let before = s.gc_minor_count;
    let majors = s.gc_major_count;
    for i in 32 {
        let _,temp = wrt::scope_i8_fill(eng,s,scope,bytes,8192,1);
        expect(temp,"churn");
        expect(wrt::close_roots(s,scope),"discard temporary");
    }
    check(s.gc_minor_count > before && s.gc_major_count == majors,"minor collections");
    check_edge(s,owned);

    fn restore(input: const u8[:], extra: bool) {
        var fresh = wrt::Store {};
        wrt::store_init(fresh,eng);
        var roots: wrt::RootToken[>..] = [];
        expect(wrt::restore_host_roots(eng,m,fresh,input,roots),"restore");
        check(roots.len == (if extra { 2 } else { 1 }),"root count");
        let _ = verify(fresh,roots[0]);
        if extra { check_edge(fresh,roots[1]); }
        let _,gc = wrt::store_collect(fresh);
        expect(gc,"restored GC");
        let _ = verify(fresh,roots[0]);
        if extra { check_edge(fresh,roots[1]); }
    }
    var data: u8[>..] = [];
    expect(wrt::capture_host_roots(eng,m,s,[big],data),"capture");
    check(write_file(argv[1],data),"write snapshot");
    restore(data,false);
    var recorded: u8[>..] = [];
    check(read_file(argv[2],recorded),"read snapshot");
    restore(recorded,false);
    let cycle,lookup = wrt::root_ref(s,owned);
    expect(lookup,"self reference");
    expect(wrt::host_set_field(eng,s,owned,0,wtype::val_ref(cycle)),"self cycle");
    expect(wrt::host_set_field(eng,s,owned,1,wtype::val_ref(wtype::ref_i31(0x7fffffff))),"i31");
    var graph: u8[>..] = [];
    expect(wrt::capture_host_roots(eng,m,s,[big,owned],graph),"capture graph");
    restore(graph,true);
    check(write_file(argv[3],graph),"write graph");
    var recorded_graph: u8[>..] = [];
    check(read_file(argv[4],recorded_graph),"read graph");
    restore(recorded_graph,true);

    var empty = wrt::Store {};
    wrt::store_init(empty,eng);
    var out: wrt::RootToken[>..] = [];
    fn reject(bad: const u8[:]) {
        let err = wrt::restore_host_roots(eng,m,empty,bad,out);
        check(!wtype::err_is_ok(err) && empty.gc_objs.len == 0 && out.len == 0,"reject before mutation");
    }
    data[data.len-48] = 1; // Interior pointer, even with a valid digest.
    reject(data);
    var signed: u8[>..] = [];
    signed.append(data[..data.len-32]);
    wrt::sha256(data[..data.len-32],signed);
    reject(signed);
}
