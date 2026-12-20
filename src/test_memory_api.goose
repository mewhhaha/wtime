import std;
import binary;
import runtime.gc;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.invoke;
import runtime.linker;
import runtime.exec;
import runtime.host;
import runtime.memory_views;

fn require(ok: bool, label: const u8[:]) {
    if !ok { print("failed: ",label); exit(1); }
}

fn expect(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

fn compile(eng: wrt::Engine&, label: const u8[:]) -> wrt::ModuleHandle {
    var path: u8[>..] = [];
    format(path,args()[1],"/",label,".wasm");
    var bytes: u8[>..] = [];
    require(read_file(path,bytes),label);
    let m,ec = wrt::engine_compile_module(eng,bytes);
    expect(ec);
    return m;
}

fn load(eng: wrt::Engine&, s: wrt::Store&, label: const u8[:]) -> i64 {
    let m = compile(eng,label);
    let inst,ei = wrt::instantiate_module(eng,s,m);
    expect(ei);
    return inst;
}

fn call(eng: wrt::Engine&, s: wrt::Store&, inst: i64, name: const u8[:], args: const wtype::Value[:]) -> wrt::RunOutcome {
    let f,e = wrt::store_export_func(s,inst,name);
    expect(e);
    return wrt::invoke_handle(eng,s,f,args);
}

fn returned(out: wrt::RunOutcome, count: i64 = 0) {
    expect(out.err);
    require(out.kind == wrt::OutcomeKind.Returned && out.results_len == count,"return");
}

fn pattern(bytes: u8[>..]&, n: i64, mul: i64 = 29, add: i64 = 7) {
    bytes.resize(n,0);
    let step: i64 = if mul == 29 { 53 } else { 37 };
    for j in n { bytes[j] = (j * mul + add + (j >> 16) * step) as! u8; }
}

fn image(s: const wrt::Store&, h: wrt::HostHandle, want: const u8[:]) {
    var got: u8[>..] = [];
    expect(wrt::store_read_memory(s,h,0,want.len as u64,got));
    for v,j in want {
        if got[j] != v {
            print("memory ",h.addr," byte ",j," got ",got[j]," expected ",v);
            exit(1);
        }
    }
}

fn shared(eng: wrt::Engine&, s: wrt::Store&, views: wrt::MemoryViews&, forward: bool) {
    let memory,e = wrt::store_create_memory(s,wtype::MemoryType {shared: true,limits: wtype::Limits {2,true,2},..});
    expect(e);
    let token,et = wrt::share_memory(s,views,memory);
    expect(et);
    let left,el = wrt::import_shared_memory(s,views,token);
    let right,er = wrt::import_shared_memory(s,views,token);
    expect(el);
    expect(er);
    require(left.addr != right.addr,"distinct imports");
    wrt::store_define_link(s,"mem","left",wrt::ExternVal {kind: left.kind,addr: left.addr});
    wrt::store_define_link(s,"mem","right",wrt::ExternVal {kind: right.kind,addr: right.addr});
    let inst = load(eng,s,"performance/p027/shared_two_imports");
    var bytes: u8[>..] = [];
    pattern(bytes,131072);
    expect(wrt::store_write_memory(s,memory,0,bytes));
    var want: u8[>..] = [];
    want.append(bytes);
    let dst: i64 = if forward { 1 } else { 0 };
    for j in 100000 { want[dst+j] = bytes[1-dst+j]; }
    wrt::reset_performance_counters(s);
    let out = call(eng,s,inst,if forward { "copy_forward" } else { "copy_backward" },[wtype::val_i32(100000)]);
    returned(out);
    let c = wrt::performance_counters(s);
    require(c.read_vec_operations == 2 && c.bulk_slice_chunks == 0,"shared copy chunks");
    image(s,left,want);
    image(s,right,want);
}

let NONE: wtype::Value[0] = [];
fn i(n: i32) -> wtype::Value { wtype::val_i32(n) }
fn wide(n: i64) -> wtype::Value { wtype::val_i64(n) }

fn mem(s: const wrt::Store&, inst: i64, name: const u8[:] = "memory") -> wrt::HostHandle {
    let h,e = wrt::store_export_handle(s,inst,name);
    expect(e);
    require(h.kind == wtype::ExternalKind.Memory,name);
    return h;
}

fn bounds(out: wrt::RunOutcome) {
    require(out.err.kind == wtype::ErrorKind.Trap && out.err.trap_code == wtype::TrapCode.MemoryOutOfBounds,"bounds trap");
}

fn one(s: const wrt::Store&, out: wrt::RunOutcome, v: wtype::Value) {
    returned(out,1);
    require(s.last_results[out.results_start] == v,"wrong return bits");
}

fn owned(s: const wrt::Store&, h: wrt::HostHandle, at: u64, want: const u8[:]) {
    var copy: u8[>..] = [];
    for _ in 2 {
        copy.clear();
        expect(wrt::store_read_memory(s,h,at,want.len as u64,copy));
        require(copy == want,"owned memory read");
        for j in copy.len { copy[j] = 0; }
    }
}

fn linked(eng: wrt::Engine&, s: wrt::Store&, name: const u8[:], initial: const u8[:]) -> i64,wrt::HostHandle {
    let h,e = wrt::store_create_memory(s,wtype::MemoryType {shared: true,limits: wtype::Limits {1,true,1},..});
    expect(e);
    expect(wrt::store_write_memory(s,h,0,initial));
    wrt::store_define_link(s,"env","memory",wrt::ExternVal {kind: h.kind,addr: h.addr});
    let inst = load(eng,s,name);
    return inst,h;
}

fn scalar(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,"performance/p025/scalar_reads");
    wrt::reset_performance_counters(s);
    let run = call(eng,s,inst,"run",NONE);
    let counters = wrt::performance_counters(s);
    require(counters.read_vec_operations == 14 && counters.read_fixed_operations == 0,"scalar reads");
    let want: wtype::Value[14] = [i(-128),i(128),i(-32767),i(32769),i(-2147483647),
        wide(-2),wide(254),wide(-32767),wide(32769),wide(-2147483647),wide(2147483649),
        wide(-9223372036854775807),wtype::val_f32_bits(0x7fc00001),wtype::val_f64_bits(0x7ff8000000000001)];
    returned(run,want.len);
    for v,j in want { require(s.last_results[run.results_start+j] == v,"scalar width or bits"); }
    owned(s,mem(s,inst),1,[128]);
    for j in 3 {
        let m = load(eng,s,if j == 2 { "performance/p025/memory64_boundary" } else { "performance/p025/bounds" });
        if j == 2 {
            let last = call(eng,s,m,"last_byte",NONE);
            one(s,last,i(-128));
        }
        let name = if j == 0 { "boundary" } else if j == 1 { "effective_overflow" } else { "overflow" };
        let trap = call(eng,s,m,name,NONE);
        bounds(trap);
        if j == 2 { require(trap.err.msg == "address overflow",trap.err.msg); }
        else { require(trap.err.msg == "out of bounds",trap.err.msg); }
        owned(s,mem(s,m),8,[170,0]);
    }
    let linked_inst,h = linked(eng,s,"performance/p025/shared_read",[170,120,86,52,18]);
    wrt::reset_performance_counters(s);
    let read = call(eng,s,linked_inst,"run",NONE);
    let before = wrt::performance_counters(s);
    require(before.read_fixed_operations == 0 && before.read_vec_operations == 1,"shared guest read");
    var bytes: u8[>..] = [];
    expect(wrt::store_read_memory(s,h,1,4,bytes));
    require(wrt::performance_counters(s).read_vec_operations == 2,"shared host read");
    one(s,read,i(0x12345678));
    owned(s,h,1,[120,86,52,18]);
    let custom = load(eng,s,"performance/p025/custom_page");
    let last = call(eng,s,custom,"run",[i(255)]);
    one(s,last,i(-128));
    bounds(call(eng,s,custom,"run",[i(256)]));
    owned(s,mem(s,custom),255,[128]);
    print("p025 scalar bits, shared reads, address overflow and custom pages");
}

fn bits(bytes: const u8[:]) -> wtype::Value {
    let lo,a = binary::read_u64le(bytes,0);
    let hi,b = binary::read_u64le(bytes,8);
    require(a && b && bytes.len == 16,"vector fixture");
    return wtype::val_v128(lo,hi);
}

fn page(s: const wrt::Store&, h: wrt::HostHandle, prefix: const u8[:]) {
    var bytes: u8[>..] = [];
    bytes.append(prefix);
    bytes.resize(65536,0);
    image(s,h,bytes);
}

fn vectors(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    fn vector(inst: i64, name: const u8[:], expected: const u8[:], args: const wtype::Value[:] = NONE) {
        wrt::reset_performance_counters(s);
        let out = call(eng,s,inst,name,args);
        let c = wrt::performance_counters(s);
        require(c.read_vec_operations == 1 && c.read_fixed_operations == 0,name);
        returned(out,1);
        require(s.last_results[out.results_start] == bits(expected),name);
    }
    let ext = load(eng,s,"performance/simd/extension_loads");
    vector(ext,"v128.load8x8_s",[128,255,255,255,127,0,129,255,254,255,2,0,128,255,255,255]);
    vector(ext,"v128.load8x8_u",[128,0,255,0,127,0,129,0,254,0,2,0,128,0,255,0]);
    vector(ext,"v128.load16x4_s",[128,255,255,255,127,129,255,255,254,2,0,0,128,255,255,255]);
    vector(ext,"v128.load16x4_u",[128,255,0,0,127,129,0,0,254,2,0,0,128,255,0,0]);
    vector(ext,"v128.load32x2_s",[128,255,127,129,255,255,255,255,254,2,128,255,255,255,255,255]);
    vector(ext,"v128.load32x2_u",[128,255,127,129,0,0,0,0,254,2,128,255,0,0,0,0]);
    page(s,mem(s,ext),[128,255,127,129,254,2,128,255,52,18,205,171,0,128,255,127]);
    let splat = load(eng,s,"performance/simd/splat_zero_loads");
    let words: u8[16] = [128,18,52,86,120,154,188,222,1,35,69,103,137,171,205,239];
    vector(splat,"v128.load8_splat",[128;16]);
    vector(splat,"v128.load16_splat",[128,18,128,18,128,18,128,18,128,18,128,18,128,18,128,18]);
    vector(splat,"v128.load32_splat",[128,18,52,86,128,18,52,86,128,18,52,86,128,18,52,86]);
    vector(splat,"v128.load64_splat",[128,18,52,86,120,154,188,222,128,18,52,86,120,154,188,222]);
    vector(splat,"v128.load32_zero",[128,18,52,86,0,0,0,0,0,0,0,0,0,0,0,0]);
    vector(splat,"v128.load64_zero",[128,18,52,86,120,154,188,222,0,0,0,0,0,0,0,0]);
    vector(splat,"v128.load",words);
    page(s,mem(s,splat),words);
    let lanes = load(eng,s,"performance/simd/lane_loads_oob");
    let input: u8[16] = [16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31];
    let params: wtype::Value[2] = [i(0),bits(input)];
    vector(lanes,"v128.load8_lane_nonzero",[16,17,18,19,20,160,22,23,24,25,26,27,28,29,30,31],params);
    vector(lanes,"v128.load16_lane_nonzero",[16,17,18,19,20,21,160,161,24,25,26,27,28,29,30,31],params);
    vector(lanes,"v128.load32_lane_nonzero",[16,17,18,19,20,21,22,23,160,161,162,163,28,29,30,31],params);
    vector(lanes,"v128.load64_lane_nonzero",[16,17,18,19,20,21,22,23,160,161,162,163,164,165,166,167],params);
    for j in 2 {
        if j == 0 { bounds(call(eng,s,lanes,"full_width_oob_after_prefix",NONE)); }
        else { bounds(call(eng,s,lanes,"load64_lane_oob_after_prefix",[bits(input)])); }
        page(s,mem(s,lanes),[160,161,162,163,164,165,166,167,170,169,170,171,172,173,174,175]);
    }
    let imported,h = linked(eng,s,"performance/simd/shared_vector_loads",input);
    vector(imported,"v128.load",input);
    let arg = bits([128,129,130,131,132,133,134,135,136,137,138,139,140,141,142,143]);
    vector(imported,"v128.load8_lane_nonzero",[128,129,130,131,132,133,134,135,21,137,138,139,140,141,142,143],[arg]);
    page(s,h,input);
    print("p026 vector loads and page images");
}

fn overlap(eng: wrt::Engine&) {
    for j in 2 {
        var s = wrt::Store {};
        wrt::store_init(s,eng);
        let inst = load(eng,s,if j == 0 { "performance/p027/overlap_forward" } else { "performance/p027/overlap_backward" });
        let h = mem(s,inst);
        var bytes: u8[>..] = [];
        pattern(bytes,65536);
        expect(wrt::store_write_memory(s,h,0,bytes));
        var want: u8[>..] = [];
        want.append(bytes);
        for k in 4096 { want[1-j+k] = bytes[j+k]; }
        wrt::reset_performance_counters(s);
        returned(call(eng,s,inst,"run",NONE));
        let c = wrt::performance_counters(s);
        require(c.bulk_slice_chunks == 1 && c.read_vec_operations == 0 && c.table_copy_snapshot_chunks == 0,"copy within");
        image(s,h,want);
    }
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,"performance/p027/oob_precheck");
    let h = mem(s,inst);
    var before: u8[>..] = [68,51,34,17];
    before.resize(65532,0);
    before.append([136,119,102,85]);
    expect(wrt::store_write_memory(s,h,0,before));
    bounds(call(eng,s,inst,"run",NONE));
    image(s,h,before);
}

// Compare the entire backing range with a snapshot. Both directions cross
// two cancellation intervals, with different page splits on sparse memory.
fn bulk_spans(eng: wrt::Engine&) {
    for pages in [4,17] {
        var s = wrt::Store {};
        wrt::store_init(s,eng);
        let id,e = wrt::mem_alloc(s,wtype::MemoryType {limits: wtype::Limits {min: pages as u64,..},..});
        expect(e);
        require(s.mems[id].is_flat0 == (pages == 4),"bulk backing");
        var before: u8[>..] = [];
        pattern(before,4*65536);
        var after: u8[>..] = [];
        var want: u8[>..] = [];
        for from,k in [4,20,1,16,3,15,7,9] {
            let to = [20,4,16,1,15,3,9,7][k];
            let n = 2*65536+12+(k % 4);
            expect(wrt::mem_write_slice(s,id,0,before));
            expect(wrt::mem_copy(s,id,to as u64,id,from as u64,n as u64));
            want.clear();
            want.append(before);
            for j in n { want[to+j] = before[from+j]; }
            after.clear();
            expect(wrt::mem_read_slice(s,id,0,want.len as u64,after));
            require(after == want,"overlap across bulk spans");
        }
        expect(wrt::mem_fill(s,id,65533,219,65542));
        for j in 65533..131075 { want[j] = 219; }
        after.clear();
        expect(wrt::mem_read_slice(s,id,0,want.len as u64,after));
        require(after == want,"bulk fill edges");
    }
}

// Exercise short copies at the very end of memory. Check with byte reads
// so an error in the independent slice reader cannot hide a bad copy.
fn dense_edges(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let id,e = wrt::mem_alloc(s,wtype::MemoryType {limits:wtype::Limits {min:1,..},..});
    expect(e);
    let base: u64 = 65536-24;
    let data = "abcdefghijklmnopqrstuvwx";
    for from in 8 {
        for to in 8 {
            for n in 0..25-max(from,to) {
                expect(wrt::mem_write_slice(s,id,base,data));
                expect(wrt::mem_copy(s,id,base+(to as u64),id,base+(from as u64),n as u64));
                for i in data.len {
                    var j = i;
                    if i >= to && i < to+n { j = from+(i-to); }
                    require(wrt::mem_read_u8(s,id,base+(i as u64)) == data[j],"dense copy edge");
                }
            }
        }
        expect(wrt::mem_write_slice(s,id,base,data));
        for n in 0..25-from {
            var out: u8[>..] = [99];
            expect(wrt::mem_read_slice(s,id,base+(from as u64),n as u64,out));
            require(out[0] == 99 && out[1..] == data[from..from+n],"dense read edge");
        }
    }
}

fn mixed_layouts(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let ty = wtype::MemoryType {limits:wtype::Limits {min:4,..},..};
    let flat,e = wrt::mem_alloc(s,ty);
    expect(e);
    let sparse,err = wrt::mem_alloc(s,ty);
    expect(err);
    require(s.mems[flat].is_flat0 && !s.mems[sparse].is_flat0,"mixed storage");
    expect(wrt::mem_copy(s,sparse,5,flat,3,200000));
    require(s.mem_pages.len == 0,"zero copy allocated sparse pages");

    var data: u8[>..] = [];
    pattern(data,131085);
    expect(wrt::mem_write_slice(s,flat,3,data));
    s.bulk_cancel_after = 65536;
    let stop = wrt::mem_copy(s,sparse,5,flat,3,data.len as u64);
    require(stop.kind == wtype::ErrorKind.ResourceLimit,"mixed cancellation");
    wrt::store_reset_cancellation(s);
    for j in data.len {
        var want: u8 = 0;
        if j >= data.len-65536 { want = data[j]; }
        require(wrt::mem_read_u8(s,sparse,5+(j as u64)) == want,"mixed partial copy");
    }

    expect(wrt::mem_copy(s,sparse,5,flat,3,data.len as u64));
    expect(wrt::mem_fill(s,flat,0,255,262144));
    expect(wrt::mem_copy(s,flat,1,sparse,5,data.len as u64));
    for v,j in data {
        require(wrt::mem_read_u8(s,flat,1+(j as u64)) == v,"mixed round trip");
    }
    require(wrt::mem_read_u8(s,flat,0) == 255 && wrt::mem_read_u8(s,flat,131086) == 255,"mixed edges");

    // Grow past 1 MiB with an empty middle chunk and a nonzero final byte.
    expect(wrt::mem_fill(s,flat,65536,0,65536));
    let pages = s.mem_pages.len;
    let old,ok = wrt::mem_grow(s,flat,13);
    require(ok && old == 4 && !s.mems[flat].is_flat0 && s.mem_pages.len == pages+3,"sparse migration");
    require(wrt::mem_read_u8(s,flat,65535) == data[65534] && wrt::mem_read_u8(s,flat,65536) == 0
        && wrt::mem_read_u8(s,flat,131072) == data[131071] && wrt::mem_read_u8(s,flat,262143) == 255
        && wrt::mem_read_u8(s,flat,262144) == 0,"migration boundaries");
}

fn distinct(eng: wrt::Engine&, n: i32, fill: bool) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,if fill { "performance/p027/fill" } else { "performance/p027/copy_distinct" });
    let dest = mem(s,inst);
    var want: u8[>..] = [];
    pattern(want,1114112,13,101);
    expect(wrt::store_write_memory(s,dest,0,want));
    var source: u8[>..] = [];
    if fill {
        for j in n { want[4096+j] = 90; }
    } else {
        pattern(source,1048576);
        expect(wrt::store_write_memory(s,mem(s,inst,"source"),0,source));
        for j in n { want[65536+j] = source[j]; }
    }
    for j in 2 {
        wrt::reset_performance_counters(s);
        let reps: i32 = if j == 0 { 1 } else { 3 };
        returned(call(eng,s,inst,"run",[i(n),i(reps)]));
        let c = wrt::performance_counters(s);
        require(c.bulk_slice_chunks == ((n+65535)/65536*reps) as u64 && c.read_vec_operations == 0
            && c.table_copy_snapshot_chunks == 0,"copy and fill chunks");
        if !fill { image(s,mem(s,inst,"source"),source); }
        image(s,dest,want);
    }
}

fn mixed(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,"memory-proposals");
    let src = mem(s,inst,"wide");
    let dest = mem(s,inst,"bytes");
    var bytes: u8[>..] = [];
    pattern(bytes,65536);
    let initial: u8[4] = [101,114,127,140];
    expect(wrt::store_write_memory(s,src,0,bytes));
    expect(wrt::store_write_memory(s,dest,0,initial));
    for j in 2 {
        let dst_offset = i(if j == 0 { 1 } else { 0 });
        let src_offset = wide(if j == 0 { 32 } else { 65534 });
        bounds(call(eng,s,inst,"copy",[dst_offset,src_offset,i(4)]));
        image(s,dest,initial);
        image(s,src,bytes);
    }
    returned(call(eng,s,inst,"copy",[i(0),wide(32),i(4)]));
    image(s,dest,bytes[32..36]);
    image(s,src,bytes);
    returned(call(eng,s,inst,"copy",[i(4),wide(65536),i(0)]));
    image(s,dest,bytes[32..36]);
}

fn table_copy(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,"performance/p027/distinct_table_gc_copy");
    returned(call(eng,s,inst,"seed",NONE));
    wrt::reset_performance_counters(s);
    returned(call(eng,s,inst,"copy_all",NONE));
    let c = wrt::performance_counters(s);
    require(c.table_copy_snapshot_chunks == 2 && c.bulk_slice_chunks == 0 && c.read_vec_operations == 0,"table chunks");
    returned(call(eng,s,inst,"clear_source",NONE));
    let live,el = wrt::store_collect(s);
    expect(el);
    require(live.live == 2,"table roots");
    for j in 2 {
        let out = call(eng,s,inst,"read_destination",[i(if j == 0 { 0 } else { 4096 })]);
        one(s,out,i(if j == 0 { 73 } else { 91 }));
    }
    returned(call(eng,s,inst,"clear_destination",NONE));
    let after,ea = wrt::store_collect(s);
    expect(ea);
    require(after.live == 0 && after.reclaimed == 2,"table releases");
}

fn cancel(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    // t046_cancel_during_bulk_after_committed_first_chunk.
    let m,ec = wrt::engine_compile_module(eng,[0,97,115,109,1,0,0,0,1,4,1,96,0,0,3,2,1,0,5,3,1,0,2,
        7,9,2,1,'m',2,0,1,'f',0,0,10,15,1,13,0,65,0,65,42,65,128,128,8,252,11,0,11]);
    expect(ec);
    let inst,ei = wrt::instantiate_module(eng,s,m);
    expect(ei);
    let h = mem(s,inst,"m");
    s.bulk_cancel_after = 65536;
    let stop = call(eng,s,inst,"f",NONE);
    require(stop.err.kind == wtype::ErrorKind.ResourceLimit && stop.err.msg == "execution cancelled","fill cancellation");
    owned(s,h,65535,[42,0]);
    require(s.frames.len == 0 && s.stack.len == 0 && s.locals.len == 0,"cancelled frame cleanup");
    wrt::store_reset_cancellation(s);
    returned(call(eng,s,inst,"f",NONE));
    owned(s,h,131071,[42]);

    // With dst > src, the last chunk must commit first.
    let copy = load(eng,s,"performance/p027/copy_distinct");
    let dest = mem(s,copy);
    var source: u8[>..] = [];
    pattern(source,131072);
    expect(wrt::store_write_memory(s,mem(s,copy,"source"),0,source));
    s.bulk_cancel_after = 65536;
    let interrupted = call(eng,s,copy,"run",[i(131072),i(1)]);
    require(interrupted.err.kind == wtype::ErrorKind.ResourceLimit && interrupted.err.msg == "execution cancelled","copy cancellation");
    var want: u8[>..] = [];
    want.resize(131072,0);
    want.append(source[65536..]);
    image(s,dest,want);
    wrt::store_reset_cancellation(s);
    returned(call(eng,s,copy,"run",[i(131072),i(1)]));
    owned(s,dest,65536,source);
    print("bulk fill and reverse copy cancellation and recovery");
}

fn integer(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,"performance/numeric/integer_numeric");
    fn values(name: const u8[:], want: const wtype::Value[:]) {
        let out = call(eng,s,inst,name,NONE);
        returned(out,want.len);
        for v,j in want { require(s.last_results[out.results_start+j] == v,name); }
    }
    let min32 = i(-2147483648);
    let min64 = wide(0x8000000000000000 as! i64);
    values("wrap32",[min32,i(2147483647),i(0)]);
    values("wrap64",[min64,wide(9223372036854775807),wide(0)]);
    values("bitwise32",[i(15732480),i(-983281),i(-16715761)]);
    values("bitwise64",[wide(67570487084974080),wide(-4486007692984321),wide(-72056494777958401)]);
    values("shifts32",[i(1),i(2),i(-8),min32]);
    values("shifts64",[wide(1),wide(2),wide(-8),min64]);
    values("compare32",[i(1),i(0),i(0),i(1)]);
    values("compare64",[i(1),i(0),i(0),i(1)]);
    values("unary32",[i(8),i(24),i(5)]);
    values("unary64",[wide(32),wide(32),wide(2)]);
}

fn fuel_prefix(fuel: u64) {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    var cfg = wtype::config_all_phase3();
    cfg.limits.has_fuel = true;
    cfg.limits.fuel = fuel;
    expect(wrt::engine_init(eng,cfg));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,"performance/numeric/integer_numeric");
    let out = call(eng,s,inst,"fuel_prefix",[i(2147483647),i(2)]);
    if fuel < 17 {
        require(out.err.kind == wtype::ErrorKind.ResourceLimit && out.err.msg == "fuel exhausted","numeric fuel");
    } else { one(s,out,i(42)); }
    var prefix: u8[>..] = [];
    if fuel >= 5 { prefix.append([1,0,0,128]); }
    if fuel >= 10 { prefix.append([253,255,255,127]); }
    if fuel >= 15 { prefix.append([254,255,255,255]); }
    page(s,mem(s,inst),prefix);
}

// p063 binds one compiled module three times and grows memory while the
// caller is inside a host callback. Reads must use the current backing.
fn bindings(eng: wrt::Engine&, is_shared: bool) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let ty = wtype::MemoryType {shared: is_shared,limits: wtype::Limits {1,true,2},..};
    let left,el = wrt::store_create_memory(s,ty);
    expect(el);
    let right,er = wrt::store_create_memory(s,ty);
    expect(er);
    expect(wrt::store_write_memory(s,left,0,[11,128,1,2,3]));
    expect(wrt::store_write_memory(s,right,0,[99,7,8,9,10]));
    let m = compile(eng,if is_shared { "performance/p043/shared-multi-memory" }
                        else { "performance/p063/unshared-bindings" });
    fn pair(a: wrt::HostHandle, b: wrt::HostHandle) -> wrt::InstanceHandle {
        var links = wrt::Linker {};
        wrt::linker_init(links,eng);
        expect(wrt::linker_define(links,"mem","left",a));
        expect(wrt::linker_define(links,"mem","right",b));
        let inst,e = wrt::linker_instantiate(links,eng,s,m);
        expect(e);
        return inst;
    }
    fn run(inst: wrt::InstanceHandle, name: const u8[:], args: const wtype::Value[:]) -> wrt::RunOutcome {
        let f,e = wrt::store_export_func(s,inst,name);
        expect(e);
        return wrt::invoke_handle(eng,s,f,args);
    }
    let first = pair(left,right);
    one(s,run(first,"read_left",[i(0)]),i(11));
    owned(s,right,0,[99,7,8,9,10]);
    if is_shared { return; }
    let second = pair(right,left);
    let alias = pair(left,left);
    one(s,run(second,"read_left",[i(0)]),i(99));
    returned(run(alias,"write_right",[i(0),i(42)]));
    one(s,run(first,"read_left",[i(0)]),i(42));
    one(s,run(first,"read_unaligned_left_i32",[i(1)]),i(0x03020180));
    var before: u8[>..] = [];
    expect(wrt::store_read_memory(s,left,0,65536,before));
    bounds(run(first,"write_left",[i(65536),i(123)]));
    image(s,left,before);

    let empty: wtype::ValType[0] = [];
    let host,eh = wrt::store_create_host_func(eng,s,7,8,empty,empty);
    expect(eh);
    var links = wrt::Linker {};
    wrt::linker_init(links,eng);
    expect(wrt::linker_define(links,"env","grow_and_seed",wrt::func_handle(s,host)));
    expect(wrt::linker_define(links,"mem","left",left));
    let caller = compile(eng,"performance/p063/growth-caller");
    let inst,ei = wrt::linker_instantiate(links,eng,s,caller);
    expect(ei);
    let f,ef = wrt::store_export_func(s,inst,"read_after_host_growth");
    expect(ef);
    var calls: i64 = 0;
    let result = wrt::invoke_handle_with_outcome(eng,s,f,NONE) { k,id =>
        require(k == 7 && id == 8,"growth callback");
        calls += 1;
        one(s,run(first,"grow_and_seed",NONE),i(77));
        wrt::stack_result(wtype::err_ok())
    };
    require(calls == 1,"growth count");
    one(s,result,i(77));
    one(s,run(first,"read_left",[i(65536)]),i(77));
    owned(s,left,65536,[77]);
    owned(s,right,0,[99,7,8,9,10]);
}

fn after_atomic(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,"performance/p063/scalar-widths");
    one(s,call(eng,s,inst,"atomic_promote",NONE),i(128));
    let result = call(eng,s,inst,"float_raw_bits",NONE);
    returned(result,2);
    require(s.last_results[result.results_start] == i(0x3f800000),"f32 after atomic");
    require(s.last_results[result.results_start+1] == wide(0x3ff0000000000000),"f64 after atomic");
}

fn main() {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,wtype::config_all_phase3()));
    bindings(eng,false);
    bindings(eng,true);
    after_atomic(eng);
    print("p063 shared, swapped and aliased imports, reentrant growth and reads after atomics");
    integer(eng);
    for j in 18 { fuel_prefix(j as u64); }
    print("p028 i32 and i64 results, full pages at fuel 0 through 17");
    scalar(eng);
    vectors(eng);
    overlap(eng);
    bulk_spans(eng);
    dense_edges(eng);
    mixed_layouts(eng);
    mixed(eng);
    table_copy(eng);
    let lengths: i32[4] = [64,4096,1048576,131089];
    for n in lengths { distinct(eng,n,false); }
    let fills: i32[5] = [0,17,64,4096,1048576];
    for n in fills { distinct(eng,n,true); }
    print("p027 copies, fill, bounds and table roots");
    cancel(eng);
    for j in 2 {
        var views = wrt::MemoryViews {};
        let e = wrt::with_view_store(eng,views) { s,v => shared(eng,s,v,j == 1) };
        expect(e);
        expect(wrt::close_memory_views(views));
        print("p027 shared overlap ",j);
    }
}
