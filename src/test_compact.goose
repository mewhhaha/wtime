import std;
import os;
import types.error;
import types.types;
import types.features;
import decode.module;
import runtime.store;
import runtime.plan;
import runtime.compact;
import runtime.compact_map;
import runtime.compact_control;
import runtime.compact_calls;
import runtime.compact_memory;
import runtime.compact_prefix;
import runtime.compact_groups;
import runtime.compact_steps;
import runtime.compact_module;
import runtime.effects;
import runtime.perf;
import runtime.invoke;
import runtime.exec;

fn expect(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

fn rejected(c: const wrt::CompactFunction&) {
    assert(c.engine == 0 && c.source.pool == 0 && c.retained_bytes == 0 && c.work == 0);
    assert(c.ops.len == 0 && c.origins.len == 0 && c.sides.len == 0);
    assert(c.targets.len == 0 && c.handlers.len == 0 && c.types.len == 0 && c.catches.len == 0);
}

fn fallback(eng: wrt::Engine&, m: wrt::ModuleHandle, multi: bool) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst,e = wrt::instantiate_module(eng,s,m);
    expect(e);
    let f,found = wrt::store_instance_export(s,inst,"run");
    assert(found);
    let empty: wtype::Value[0] = [];
    let out = wrt::invoke_func(eng,s,f.addr,empty);
    expect(out.err);
    assert(out.kind == wrt::OutcomeKind.Returned && out.results_len == (if multi { 2 } else { 1 }));
    assert(s.last_results[out.results_start] == wtype::val_i32(7));
    if multi { assert(s.last_results[out.results_start+1] == wtype::val_i64(9)); }
}

fn wide() {
    let high: u32 = 0xffffffff;
    let pair = wrt::compact_op(wdec::Instruction {opcode: 1,imm_kind: wdec::IMM_PAIR,a: high,b: high,..},0);
    assert(pair.aux == high && pair.payload == high && bytes_of([pair]).len == 16);
    for kind in [wdec::IMM_INDEX,wdec::IMM_I32,wdec::IMM_F32] {
        let v: u32 = if kind == wdec::IMM_INDEX { high } else if kind == wdec::IMM_I32 { 0x80000000 } else { 0x7fc12345 };
        let op = wrt::compact_op(wdec::Instruction {opcode: 1,imm_kind: kind,a: v,..},0);
        if kind == wdec::IMM_INDEX { assert(op.aux == v); }
        else { assert(op.payload == v); }
    }
    for kind in [wdec::IMM_BLOCK,wdec::IMM_I64,wdec::IMM_F64] {
        let v: u64 = if kind == wdec::IMM_BLOCK { 0x7fffffffffffffff } else if kind == wdec::IMM_I64 { 0x8000000000000000 } else { 0xfff8123456789abc };
        let op = wrt::compact_op(wdec::Instruction {opcode: 1,imm_kind: kind,u64_val: v,..},0);
        assert(op.payload == v);
    }
    var p = wdec::Module {};
    var c = wrt::CompactFunction {};
    p.val_types.push(wtype::vt_i32());
    p.val_types.push(wtype::vt_v128());
    p.val_types.push(wtype::vt_ref(wtype::RefType { nullable: false,heap: wtype::heap_exact(high) }));
    p.resume_handlers.push(wdec::ResumeHandlerRec {tag: high,label: high,..});
    p.resume_handlers.push(wdec::ResumeHandlerRec {tag: 1,is_switch: true,..});
    var cast = wdec::Instruction {imm_kind: wdec::IMM_CAST,aux: 3,a: high,..};
    wdec::set_heap(cast,wtype::heap_exact(high));
    wdec::set_cast_target(cast,wtype::heap_defined(70000));
    var c_ty = wdec::Instruction {imm_kind: wdec::IMM_TYPES,..};
    wdec::set_pool(c_ty, 0, 3);
    var c_res = wdec::Instruction {imm_kind: wdec::IMM_RESUME,aux: 1,a: high,b: high,..};
    wdec::set_pool(c_res, 0, 2);
    let cases = [
        cast,
        c_ty,
        c_res,
        wdec::Instruction {imm_kind: wdec::IMM_MEMLANE,aux: 15,a: high,b: high,u64_val: 0xffffffffffffffff,..},
        wdec::Instruction {imm_kind: wdec::IMM_HEAP,b: high,heap_kind: wtype::HeapKind.ExactDefined,..},
        wdec::Instruction {imm_kind: wdec::IMM_BYTES16,u64_val: 0x7766554433221100,u64_val2: 0xffeeddccbbaa9988,..},
    ];
    for ins,i in cases {
        assert(wrt::compact_element_bytes(ins) >= 0);
        wrt::compact_side(p,c,ins);
        assert(c.sides[i] == ins);
    }
    assert(c.types[..] == p.val_types[..] && c.handlers[..] == p.resume_handlers[..]);
    assert(wrt::compact_element_bytes(wdec::Instruction {imm_kind: wdec::IMM_TRY_TABLE,aux: 2,..}) < 0);
    assert(wrt::compact_element_bytes(wdec::Instruction {imm_kind: 255,..}) < 0);
}

fn corrupt(eng: wrt::Engine&, m: wrt::ModuleHandle, c: wrt::CompactFunction&, bytes: const u8[:]) {
    var pc: i64 = 0;
    while c.ops[pc].form != wrt::COMPACT_SIDE { pc += 1; }
    let op = c.ops[pc];
    let origin = c.origins[pc];
    for change in 8 {
        if change == 0 { c.ops[pc].aux = 0xffffffff; }
        if change == 1 { c.ops[pc].form = 0xffff; }
        if change == 2 { c.ops[pc].opcode ^= 1; }
        if change == 3 { c.origins[pc].pc = -1; }
        if change == 4 { c.origins[pc].effect = wrt::source_effect(0xffff); }
        if change == 5 { c.origins[pc].fuel = 0; }
        if change == 6 { c.origins[pc].checkpoint = false; }
        if change == 7 { c.ops[pc].payload = 1; }
        assert(!wrt::verify_compact(eng,m,c));
        c.ops[pc] = op;
        c.origins[pc] = origin;
    }
    let work = c.work;
    c.work = 0;
    assert(!wrt::verify_compact(eng,m,c));
    c.work = work;
    c.retained_bytes += 1;
    assert(!wrt::verify_compact(eng,m,c));
    c.retained_bytes -= 1;
    let copy = m;
    assert(wrt::verify_compact(eng,copy,c));
    let duplicate,ed = wrt::engine_compile_module(eng,bytes);
    expect(ed);
    assert(wrt::prepare_function_plans(eng,duplicate) && !wrt::verify_compact(eng,duplicate,c));
    var other_pool = wdec::Module {};
    var other = wrt::Engine {pool:other_pool,..};
    expect(wrt::engine_init(other,eng.config));
    let foreign,ef = wrt::engine_compile_module(other,bytes);
    expect(ef);
    assert(wrt::prepare_function_plans(other,foreign) && !wrt::verify_compact(other,foreign,c));
    assert(wrt::verify_compact(eng,m,c));
}

fn operands(path: const u8[:], c: wrt::CompactFunction&) {
    let body = c.body;
    if ends_with(path,"/plans/wide_local.wasm") && body == 0 {
        var count: i64 = 0;
        for op in c.ops {
            if (op.opcode == 32 || op.opcode == 33) && op.form == 1 && op.aux == 70000 { count += 1; }
        }
        assert(count == 2);
    } else if ends_with(path,"/p025/memory64_boundary.wasm") && body == 1 {
        var seen = false;
        for side in c.sides {
            if side.opcode == 0x28 && side.a == 2 && side.b == 0 && side.u64_val == 0xffffffffffffffff { seen = true; }
        }
        assert(seen);
    } else if ends_with(path,"/borrow/vector_immediates.wasm") {
        if body == 0 { assert(c.targets.len == 32); }
        if body == 1 { assert(c.types.len == 1 && c.types[0] == wtype::vt_i32()); }
    } else if ends_with(path,"/table10000.wasm") { assert(c.targets.len == 10000); }
    else if ends_with(path,"/branch/try_table_normal.wasm") && body == 0 {
        assert(c.catches.len == 3);
        for entry,j in c.catches {
            assert(entry.kind == 0 && entry.has_tag && entry.tag == j && entry.label == 0);
        }
    } else if ends_with(path,"/compact/continuation_root.wasm") && body == 1 {
        assert(c.handlers.len == 1 && c.handlers[0].tag == 0 && !c.handlers[0].is_switch && c.handlers[0].label == 0);
        var found = false;
        for side in c.sides {
            if side.opcode == 0xe3 && side.a == 3 && side.aux == 0 { found = true; }
        }
        assert(found);
    } else if ends_with(path,"/compact/shuffle.wasm") && body == 0 {
        var count: i64 = 0;
        for side in c.sides {
            if side.imm_kind != wdec::IMM_BYTES16 { continue; }
            let words = [side.u64_val,side.u64_val2];
            for v,j in bytes_of(words) { assert(v == (if count == 2 { 31-j } else { 16*count+j })); }
            count += 1;
        }
        assert(count == 3);
    } else if ends_with(path,"/feature_profiles/reference_types.wasm") && body == 0 {
        var found = false;
        for side in c.sides {
            if side.opcode == 0xd0 && side.heap_kind == wtype::HeapKind.Func { found = true; }
        }
        assert(found);
    } else if ends_with(path,"/compact/cast_branch.wasm") && body == 0 {
        var cast = false;
        var has_block = false;
        for side in c.sides {
            if side.imm_kind == wdec::IMM_CAST { cast = true; }
            if side.imm_kind == wdec::IMM_BLOCK_TYPE { has_block = true; }
        }
        assert(cast && has_block);
    } else if ends_with(path,"/simd/lane_loads_oob.wasm") && body < 4 {
        let lanes: u8[4] = [5,3,2,1];
        var found = false;
        for side in c.sides {
            if side.imm_kind == wdec::IMM_MEMLANE && side.aux == lanes[body] && side.u64_val == 0 && side.b == 0 { found = true; }
        }
        assert(found);
    }
    if ends_with(path,"/table10000.wasm") || (ends_with(path,"/borrow/vector_immediates.wasm") && body == 0) {
        for t in c.targets { assert(t == 0); }
        for side in c.sides { if side.imm_kind == wdec::IMM_BR_TABLE { assert(side.b == 0); } }
    }
}

fn check_map(eng: wrt::Engine&, m: wrt::ModuleHandle, c: wrt::CompactFunction&, path: const u8[:], line: u8[>..]&) {
    var map = wrt::CompactMap {};
    let large: i64 = 0x7fffffffffffffff;
    let status = wrt::prepare_compact_map(eng,m,c,map,large,large);
    if status != wrt::CompactStatus.Ready {
        assert(map.engine == 0 && map.successors.len == 0 && map.targets.len == 0 && map.source_to_compact.len == 0);
        assert(status == wrt::CompactStatus.Unsupported || status == wrt::CompactStatus.Budget);
        format(line,if status == wrt::CompactStatus.Unsupported { " Unsupported" } else { " Budget" });
        return;
    }
    let valid = wrt::verify_compact_map(eng,m,c,map);
    let n = c.ops.len;
    assert(wrt::compact_destination(map,n) == n && wrt::compact_next_source(map,n) == n);
    for edge in [n,n+1,large,-1] {
        let _,_,event = wrt::compact_events(map,edge);
        let _,present = wrt::compact_targets(map,edge);
        assert(!event && !present);
        if edge != n { assert(wrt::compact_destination(map,edge) == -1 && wrt::compact_next_source(map,edge) == -1); }
    }
    format(line," ",map.work," ",map.retained_bytes," ",if valid { 1 } else { 0 });
    for pc in n {
        let start,end,ok = wrt::compact_events(map,pc);
        assert(ok && start == pc && end == pc+1);
        assert(wrt::compact_next_source(map,pc) == pc && wrt::compact_destination(map,pc) == pc);
        let targets,present = wrt::compact_targets(map,pc);
        assert(present);
        line.append(" /");
        for t in targets { format(line,t,"."); }
    }
    let work = c.work+map.work;
    let peak = c.retained_bytes+map.retained_bytes+24*n;
    assert(!wrt::verify_compact_map(eng,m,c,map,map.work,map.retained_bytes));
    assert(wrt::prepare_compact_map(eng,m,c,map,work-1,large) == wrt::CompactStatus.Budget);
    assert(wrt::prepare_compact_map(eng,m,c,map,large,peak-1) == wrt::CompactStatus.Budget);
    assert(wrt::prepare_compact_map(eng,m,c,map,work,peak) == wrt::CompactStatus.Ready);
    if ends_with(path,"/p037/control-edges.wasm") && c.body == 0 {
        assert(n == 16 && valid);
        for change in 6 {
            assert(wrt::prepare_compact_map(eng,m,c,map) == wrt::CompactStatus.Ready);
            if change == 0 { map.source_to_compact[0] = 1; }
            if change == 1 { map.targets[0] = large; }
            if change == 2 {
                map.successors[0].first = large;
                let _,present = wrt::compact_targets(map,0);
                assert(!present);
            }
            if change == 3 { map.engine += 1; }
            if change == 4 { map.source.index += 1; }
            if change == 5 { map.compact_to_source.clear(); }
            assert(!wrt::verify_compact_map(eng,m,c,map));
        }
        let saved = c.work;
        c.work = wrt::COMPACT_WORK+1;
        assert(wrt::prepare_compact_map(eng,m,c,map,large,large) == wrt::CompactStatus.Budget);
        c.work = saved;
        let size = c.retained_bytes;
        c.retained_bytes = wrt::COMPACT_BYTES+1;
        assert(wrt::prepare_compact_map(eng,m,c,map,large,large) == wrt::CompactStatus.Budget);
        c.retained_bytes = size;
    }
}

fn integer(ty: wtype::ValType) -> bool {
    return ty.kind == wtype::ValKind.I32 || ty.kind == wtype::ValKind.I64;
}

fn check_controls(eng: wrt::Engine&, m: wrt::ModuleHandle, c: wrt::CompactFunction&, path: const u8[:], line: u8[>..]&) {
    let large: i64 = 0x7fffffffffffffff;
    var plan = wrt::CompactControls {};
    let result = wrt::prepare_compact_controls(eng,m,c,plan,large,large,integer);
    line.append(" |");
    if result != wrt::CompactStatus.Ready {
        assert(plan.blocks.len == 0 && plan.engine == 0 && result == wrt::CompactStatus.Unsupported);
        line.append(" Unsupported");
        return;
    }
    let valid = wrt::verify_compact_controls(eng,m,c,plan,large,large,integer);
    format(line," ",plan.work," ",plan.retained_bytes," ",if valid { 1 } else { 0 });
    for b,pc in plan.blocks {
        if b.present { format(line," ",pc,".",b.params,".",b.results,".",b.end,".",b.other); }
    }
    let work = plan.work;
    let bytes = plan.retained_bytes;
    assert(!wrt::verify_compact_controls(eng,m,c,plan,work-1,large,integer));
    assert(!wrt::verify_compact_controls(eng,m,c,plan,large,bytes,integer));
    assert(wrt::prepare_compact_controls(eng,m,c,plan,work-1,large,integer) == wrt::CompactStatus.Budget);
    assert(wrt::prepare_compact_controls(eng,m,c,plan,large,bytes-1,integer) == wrt::CompactStatus.Budget);
    assert(wrt::prepare_compact_controls(eng,m,c,plan,work,bytes,integer) == wrt::CompactStatus.Ready);
    if !ends_with(path,"/p040/multivalue_loop.wasm") || c.body != 0 { return; }
    assert(plan.blocks.len == 16 && valid);
    assert(plan.blocks[2] == wrt::CompactBlock {true,2,2,14,0xffffffff});
    assert(plan.blocks[3] == wrt::CompactBlock {true,2,2,13,0xffffffff});
    for damage in 11 {
        if damage == 0 { plan.blocks[2].params = 1; }
        if damage == 1 { plan.blocks[2].results = 1; }
        if damage == 2 { plan.blocks[2].end = 13; }
        if damage == 3 { plan.blocks[2].other = 4; }
        if damage == 4 { plan.blocks[2].present = false; }
        if damage == 5 { plan.blocks[4] = plan.blocks[2]; }
        if damage == 6 { plan.work += 1; }
        if damage == 7 { plan.retained_bytes += 1; }
        if damage == 8 { plan.engine += 1; }
        if damage == 9 { plan.body += 1; }
        if damage == 10 { plan.source.index += 1; }
        assert(!wrt::verify_compact_controls(eng,m,c,plan,large,large,integer));
        assert(wrt::prepare_compact_controls(eng,m,c,plan,work,bytes,integer) == wrt::CompactStatus.Ready);
    }
    let b = eng.pool.bodies[eng.modules[m.index].bodies_start];
    let ins = eng.pool.insns[b.insns_start+2];
    var remaining: i64 = 3;
    var visits: i64 = 0;
    let limited,_,_ = wrt::compact_arities(eng,m.index,ins,remaining) { ty =>
        visits += 1;
        integer(ty)
    };
    assert(limited == wrt::CompactStatus.Budget && visits == 0);
    remaining = 4;
    let exact,p,r = wrt::compact_arities(eng,m.index,ins,remaining,integer);
    assert(exact == wrt::CompactStatus.Ready && remaining == 0 && p == 2 && r == 2);
    remaining = 4;
    let declined,_,_ = wrt::compact_arities(eng,m.index,ins,remaining) { ty =>
        let _ = ty;
        false
    };
    assert(declined == wrt::CompactStatus.Unsupported);
}

fn prefixes(eng: const wrt::Engine&, m: wrt::ModuleHandle, path: const u8[:]) {
    var calls = wrt::CompactCallTypes {};
    assert(wrt::prepare_compact_call_types(eng,m,calls));
    var p = wrt::CompactPrefix {};
    let large: i64 = 0x7fffffffffffffff;
    let a,_ = wrt::compact_prefix_cost(large,0);
    let b,_ = wrt::compact_prefix_cost(0,large);
    assert(a < 0 && b < 0);
    for body in eng.modules[m.index].bodies_len {
        let status = wrt::prepare_compact_prefix(eng,m,body,calls,p);
        if status != wrt::CompactStatus.Ready {
            assert(p.engine == 0 && p.body == -1 && p.ops.len == 0);
            if status == wrt::CompactStatus.Budget { print("prefix ",body," Budget"); }
            else {
                assert(status == wrt::CompactStatus.Unsupported);
                print("prefix ",body," Unsupported");
            }
            continue;
        }
        let work = p.work;
        let bytes = p.bytes;
        assert(wrt::prepare_compact_prefix(eng,m,body,calls,p,work-1,bytes) == wrt::CompactStatus.Budget);
        assert(wrt::prepare_compact_prefix(eng,m,body,calls,p,work,bytes-1) == wrt::CompactStatus.Budget);
        assert(p.ops.len == 0 && p.source.pool == 0);
        assert(wrt::prepare_compact_prefix(eng,m,body,calls,p,work,bytes) == wrt::CompactStatus.Ready);
        var line: u8[>..] = [];
        format(line,"prefix ",body," ",p.type_index," ",p.work," ",p.bytes," ",if p.has_calls { 1 } else { 0 },
               " ",p.boundary.pc," ",p.boundary.opcode);
        for op in p.ops { format(line," ",op.opcode,".",op.form,".",op.aux,".",op.payload); }
        print(line);
        if body == 0 && ends_with(path,"/integration_gc_prefix.wasm") {
            assert(p.ops.len == 67 && p.boundary.pc == 67 && p.boundary.opcode == 0xfb00);
            for damage in 14 {
                if damage == 0 { p.engine ^= 1; }
                if damage == 1 { p.source.index += 1; }
                if damage == 2 { p.body = large; }
                if damage == 3 { p.type_index = large; }
                if damage == 4 { p.ops[0].aux ^= 1; }
                if damage == 5 { p.boundary.pc -= 1; }
                if damage == 6 { p.boundary.opcode ^= 1; }
                if damage == 7 { p.boundary.fuel = 0; }
                if damage == 8 { p.boundary.checkpoint = false; }
                if damage == 9 { p.work = large; }
                if damage == 10 { p.bytes += 1; }
                if damage == 11 { p.has_calls = !p.has_calls; }
                if damage == 12 { p.ops[0].form = 0xffff; }
                if damage == 13 { p.boundary.effect.roots = !p.boundary.effect.roots; }
                assert(!wrt::verify_compact_prefix(eng,m,calls,p));
                assert(wrt::prepare_compact_prefix(eng,m,body,calls,p) == wrt::CompactStatus.Ready);
            }
        }
    }
}

fn check_leaves(eng: wrt::Engine&, m: wrt::ModuleHandle, path: const u8[:]) {
    let n = eng.modules[m.index].bodies_len;
    let charge = wrt::compact_leaf_charge(n);
    var leaves = wrt::CompactLeaves {};
    var line: u8[>..] = [];
    format(line,"leaf ",charge);
    if wrt::prepare_compact_leaves(eng,m,leaves) {
        assert(wrt::verify_compact_leaves(eng,m,leaves));
        format(line," ",leaves.bytes," 56 24");
        for entry in leaves.entries {
            if entry.body >= 0 {
                format(line," ",entry.body,".",entry.multiplier as! i32,".",entry.addend as! i32);
            }
        }
    } else {
        assert(leaves.engine == 0 && leaves.entries.len == 0 && leaves.bytes == 0);
    }
    print(line);
    if !ends_with(path,"/p050/stack_calls.wasm") { return; }
    let large: i64 = 0x7fffffffffffffff;
    for damage in 7 {
        assert(wrt::prepare_compact_leaves(eng,m,leaves));
        assert(wrt::verify_compact_leaves(eng,m,leaves));
        if damage == 0 { leaves.engine += 1; }
        if damage == 1 { leaves.source.index += 1; }
        if damage == 2 { leaves.entries[0] = wrt::CompactLeaf {}; }
        if damage == 3 { leaves.entries[0].multiplier += 1; }
        if damage == 4 { leaves.entries[0].body = large; }
        if damage == 5 { leaves.bytes += 1; }
        if damage == 6 { leaves.entries.clear(); }
        assert(!wrt::verify_compact_leaves(eng,m,leaves));
    }
    assert(!wrt::prepare_compact_leaves(eng,m,leaves,0,wrt::COMPACT_BYTES));
    assert(!wrt::prepare_compact_leaves(eng,m,leaves,wrt::COMPACT_WORK,1));
    assert(wrt::prepare_compact_leaves(eng,m,leaves));
    assert(!wrt::verify_compact_leaves(eng,m,leaves,wrt::COMPACT_WORK,leaves.bytes));
    assert(wrt::recognize_compact_leaf(eng,m,0).body == 0);
    for body in 1..6 { assert(wrt::recognize_compact_leaf(eng,m,body).body < 0); }

    // P050: all six leaf boundaries restore the logical activation on cancel and fuel exhaustion
    for mode in 2 {
        let fuel_stop = mode == 1;
        for pc in 6 {
            var s = wrt::Store {};
            wrt::store_init(s,eng);
            wrt::reset_performance_counters(s);
            let inst,ei = wrt::instantiate_module(eng,s,m);
            expect(ei);
            let target,ft = wrt::store_export_func(s,inst,"step");
            let caller,fc = wrt::store_export_func(s,inst,"run");
            expect(ft);
            expect(fc);
            s.stack.push(wtype::val_i32(5));
            expect(wrt::push_guest_frame(eng,s,caller.addr,0));
            s.frames[0].ip = s.frames[0].entry_ip+3;
            s.stack.push(wtype::val_i32(91));
            s.stack.push(wtype::val_i32(5));
            s.fuel_active = true;
            s.fuel_remaining = 6;
            let ok,err = wrt::try_compact_leaf(eng,s,leaves,inst,target) { cur =>
                if cur == pc {
                    if fuel_stop { s.fuel_remaining = 0; }
                    else { wrt::store_cancel(s); }
                }
            };
            assert(!ok && err.kind == wtype::ErrorKind.ResourceLimit);
            assert(err.msg == (if fuel_stop { "fuel exhausted" } else { "execution cancelled" }));
            assert(s.frames.len == 2);
            assert(s.frames[0].ip-s.frames[0].entry_ip == 3);
            let frame = s.frames[1];
            assert(s.funcs[frame.func_addr].local_idx == 0);
            assert(frame.ip-frame.entry_ip == pc && frame.stack_base == 1);
            assert(frame.locals_count == 1 && s.locals[frame.locals_base] == wtype::val_i32(5));
            assert(s.labels.len == frame.labels_base+1 && s.labels[frame.labels_base].opcode == 0x00);
            let expected_fuel: u64 = if fuel_stop { 0 } else { (6-pc) as u64 };
            assert(s.fuel_remaining == expected_fuel);
            if pc == 0 { assert(s.stack.len == 1 && s.stack[0] == wtype::val_i32(91)); }
            else if pc == 1 { assert(s.stack.len == 2 && s.stack[0] == wtype::val_i32(91) && s.stack[1] == wtype::val_i32(5)); }
            else if pc == 2 { assert(s.stack.len == 3 && s.stack[0] == wtype::val_i32(91) && s.stack[1] == wtype::val_i32(5) && s.stack[2] == wtype::val_i32(3)); }
            else if pc == 3 { assert(s.stack.len == 2 && s.stack[0] == wtype::val_i32(91) && s.stack[1] == wtype::val_i32(15)); }
            else if pc == 4 { assert(s.stack.len == 3 && s.stack[0] == wtype::val_i32(91) && s.stack[1] == wtype::val_i32(15) && s.stack[2] == wtype::val_i32(1)); }
            else { assert(s.stack.len == 2 && s.stack[0] == wtype::val_i32(91) && s.stack[1] == wtype::val_i32(16)); }
            assert(wrt::performance_counters(s).compact_steps == pc as u64);
        }
    }
    // Success and short-fuel decline checks on the same leaf
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    wrt::reset_performance_counters(s);
    let inst,ei = wrt::instantiate_module(eng,s,m);
    expect(ei);
    let target,ft = wrt::store_export_func(s,inst,"step");
    let caller,fc = wrt::store_export_func(s,inst,"run");
    expect(ft);
    expect(fc);
    s.stack.push(wtype::val_i32(5));
    expect(wrt::push_guest_frame(eng,s,caller.addr,0));
    s.stack.push(wtype::val_i32(91));
    s.stack.push(wtype::val_i32(5));
    s.fuel_active = true;
    s.fuel_remaining = 5;
    let short_ok,short_err = wrt::try_compact_leaf(eng,s,leaves,inst,target) { cur => let _ = cur; };
    assert(!short_ok && wtype::err_is_ok(short_err) && s.frames.len == 1 && s.stack.len == 2 && s.fuel_remaining == 5);
    s.fuel_remaining = 6;
    let run_ok,run_err = wrt::try_compact_leaf(eng,s,leaves,inst,target) { cur => let _ = cur; };
    assert(run_ok && wtype::err_is_ok(run_err) && s.frames.len == 1 && s.fuel_remaining == 0);
    assert(s.stack.len == 2 && s.stack[0] == wtype::val_i32(91) && s.stack[1] == wtype::val_i32(16));
    assert(wrt::performance_counters(s).compact_steps == 6);
}

fn check_fusions(eng: wrt::Engine&, m: wrt::ModuleHandle, path: const u8[:]) {
    let count = eng.modules[m.index].bodies_len;
    var c = wrt::CompactFunction {};
    var map = wrt::CompactMap {};
    var f = wrt::CompactFusions {};
    for body in count {
        var line: u8[>..] = [];
        format(line,"fusion ",body);
        var st = wrt::prepare_compact(eng,m,body,c);
        if st == wrt::CompactStatus.Ready {
            st = wrt::prepare_compact_map(eng,m,c,map);
        }
        if st == wrt::CompactStatus.Ready {
            st = wrt::prepare_compact_fusions(eng,m,c,map,f);
        }
        if st != wrt::CompactStatus.Ready {
            assert(f.patterns.len == 0 && f.starts.len == 0 && f.bytes == 0 && f.work == 0);
            format(line,if st == wrt::CompactStatus.Budget { " Budget" } else { " Unsupported" });
        } else if f.patterns.len > 0 {
            assert(wrt::verify_compact_fusions(eng,m,c,map,f));
            format(line," ",f.work," ",f.bytes," 64 24");
            for p in f.patterns {
                if p.length == 3 {
                    format(line," ",p.first,".",p.input,".",p.rhs);
                } else {
                    format(line," ",p.first,".",p.input,".",p.rhs as! i32,".",p.output);
                }
            }
        }
        print(line);
    }
    if !ends_with(path,"/p047/p047_const_local_set.wasm") { return; }
    assert(wrt::prepare_compact(eng,m,0,c) == wrt::CompactStatus.Ready);
    assert(wrt::prepare_compact_map(eng,m,c,map) == wrt::CompactStatus.Ready);
    for damage in 7 {
        assert(wrt::prepare_compact_fusions(eng,m,c,map,f) == wrt::CompactStatus.Ready && f.patterns.len == 1);
        assert(wrt::verify_compact_fusions(eng,m,c,map,f));
        if damage == 0 { f.starts[0] = 0; }
        if damage == 1 { f.starts[1] = 1; }
        if damage == 2 { f.starts[0] = 65535; }
        if damage == 3 { f.patterns[0] = wrt::CompactPattern {0,4,0,7,1}; }
        if damage == 4 { f.work += 1; }
        if damage == 5 { f.bytes += 1; }
        if damage == 6 { f.patterns.clear(); }
        assert(!wrt::verify_compact_fusions(eng,m,c,map,f));
    }
    assert(wrt::prepare_compact_fusions(eng,m,c,map,f,0,wrt::COMPACT_BYTES) == wrt::CompactStatus.Budget);
    assert(wrt::prepare_compact_fusions(eng,m,c,map,f,wrt::COMPACT_WORK,1) == wrt::CompactStatus.Budget);
    assert(wrt::prepare_compact_fusions(eng,m,c,map,f) == wrt::CompactStatus.Ready && f.patterns.len == 1);
    assert(!wrt::verify_compact_fusions(eng,m,c,map,f,wrt::COMPACT_WORK,f.bytes));
    let one_i32: wtype::ValType[1] = [wtype::vt_i32()];
    var entries: bool[>..] = [];
    entries.resize(c.ops.len+1,false);
    assert(wrt::recognize_fusion(c.ops,0,one_i32,one_i32,entries).length == 4);
    for pc in 1..4 {
        entries[pc] = true;
        assert(wrt::recognize_fusion(c.ops,0,one_i32,one_i32,entries).length == 0);
        entries[pc] = false;
    }

    // P047: internal cancellation at stages 1..4 materializes completed pure prefix
    let pattern = wrt::CompactPattern {0,4,0,0x7fffffff,1};
    for stage in 1..4 {
        var s = wrt::Store {};
        wrt::store_init(s,eng);
        wrt::reset_performance_counters(s);
        let inst,ei = wrt::instantiate_module(eng,s,m);
        expect(ei);
        let f_handle,found = wrt::store_export_func(s,inst,"run");
        expect(found);
        s.stack.push(wtype::val_i32(0x7fffffff));
        expect(wrt::push_guest_frame(eng,s,f_handle.addr,0));
        s.frames[0].ip = s.frames[0].entry_ip+1;
        s.stack.push(wtype::val_i32(91));
        s.fuel_active = true;
        s.fuel_remaining = 10;
        let err = wrt::execute_compact_fusion(s,pattern) { cur =>
            if cur == stage { wrt::store_cancel(s); }
        };
        assert(err.kind == wtype::ErrorKind.ResourceLimit && err.msg == "execution cancelled");
        assert(s.frames[0].ip-s.frames[0].entry_ip == stage);
        assert(s.fuel_remaining == (11-stage) as u64);
        assert(s.locals[s.frames[0].locals_base+1] == wtype::val_i32(0));
        if stage == 1 { assert(s.stack.len == 2 && s.stack[0] == wtype::val_i32(91) && s.stack[1] == wtype::val_i32(0x7fffffff)); }
        else if stage == 2 { assert(s.stack.len == 3 && s.stack[0] == wtype::val_i32(91) && s.stack[1] == wtype::val_i32(0x7fffffff) && s.stack[2] == wtype::val_i32(0x7fffffff)); }
        else { assert(s.stack.len == 2 && s.stack[0] == wtype::val_i32(91) && s.stack[1] == wtype::val_i32(-2)); }
    }
    // Success and short-fuel decline checks on the same fusion
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst,ei = wrt::instantiate_module(eng,s,m);
    expect(ei);
    let f_handle,found = wrt::store_export_func(s,inst,"run");
    expect(found);
    s.stack.push(wtype::val_i32(0x7fffffff));
    expect(wrt::push_guest_frame(eng,s,f_handle.addr,0));
    s.frames[0].ip = s.frames[0].entry_ip+1;
    s.stack.push(wtype::val_i32(91));
    s.fuel_active = true;
    s.fuel_remaining = 2;
    expect(wrt::execute_compact_fusion(s,pattern) { cur => let _ = cur; });
    assert(s.frames[0].ip-s.frames[0].entry_ip == 1 && s.stack.len == 2 && s.stack[1] == wtype::val_i32(0x7fffffff));
    let _ = s.stack.pop();
    s.fuel_remaining = 10;
    expect(wrt::execute_compact_fusion(s,pattern) { cur => let _ = cur; });
    assert(s.frames[0].ip-s.frames[0].entry_ip == 4 && s.fuel_remaining == 7);
    assert(s.stack.len == 1 && s.stack[0] == wtype::val_i32(91));
    assert(s.locals[s.frames[0].locals_base+1] == wtype::val_i32(-2));
}

fn check_module(eng: wrt::Engine&, m: wrt::ModuleHandle, path: const u8[:], input: const u8[:]) {
    var pm = wrt::PreparedCompactModule {};
    var calls = wrt::CompactCallTypes {};
    var memories = wrt::CompactMemoryTypes {};
    let has_calls = wrt::prepare_compact_call_types(eng,m,calls);
    let has_mems = wrt::prepare_compact_memory_types(eng,m,memories);
    var line: u8[>..] = [];
    line.append("module");
    if wrt::prepare_compact_module(eng,m,pm) {
        assert(has_calls && has_mems && wrt::verify_compact_module(eng,m,calls,memories,pm));
        var accepted: i64 = 0;
        for s in pm.slots { if s.kind != wrt::PREPARED_NONE { accepted += 1; } }
        format(line," ",accepted," ",pm.declined," ",pm.attempted_work," ",pm.retained_bytes," ",if pm.has_inline { 1 } else { 0 });
        for s in pm.slots {
            if s.kind == wrt::PREPARED_NONE { line.append(" -"); }
            else if s.kind == wrt::PREPARED_WHOLE {
                format(line," W.",if s.has_calls { 1 } else { 0 },".",if s.has_memory { 1 } else { 0 },".",if s.has_fusions { 1 } else { 0 });
            } else {
                format(line," P.",s.prefix_bytes,".",if s.has_calls { 1 } else { 0 });
            }
        }
    } else {
        assert(pm.slots.len == 0 && pm.retained_bytes == 0 && pm.attempted_work == 0 && !pm.has_inline);
    }
    print(line);

    let large: i64 = 0x7fffffffffffffff;
    if ends_with(path,"/p043/scalar-widths.wasm") {
        // P045: 18 whole-module certificate corruption cases
        for damage in 18 {
            assert(wrt::prepare_compact_module(eng,m,pm));
            assert(wrt::verify_compact_module(eng,m,calls,memories,pm));
            let s0 = pm.slots[0];
            assert(s0.kind == wrt::PREPARED_WHOLE);
            if damage == 0 { pm.ops[s0.ops_start].form = 0xffff; }
            else if damage == 1 {
                var idx = s0.ops_start;
                while pm.ops[idx].form != wrt::COMPACT_SIDE { idx += 1; }
                pm.ops[idx].aux = 0xffffffff;
            }
            else if damage == 2 { pm.origins[s0.ops_start].checkpoint = false; }
            else if damage == 3 { pm.origins[s0.ops_start].fuel = 0; }
            else if damage == 4 { pm.slots[0].source.index += 1; }
            else if damage == 5 { pm.s2c[s0.s2c_start] = 1; }
            else if damage == 6 { pm.slots[0].blk_len = 0; }
            else if damage == 7 { pm.slots[0].acc_len = 0; }
            else if damage == 8 { pm.slots[0].has_calls = !pm.slots[0].has_calls; }
            else if damage == 9 { pm.retained_bytes = large; }
            else if damage == 10 { pm.attempted_work += 1; }
            else if damage == 11 { pm.declined += 1; }
            else if damage == 12 { let _ = pm.slots.pop(); }
            else if damage == 13 {
                let tmp = pm.slots[0];
                pm.slots[0] = pm.slots[1];
                pm.slots[1] = tmp;
            }
            else if damage == 14 { pm.mtargets[s0.mtgt_start] = large; }
            else if damage == 15 { pm.succs[s0.succ_start].first = large; }
            else if damage == 16 { pm.slots[0].c2s_len = 0; }
            else if damage == 17 { pm.origins[s0.ops_start].effect = wrt::source_effect(0xe6); }
            assert(!wrt::verify_compact_module(eng,m,calls,memories,pm));
        }
    } else if ends_with(path,"/p115/handoff.wasm") {
        // P045: 6 prefix corruption cases + foreign module check + overflow charge
        for damage in 6 {
            assert(wrt::prepare_compact_module(eng,m,pm));
            var pi: i64 = -1;
            for slot,j in pm.slots {
                if slot.kind == wrt::PREPARED_PREFIX { pi = j; break; }
            }
            assert(pi >= 0);
            if damage == 0 { pm.slots[pi].prefix_boundary.pc -= 1; }
            else if damage == 1 { pm.slots[pi].prefix_boundary.checkpoint = false; }
            else if damage == 2 { pm.ops[pm.slots[pi].ops_start].form = 0xffff; }
            else if damage == 3 { pm.slots[pi].prefix_bytes = large; }
            else if damage == 4 { pm.slots[pi].has_calls = !pm.slots[pi].has_calls; }
            else if damage == 5 { pm.slots[pi].body = large; }
            assert(!wrt::verify_compact_module(eng,m,calls,memories,pm));
        }
        assert(wrt::prepare_compact_module(eng,m,pm));
        var opool = wdec::Module {};
        var oeng = wrt::Engine {pool:opool,..};
        expect(wrt::engine_init(oeng,eng.config));
        let om,oe = wrt::engine_compile_module(oeng,input);
        expect(oe);
        assert(wrt::prepare_function_plans(oeng,om));
        var ocalls = wrt::CompactCallTypes {};
        var omems = wrt::CompactMemoryTypes {};
        assert(wrt::prepare_compact_call_types(oeng,om,ocalls));
        assert(wrt::prepare_compact_memory_types(oeng,om,omems));
        assert(!wrt::verify_compact_module(oeng,om,ocalls,omems,pm));
        assert(wrt::compact_preparation_charge(eng,m,eng.modules[m.index].bodies_start,large,wrt::COMPACT_WORK) < 0);
    } else if ends_with(path,"/integration_numeric_control.wasm") {
        // P045: all four lowering and verifier faults discard partial publication and fall back cleanly
        let faults: u8[4] = [wrt::COMPACT_FAULT_LOWER_ALLOC,wrt::COMPACT_FAULT_LOWER_WORK,
                             wrt::COMPACT_FAULT_VERIFY_ALLOC,wrt::COMPACT_FAULT_VERIFY_WORK];
        for fault in faults {
            assert(!wrt::prepare_compact_module(eng,m,pm,fault));
            assert(pm.slots.len == 0 && pm.retained_bytes == 0 && pm.attempted_work == 0 && !pm.has_inline);
            var s = wrt::Store {};
            wrt::store_init(s,eng);
            wrt::reset_performance_counters(s);
            let inst,ei = wrt::instantiate_module(eng,s,m);
            expect(ei);
            let f,ef = wrt::store_export_func(s,inst,"run");
            expect(ef);
            let arg: wtype::Value[1] = [wtype::val_i32(32)];
            let out = wrt::invoke_func(eng,s,f.addr,arg);
            expect(out.err);
            assert(out.kind == wrt::OutcomeKind.Returned && out.results_len == 1);
            assert(s.last_results[out.results_start] == wtype::val_i32(64));
            assert(wrt::performance_counters(s).compact_steps == 0);
        }
    } else if ends_with(path,"/integration_ref_entry_control.wasm") {
        assert(!wrt::prepare_compact_module(eng,m,pm));
        assert(pm.slots.len == 0 && pm.retained_bytes == 0);
    } else if ends_with(path,"/integration_gc_prefix.wasm") {
        // Feature-disabled MVP engine rejects GC fixture and invalid binary
        var mpool = wdec::Module {};
        var meng = wrt::Engine {pool:mpool,..};
        var mcfg = wtype::config_default();
        mcfg.features = wtype::features_mvp();
        expect(wrt::engine_init(meng,mcfg));
        let _,egc = wrt::engine_compile_module(meng,input);
        assert(!wtype::err_is_ok(egc));
        let bad: u8[11] = [0,0x61,0x73,0x6d,1,0,0,0,0x0a,1,0xff];
        let _,ebad = wrt::engine_compile_module(meng,bad);
        assert(!wtype::err_is_ok(ebad));
    } else if ends_with(path,"/compact/long_metadata.wasm") {
        assert(!wrt::prepare_compact_module(eng,m,pm));
        assert(pm.slots.len == 0 && pm.retained_bytes == 0);
    }
}

fn main() {
    wide();
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool:pool,..};
    var cfg = wtype::config_all_phase3();
    cfg.limits.max_locals = 70001;
    expect(wrt::engine_init(eng,cfg));
    let argv = args();
    var c = wrt::CompactFunction {};
    let large: i64 = 0x7fffffffffffffff;
    for i in 1..argv.len {
        var input: u8[>..] = [];
        assert(read_file(argv[i],input));
        let m,ec = wrt::engine_compile_module(eng,input);
        expect(ec);
        assert(wrt::prepare_compact(eng,m,0,c) == wrt::CompactStatus.Plan);
        rejected(c);
        assert(wrt::prepare_function_plans(eng,m));
        assert(wrt::prepare_compact(eng,m,large,c) == wrt::CompactStatus.Plan);
        check_module(eng,m,argv[i],input);
        check_leaves(eng,m,argv[i]);
        check_fusions(eng,m,argv[i]);
        prefixes(eng,m,argv[i]);
        let count = eng.modules[m.index].bodies_len;
        for body in count {
            let result = wrt::prepare_compact(eng,m,body,c,large,large);
            if result == wrt::CompactStatus.Budget {
                rejected(c);
                if ends_with(argv[i],"/compact/long_metadata.wasm") { fallback(eng,m,false); }
                print(body," Budget");
                continue;
            }
            assert(result == wrt::CompactStatus.Ready);
            var line: u8[>..] = [];
            format(line,body," ",c.type_index," ",c.work," ",c.retained_bytes," ",c.ops.len," ",c.sides.len);
            for op in c.ops {
                format(line," ",op.opcode,".",op.form,".",op.aux,".",op.payload);
            }
            check_map(eng,m,c,argv[i],line);
            check_controls(eng,m,c,argv[i],line);
            print(line);
            operands(argv[i],c);
            if ends_with(argv[i],"/p025/memory64_boundary.wasm") && body == 1 { corrupt(eng,m,c,input); }
            for side,j in c.sides {
                c.sides[j].u64_val ^= 1;
                assert(!wrt::verify_compact(eng,m,c));
                c.sides[j] = side;
            }
            if c.targets.len > 0 {
                c.targets[0] ^= 1;
                assert(!wrt::verify_compact(eng,m,c));
                c.targets[0] ^= 1;
            }
            let work = c.work;
            let bytes = c.retained_bytes;
            assert(wrt::prepare_compact(eng,m,body,c,work-1,large) == wrt::CompactStatus.Budget);
            rejected(c);
            assert(wrt::prepare_compact(eng,m,body,c,large,bytes-1) == wrt::CompactStatus.Budget);
            rejected(c);
            if ends_with(argv[i],"/cursor/multivalue_branch.wasm") && body == 0 { fallback(eng,m,true); }
            assert(wrt::prepare_compact(eng,m,body,c,work,bytes) == wrt::CompactStatus.Ready);
            assert(c.work == work && c.retained_bytes == bytes && wrt::verify_compact(eng,m,c));
        }
    }
}
