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
import runtime.plan;
import runtime.compact;
import runtime.compact_memory;
import runtime.host;

fn expect(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

fn promote(eng: wrt::Engine&, s: wrt::Store&, id:i64, line: u8[>..]&) {
    let a,e = wrt::store_export_func(s,id,"atomic_promote");
    expect(e);
    let empty: wtype::Value[0] = [];
    let out = wrt::invoke_handle(eng,s,a,empty);
    expect(out.err);
    assert(out.results_len == 1 && s.last_results[out.results_start] == wtype::val_i32(128));
    let mem = wrt::handle(s,wtype::ExternalKind.Memory,wrt::store_inst_mem(s,id,0));
    var data: u8[>..] = [];
    let err = wrt::store_read_memory(s,mem,65536,1,data);
    assert(err.trap_code == wtype::TrapCode.MemoryOutOfBounds);
    format(line," [",err.msg,"]");
}

fn corrupt_map(eng: const wrt::Engine&, m: wrt::ModuleHandle, c: wrt::CompactFunction&,
        types: wrt::CompactMemoryTypes&, map: wrt::CompactAccesses&) {
    let first = map.entries[1];
    let work = map.work;
    let bytes = map.bytes;
    let op = c.ops[1];
    let side = c.sides[op.aux];
    for damage in 14 {
        if damage == 0 { map.entries[1].width = 8; }
        if damage == 1 { map.entries[1].offset = 0xffffffffffffffff; }
        if damage == 2 { map.entries[1].memory = 1; }
        if damage == 3 { map.entries[1].opcode = 0x2d; }
        if damage == 4 { map.entries[1].index_type = wtype::IndexType.I64; }
        if damage == 5 { map.entries[1] = wrt::CompactMemoryOp {}; }
        if damage == 6 { map.entries[0] = first; }
        if damage == 7 { map.work += 1; }
        if damage == 8 { map.bytes += 1; }
        if damage == 9 { c.source.index += 1; }
        if damage == 10 { c.ops[1].opcode = 0x2d; }
        if damage == 11 { types.entries[0].index_type = wtype::IndexType.I64; }
        if damage == 12 { c.sides[op.aux].a += 1; }
        if damage == 13 { c.ops[1].aux = 0xffffffff; }
        assert(!wrt::verify_compact_accesses(eng,m,c,types,map));
        map.entries[0] = wrt::CompactMemoryOp {};
        map.entries[1] = first;
        map.work = work;
        map.bytes = bytes;
        c.source = m;
        c.ops[1] = op;
        types.entries[0].index_type = wtype::IndexType.I32;
        c.sides[op.aux] = side;
    }
    assert(wrt::verify_compact_accesses(eng,m,c,types,map));
    let _ = map.entries.pop();
    assert(!wrt::verify_compact_accesses(eng,m,c,types,map));
}

fn live(eng: const wrt::Engine&, s: wrt::Store&, inst: wrt::InstanceHandle, op: wrt::CompactMemoryOp,
        plan: wrt::CompactMemoryBindings&) {
    let m = plan.source;
    let h,e = wrt::resolve_compact_memory(eng,s,plan,inst,op);
    expect(e);
    var other = wrt::Store {};
    wrt::store_init(other,eng);
    let _,foreign = wrt::resolve_compact_memory(eng,other,plan,inst,op);
    assert(foreign.msg == "compact memory binding identity");
    for i in 6 {
        if i == 0 { plan.entries[0].index_type = wtype::IndexType.I64; }
        if i == 1 { plan.entries[0].shared = true; }
        if i == 2 { plan.entries[0].page_size_log2 = 0; }
        if i == 3 { plan.bytes += 1; }
        if i == 4 { plan.work += 1; }
        if i == 5 { plan.source.index += 1; }
        let _,bad = wrt::resolve_compact_memory(eng,s,plan,inst,op);
        assert(bad.kind == wtype::ErrorKind.Trap);
        assert(wrt::prepare_compact_memory_bindings(eng,s,m,inst,plan));
    }
    // Like P043, extend the private backing directly by one byte past
    // the declared one-page maximum to isolate live length resolution.
    let at = wrt::CompactMemoryOp {0x2d,1,0,65536,wtype::IndexType.I32};
    wrt::reset_performance_counters(s);
    s.stack.push(wtype::val_i32(0));
    let before = wrt::compact_memory_access(eng,s,plan,inst,at);
    assert(before.trap_code == wtype::TrapCode.MemoryOutOfBounds && wrt::performance_counters(s).compact_memory_accesses == 0);
    assert(s.mems[h.addr].is_flat0);
    s.fast_mem0.push(91);
    s.mems[h.addr].byte_len += 1;
    s.stack.push(wtype::val_i32(0));
    expect(wrt::compact_memory_access(eng,s,plan,inst,at));
    assert(s.stack.pop() == wtype::val_i32(91) && wrt::performance_counters(s).compact_memory_accesses == 1);
    var removed = s.mems.pop();
    let _,stale = wrt::resolve_compact_memory(eng,s,plan,inst,op);
    assert(stale.kind == wtype::ErrorKind.Host);
    removed.generation += 1;
    s.mems.push(removed);
    let _,reused = wrt::resolve_compact_memory(eng,s,plan,inst,op);
    assert(reused.kind == wtype::ErrorKind.Host);
    s.instances[inst.index].mems_len = 0;
    assert(!wrt::prepare_compact_memory_bindings(eng,s,m,inst,plan) && plan.entries.len == 0);
}

fn observe(eng: wrt::Engine&, m: wrt::ModuleHandle, ops: const wrt::CompactMemoryOp[:],
        atomic: bool, peak: i64, line: u8[>..]&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let me = eng.modules[m.index];
    for imp in eng.pool.imports[me.imports_start..me.imports_start+me.imports_len] {
        let group = wrt::eng_mod_slice(eng,m.index,imp.module_span);
        let name = wrt::eng_mod_slice(eng,m.index,imp.name_span);
        if imp.kind == wdec::ImportKindTag.Memory {
            let h,e = wrt::store_create_memory(s,imp.mem_type);
            expect(e);
            wrt::store_define_link(s,group,name,wrt::ExternVal {kind:wtype::ExternalKind.Memory,addr:h.addr});
        } else {
            let addr,e = wrt::store_create_module_host_func(eng,s,m,imp.type_idx,0,0);
            expect(e);
            wrt::store_define_link(s,group,name,wrt::ExternVal {kind:wtype::ExternalKind.Func,addr:addr});
        }
    }
    let id,ei = wrt::instantiate_module(eng,s,m);
    expect(ei);
    let inst = wrt::instance_handle(s,id);
    var plan = wrt::CompactMemoryBindings {};
    assert(wrt::prepare_compact_memory_bindings(eng,s,m,inst,plan));
    let bytes = plan.bytes+peak;
    let work = plan.work;
    assert(!wrt::prepare_compact_memory_bindings(eng,s,m,inst,plan,work-1,bytes));
    assert(!wrt::prepare_compact_memory_bindings(eng,s,m,inst,plan,work,bytes-peak));
    assert(!wrt::prepare_compact_memory_bindings(eng,s,m,inst,plan,work,bytes-1));
    assert(plan.entries.len == 0 && plan.instance.store == 0);
    assert(wrt::prepare_compact_memory_bindings(eng,s,m,inst,plan,work,bytes));
    format(line," | ",plan.work," ",plan.bytes);
    if atomic {
        promote(eng,s,id,line);
        assert(!s.mems[0].ty.shared && s.mems[0].atomic_private);
    }
    wrt::reset_performance_counters(s);
    for op in ops {
        let h,e = wrt::resolve_compact_memory(eng,s,plan,inst,op);
        expect(e);
        let size = wrt::mem_byte_length(s,h.addr);
        let last = if size >= op.width && size-op.width >= op.offset { size-op.width-op.offset } else { 0 };
        let positions: u64[7] = [0,1,7,128,last,last+1,0xffffffffffffffff];
        for at in positions {
            let wide = op.index_type == wtype::IndexType.I64;
            let base = if wide { wtype::val_u64(at) } else { wtype::val_u32(at as! u32) };
            s.stack.push(base);
            if op.opcode >= 0x36 {
                if op.opcode == 0x38 { s.stack.push(wtype::val_f32_bits(0xff801234)); }
                else if op.opcode == 0x39 { s.stack.push(wtype::val_f64_bits(0xfff0000000004321)); }
                else if op.opcode == 0x36 || op.opcode == 0x3a || op.opcode == 0x3b { s.stack.push(wtype::val_i32(-1234567)); }
                else { s.stack.push(wtype::val_i64(-123456789012345)); }
            }
            let err = wrt::compact_memory_access(eng,s,plan,inst,op);
            if !wtype::err_is_ok(err) {
                assert(err.trap_code == wtype::TrapCode.MemoryOutOfBounds);
                format(line," [",err.msg,"]");
            } else if op.opcode >= 0x36 {
                var bits: u64 = 0;
                for i in op.width {
                    let b = wrt::mem_read_u8(s,h.addr,base.lo+op.offset+(i as u64));
                    bits |= (b as u64) << (8*i);
                }
                format(line," S",bits);
            } else {
                let v = s.stack.pop();
                let k = if v.kind == wtype::ValKind.I32 { 0 } else if v.kind == wtype::ValKind.I64 { 1 }
                    else if v.kind == wtype::ValKind.F32 { 2 } else { 3 };
                format(line," ",k,".",v.lo);
            }
            assert(s.stack.len == 0);
        }
    }
    let c = wrt::performance_counters(s);
    format(line," /",c.compact_memory_accesses," ",c.compact_shared_memory_accesses,
        " ",c.read_fixed_operations," ",c.read_vec_operations);
    if atomic { live(eng,s,inst,ops[0],plan); }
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
        assert(wrt::prepare_function_plans(eng,m));
        var types = wrt::CompactMemoryTypes {};
        assert(wrt::prepare_compact_memory_types(eng,m,types));
        let work = types.work;
        let bytes = types.bytes;
        if work > 0 { assert(!wrt::prepare_compact_memory_types(eng,m,types,work-1,bytes)); }
        assert(!wrt::prepare_compact_memory_types(eng,m,types,work,bytes-1));
        assert(wrt::prepare_compact_memory_types(eng,m,types,work,bytes));
        var line: u8[>..] = [];
        format(line,work," ",bytes);
        for t in types.entries {
            format(line," ",if t.index_type == wtype::IndexType.I64 { 1 } else { 0 },".",if t.shared { 1 } else { 0 },".",t.page_size_log2);
        }
        var c = wrt::CompactFunction {};
        var map = wrt::CompactAccesses {};
        var ops: wrt::CompactMemoryOp[>..] = [];
        for body in eng.modules[m.index].bodies_len {
            format(line," ;");
            let status = wrt::prepare_compact(eng,m,body,c);
            if status == wrt::CompactStatus.Budget { format(line," Budget"); continue; }
            assert(status == wrt::CompactStatus.Ready);
            let result = wrt::prepare_compact_accesses(eng,m,c,types,map);
            if result == wrt::CompactStatus.Budget { format(line," Budget"); continue; }
            assert(result == wrt::CompactStatus.Ready);
            if map.entries.len == 0 { continue; }
            let w = map.work;
            let b = map.bytes;
            assert(!wrt::verify_compact_accesses(eng,m,c,types,map,w-1,b));
            assert(!wrt::verify_compact_accesses(eng,m,c,types,map,w,b-1));
            assert(wrt::prepare_compact_accesses(eng,m,c,types,map,w-1,b) == wrt::CompactStatus.Budget);
            assert(wrt::prepare_compact_accesses(eng,m,c,types,map,w,b-1) == wrt::CompactStatus.Budget);
            assert(wrt::prepare_compact_accesses(eng,m,c,types,map,w,b) == wrt::CompactStatus.Ready);
            format(line," ",w," ",b);
            for op,pc in map.entries {
                if op.width == 0 { continue; }
                format(line," ",pc,".",op.opcode-0x28,".",op.width,".",op.memory,".",op.offset,
                    ".",if op.index_type == wtype::IndexType.I64 { 1 } else { 0 });
                ops.push(op);
            }
            if body == 0 && ends_with(path,"/p043/scalar-widths.wasm") { corrupt_map(eng,m,c,types,map); }
        }
        if find(path,"/p043/") >= 0 {
            observe(eng,m,ops,false,bytes,line);
            if ends_with(path,"/scalar-widths.wasm") { observe(eng,m,ops,true,bytes,line); }
        }
        print(line);
    }
}
