import std;
import os;
import types.error;
import types.types;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.invoke;
import runtime.links;
import runtime.linker;
import runtime.compact;
import runtime.compact_calls;
import runtime.compact_indirect;

fn expect(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

// Bind the same compiled consumer against different guest exports in
// one Store. Exercise the resolved target and the ordinary guest call.
fn consumers(eng: wrt::Engine&, s: wrt::Store&, id: i64, path: const u8[:]) {
    var sibling: u8[>..] = [];
    format(sibling,path[..path.len-"provider-distinct.wasm".len],"import-consumer.wasm");
    var bytes: u8[>..] = [];
    assert(read_file(sibling,bytes));
    let m,ec = wrt::engine_compile_module(eng,bytes);
    expect(ec);
    var first = wrt::CompactBindings {};
    for i in 2 {
        var l = wrt::Linker {};
        wrt::linker_init(l,eng);
        let x,ex = wrt::store_export_handle(s,id,if i == 0 { "f10" } else { "f20" });
        expect(ex);
        expect(wrt::linker_define(l,"env","f",x));
        let inst,ei = wrt::linker_instantiate(l,eng,s,m);
        expect(ei);
        var plan = wrt::CompactBindings {};
        assert(wrt::prepare_compact_bindings(eng,s,m,inst,plan));
        if i == 0 { assert(wrt::prepare_compact_bindings(eng,s,m,inst,first)); }
        else {
            let _,_,bad = wrt::resolve_compact_binding(eng,s,first,inst,0);
            assert(bad.kind == wtype::ErrorKind.Trap);
        }
        for j in 2 {
            let f,n,e = wrt::resolve_compact_binding(eng,s,plan,inst,j as u32);
            expect(e);
            assert(n == 1 && (j == 1 || f.addr == x.addr));
            let out = wrt::invoke_handle(eng,s,f,[wtype::val_i32(7)]);
            expect(out.err);
            assert(out.results_len == 1 && s.last_results[out.results_start] == wtype::val_i32(if i == 0 { 17 } else { 27 }));
        }
    }
}

fn provider(eng: wrt::Engine&, s: wrt::Store&, inst: wrt::InstanceHandle, m: wrt::ModuleHandle,
        plan: wrt::CompactBindings&, input: const u8[:]) {
    let second,e = wrt::engine_compile_module(eng,input);
    expect(e);
    let original = plan.entries[0];
    for i in 7 {
        var b = original;
        if i == 0 { b.target.function = plan.entries[1].target.function; }
        if i == 1 { b.target.actual.index = 999; }
        if i == 2 { b.expected.index = 999; }
        if i == 3 { b.target.params += 1; }
        if i == 4 { b.target.results += 1; }
        if i == 5 { b.target.host = true; }
        if i == 6 { b = wrt::CompactBinding {}; }
        plan.entries[0] = b;
        let _,_,bad = wrt::resolve_compact_binding(eng,s,plan,inst,0);
        assert(bad.kind == wtype::ErrorKind.Trap);
        if i == 0 { assert(bad.msg == "compact call target identity"); }
        else if i == 2 { assert(bad.msg == "compact call expected signature identity"); }
        else if i == 6 { assert(bad.msg == "missing compact call binding"); }
        else { assert(bad.msg == "compact call binding signature"); }
    }
    plan.entries[0] = original;
    var other = wrt::Store {};
    wrt::store_init(other,eng);
    let _,_,foreign = wrt::resolve_compact_binding(eng,other,plan,inst,0);
    assert(foreign.msg == "compact call binding identity");
    s.instances[inst.index].mod_id = second.index;
    let _,_,source = wrt::resolve_compact_binding(eng,s,plan,inst,0);
    assert(source.msg == "compact call binding identity");
    s.instances[inst.index].mod_id = m.index;
    let old = original.target.function;
    var record = s.funcs[old.addr];
    s.funcs.clear();
    let _,_,removed = wrt::resolve_compact_binding(eng,s,plan,inst,0);
    assert(removed.kind == wtype::ErrorKind.Host);
    record.generation += 1;
    s.funcs.push(record);
    let _,_,reused = wrt::resolve_compact_binding(eng,s,plan,inst,0);
    assert(reused.kind == wtype::ErrorKind.Host);
    let out = wrt::invoke_handle(eng,s,old,[wtype::val_i32(7)]);
    assert(out.err.kind == wtype::ErrorKind.Host);
    s.funcs.clear();
    let _,_,retired = wrt::resolve_compact_binding(eng,s,plan,inst,0);
    assert(retired.kind == wtype::ErrorKind.Host);
    s.instances[inst.index].funcs_len = 1;
    assert(!wrt::prepare_compact_bindings(eng,s,m,inst,plan));
    assert(plan.entries.len == 0);
}

fn sites(eng: wrt::Engine&, s: wrt::Store&, m: wrt::ModuleHandle, cache: wrt::CompactSites&, input: const u8[:]) {
    let second,e = wrt::engine_compile_module(eng,input);
    expect(e);
    let a = wrt::func_handle(s,0);
    let key = wrt::CompactSiteKey {3,1,0x11,0};
    assert(wrt::prepare_compact_sites(eng,s,m,cache) && cache.sites.len == 2);
    let first = cache.sites[0];
    for i in 8 {
        var k = key;
        if i == 1 { cache.store += 1; }
        if i == 2 { k.opcode = 0x13; }
        if i == 3 { k.type_index = 1; }
        if i == 4 { cache.sites[0].expected.index = 999; }
        if i == 5 { cache.sites[0].next = 2; }
        if i == 6 { cache.work = wrt::COMPACT_WORK+1; }
        if i == 7 { cache.bytes = wrt::COMPACT_BYTES+1; }
        let _,_,bad = wrt::compact_indirect_compatible(eng,s,cache,if i == 0 { second } else { m },k,a);
        assert(bad.kind == wtype::ErrorKind.Trap);
        if i >= 2 && i <= 5 { assert(bad.msg == "compact indirect cache source signature"); }
        else { assert(bad.msg == "compact indirect cache identity"); }
        assert(wrt::prepare_compact_sites(eng,s,m,cache));
    }
    for i in 4 {
        var t = wrt::compact_target(eng,s,a);
        if i == 0 { t.params += 1; }
        if i == 1 { t.results += 1; }
        if i == 2 { t.host = true; }
        if i == 3 { t.actual.index = 999; }
        cache.sites[0] = first;
        cache.sites[0].entries[0] = t;
        let ok,how,err = wrt::compact_indirect_compatible(eng,s,cache,m,key,a);
        expect(err);
        assert(ok && how == wrt::CompactLookup.Miss);
    }
    cache.sites[0] = first;
    wrt::reset_performance_counters(s);
    for i in 9 {
        let f = wrt::func_handle(s,(i%3) as u32);
        let ok,how,err = wrt::compact_indirect_compatible(eng,s,cache,m,key,f);
        expect(err);
        assert(ok && how == wrt::CompactLookup.Miss && cache.sites[0].next == (i+1)%2);
        let hit,again,eh = wrt::compact_indirect_compatible(eng,s,cache,m,key,f);
        expect(eh);
        assert(hit && again == wrt::CompactLookup.Hit && cache.sites.len == 2);
    }
    let c = wrt::performance_counters(s);
    assert(c.compact_indirect_evictions == 7 && c.compact_indirect_misses == 9 && c.compact_indirect_hits == 9);
    for body in [4,99] {
        let k = wrt::CompactSiteKey {body,1,0x11,0};
        let ok,how,err = wrt::compact_indirect_compatible(eng,s,cache,m,k,a);
        expect(err);
        assert(ok && how == (if body == 4 { wrt::CompactLookup.Miss } else { wrt::CompactLookup.Declined }));
    }
    let _,_,ea = wrt::compact_indirect_compatible(eng,s,cache,m,key,a);
    expect(ea);
    var removed = s.funcs[0];
    s.funcs.clear();
    let _,_,stale = wrt::compact_indirect_compatible(eng,s,cache,m,key,a);
    assert(stale.kind == wtype::ErrorKind.Host);
    removed.generation += 1;
    s.funcs.push(removed);
    let fresh = wrt::func_handle(s,0);
    let ok,miss,ef = wrt::compact_indirect_compatible(eng,s,cache,m,key,fresh);
    expect(ef);
    assert(ok && miss == wrt::CompactLookup.Miss);
    let addr,ew = wrt::store_create_host_func(eng,s,0,0,[wtype::vt_i64()],[wtype::vt_i32()]);
    expect(ew);
    let before = cache.sites[0];
    for i in 2 {
        let accepted,how,err = wrt::compact_indirect_compatible(eng,s,cache,m,key,wrt::func_handle(s,addr));
        expect(err);
        assert(!accepted && how == wrt::CompactLookup.Miss && cache.sites[0] == before);
    }
    var foreign = fresh;
    foreign.store += 1;
    let _,_,bad = wrt::compact_indirect_compatible(eng,s,cache,m,key,foreign);
    assert(bad.kind == wtype::ErrorKind.Host && wrt::performance_counters(s).compact_indirect_hits == 9);
}

fn linked(eng: wrt::Engine&, s: wrt::Store&, m: wrt::ModuleHandle, cache: wrt::CompactSites&,
          peak: i64, input: const u8[:], path: const u8[:], line: u8[>..]&) {
    let me = eng.modules[m.index];
    for imp in eng.pool.imports[me.imports_start..me.imports_start+me.imports_len] {
        let f,e = wrt::store_create_module_host_func(eng,s,m,imp.type_idx,0,0);
        expect(e);
        wrt::store_define_link(s,wrt::eng_mod_slice(eng,m.index,imp.module_span),wrt::eng_mod_slice(eng,m.index,imp.name_span),
            wrt::ExternVal {kind:wtype::ExternalKind.Func,addr:f});
    }
    let id,ei = wrt::instantiate_module(eng,s,m);
    expect(ei);
    let inst = wrt::instance_handle(s,id);
    var plan = wrt::CompactBindings {};
    assert(wrt::prepare_compact_bindings(eng,s,m,inst,plan));
    let work = plan.work;
    let bytes = plan.retained_bytes+peak;
    assert(!wrt::prepare_compact_bindings(eng,s,m,inst,plan,work-1,bytes));
    assert(plan.entries.len == 0 && plan.instance.store == 0);
    assert(!wrt::prepare_compact_bindings(eng,s,m,inst,plan,work,bytes-1));
    assert(!wrt::prepare_compact_bindings(eng,s,m,inst,plan,work,bytes-peak));
    assert(plan.entries.len == 0 && plan.source.pool == 0);
    assert(wrt::prepare_compact_bindings(eng,s,m,inst,plan,work,bytes));
    format(line," ",work," ",plan.retained_bytes);
    let n = plan.entries.len;
    for b,i in plan.entries {
        let f,params,e = wrt::resolve_compact_binding(eng,s,plan,inst,i as u32);
        if b.target.function.store == 0 {
            assert(e.msg == "missing compact call binding");
            format(line," -");
        } else {
            expect(e);
            assert(f == wrt::func_handle(s,wrt::store_inst_func(s,id,i as u32)));
            format(line," ",b.type_index,".",params,".",b.target.results,".",if b.target.host { 1 } else { 0 });
        }
    }
    format(line," |");
    wrt::reset_performance_counters(s);
    for j in cache.sites.len {
        let key = cache.sites[j].key;
        for i in 2*n {
            let index = if i < n { i } else { 2*n-1-i };
            let f = wrt::func_handle(s,wrt::store_inst_func(s,id,index as u32));
            for repeat in 2 {
                let ok,how,e = wrt::compact_indirect_compatible(eng,s,cache,m,key,f);
                expect(e);
                assert(how != wrt::CompactLookup.Declined);
                line.push(if !ok { 'N' } else if how == wrt::CompactLookup.Hit { 'H' } else { 'M' });
            }
        }
    }
    let c = wrt::performance_counters(s);
    format(line," ",c.compact_indirect_hits," ",c.compact_indirect_misses," ",c.compact_indirect_evictions);
    if ends_with(path,"/p041/provider-distinct.wasm") {
        consumers(eng,s,id,path);
        provider(eng,s,inst,m,plan,input);
    }
    if ends_with(path,"/p042/table-mutations.wasm") { sites(eng,s,m,cache,input); }
}

fn main() {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool:pool,..};
    var cfg = wtype::config_all_phase3();
    cfg.limits.max_locals = 70001;
    expect(wrt::engine_init(eng,cfg));
    let argv = args();
    for i in 1..argv.len {
        let path = argv[i];
        var input: u8[>..] = [];
        assert(read_file(path,input));
        let m,e = wrt::engine_compile_module(eng,input);
        expect(e);
        var s = wrt::Store {};
        wrt::store_init(s,eng);
        var line: u8[>..] = [];
        var types = wrt::CompactCallTypes {};
        if wrt::prepare_compact_call_types(eng,m,types) {
            let work = types.work;
            let bytes = types.bytes;
            if work > 0 { assert(!wrt::prepare_compact_call_types(eng,m,types,work-1,bytes)); }
            assert(!wrt::prepare_compact_call_types(eng,m,types,work,bytes-1));
            assert(types.entries.len == 0);
            assert(wrt::prepare_compact_call_types(eng,m,types,work,bytes));
            format(line,work," ",bytes);
            for t in types.entries { format(line," ",t.index,".",if t.numeric { 1 } else { 0 }); }
        } else { format(line,"-"); }
        format(line," |");
        var cache = wrt::CompactSites {};
        if wrt::prepare_compact_sites(eng,s,m,cache) {
            let work = cache.work;
            let bytes = cache.bytes;
            assert(!wrt::prepare_compact_sites(eng,s,m,cache,work-1,bytes));
            assert(!wrt::prepare_compact_sites(eng,s,m,cache,work,bytes-1));
            assert(cache.sites.len == 0 && cache.store == 0);
            assert(wrt::prepare_compact_sites(eng,s,m,cache,work,bytes));
            format(line," ",work," ",bytes);
            for site in cache.sites {
                let k = site.key;
                format(line," ",k.body,".",k.pc,".",k.opcode,".",k.type_index);
            }
        }
        format(line," |");
        if (find(path,"/p041/") >= 0 || find(path,"/p042/") >= 0) &&
            !ends_with(path,"/start-failure.wasm") && !ends_with(path,"/table-alias-consumer.wasm") {
            linked(eng,s,m,cache,types.bytes,input,path,line);
        }
        print(line);
    }
}
