import std;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.inspect;
import runtime.plan;

fn expect(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

fn charge(eng: const wrt::Engine&, m: wrt::ModuleHandle) -> i64 {
    let n,e = wrt::module_function_plan_bytes(eng,m);
    expect(e);
    return n;
}

fn effects(eng: wrt::Engine&, m: wrt::ModuleHandle) {
    let unknown = wrt::source_effect(0xffff);
    assert(unknown.family == wrt::EffectFamily.Barrier && unknown.roots && unknown.materialize && unknown.may_trap);
    var events = wrt::PreparedEffect {};
    assert(wrt::effect_metadata_bytes(0x7fffffffffffffff) == -1);
    let bytes = wrt::effect_metadata_bytes(6);
    let mark = eng.controls.len;
    assert(!wrt::prepare_effects(eng,m,0,11,bytes,events));
    assert(!wrt::prepare_effects(eng,m,0,12,bytes-1,events));
    assert(events.source.len == 0 && eng.controls.len == mark);
    for change in 9 {
        assert(wrt::prepare_effects(eng,m,0,12,bytes,events));
        assert(wrt::verify_effects(eng,m,0,events));
        assert(!wrt::numeric_region_eligible(eng,m,0,events));
        if change == 0 { events.source[2].pc = -1; }
        else if change == 1 {
            let swap = events.source[3];
            events.source[3] = events.source[2];
            events.source[2] = swap;
        } else if change == 2 { let _ = events.source.pop(); }
        else if change == 3 { events.source[2].effect = wrt::source_effect(0x41); }
        else if change == 4 { events.source[4].materialization_point = false; }
        else if change == 5 { events.source[1].fuel_charge = 0; }
        else if change == 6 { events.source[3].cancellation_checkpoint = false; }
        else if change == 7 { events.source[0].destinations.end = 1; }
        else { events.source[0].transient_stack_peak = 0; }
        assert(!wrt::verify_effects(eng,m,0,events));
    }
}

fn replay(eng: wrt::Engine&, m: wrt::ModuleHandle, index: i64) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let i,ei = wrt::instantiate_module(eng,s,m);
    expect(ei);
    let f,found = wrt::store_instance_export(s,i,"run");
    assert(found);
    let empty: wtype::Value[0] = [];
    let out = wrt::invoke_func(eng,s,f.addr,empty);
    expect(out.err);
    assert(out.kind == wrt::OutcomeKind.Returned && out.results_len == (if index == 1 { 2 } else { 1 }));
    assert(s.last_results[out.results_start] == wtype::val_i32(if index == 2 { 42 } else { 7 }));
    if index == 1 { assert(s.last_results[out.results_start+1] == wtype::val_i64(9)); }
}

fn classify(path: const u8[:]) {
    var keys: u8[>..] = [];
    assert(read_file(path,keys) && keys.len == 65536);
    for expected,op in keys {
        let effect = wrt::source_effect(op as u16);
        let family: u8 = match effect.family {
            Numeric => 0, NumericTrap => 1, Local => 2, ReadMemory => 3,
            WriteMemory => 4, Call => 5, Control => 6, Barrier => 7,
        };
        var actual = family;
        if effect.may_trap { actual |= 8; }
        if effect.roots { actual |= 16; }
        if effect.materialize { actual |= 32; }
        if effect.logical_call { actual |= 64; }
        if actual != expected { print("effect ",op," ",actual," expected ",expected); exit(1); }
    }
}

fn main() {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    var cfg = wtype::config_all_phase3();
    cfg.limits.max_locals = 70001;
    expect(wrt::engine_init(eng,cfg));
    let argv = args();
    classify(argv[1]);
    for index in 0..argv.len-2 {
        var bytes: u8[>..] = [];
        assert(read_file(argv[index+2],bytes));
        let m,ec = wrt::engine_compile_module(eng,bytes);
        expect(ec);
        let copy = m;
        let before = charge(eng,m);
        let nf = eng.function_plans.len;
        let nl = eng.label_plans.len;
        let np = eng.plans.len;
        if index == 0 { effects(eng,m); }
        let bodies = eng.modules[m.index].bodies_len;
        if bodies > 0 { assert(!wrt::prepare_function_plans(eng,m,0,1048576)); }
        assert(!wrt::prepare_function_plans(eng,m,100000,0));
        if index == 3 {
            assert(!wrt::prepare_function_plans(eng,m,38,264));
            assert(!wrt::prepare_function_plans(eng,m,39,263));
        }
        assert(eng.plans.len == np && eng.function_plans.len == nf && eng.label_plans.len == nl);
        assert(wrt::function_plan_index(eng,copy,0) == -1 && charge(eng,copy) == before);
        if index < 2 { replay(eng,m,index); }
        let prepared = wrt::prepare_function_plans(eng,m);
        if index == argv.len-5 || index == argv.len-3 {
            assert(!prepared && eng.plans.len == np && eng.function_plans.len == nf && eng.label_plans.len == nl);
            print(before," ",charge(eng,copy));
            continue;
        }
        assert(prepared && wrt::prepare_function_plans(eng,copy));
        assert(!wrt::prepare_function_plans(eng,copy,0,0));
        assert(eng.plans.len == np+1 && charge(eng,copy) == charge(eng,m));
        let plans = eng.plans[np];
        assert((plans.work == 0) == (bodies == 0) && plans.functions_start == nf && plans.labels_start == nl);
        assert(wrt::function_plan_index(eng,copy,plans.functions_len) == -1);
        var events = wrt::PreparedEffect {};
        for body in bodies {
            assert(wrt::prepare_effects(eng,m,body,100000,4194304,events));
            assert(wrt::verify_effects(eng,copy,body,events));
            assert(!wrt::verify_effects(eng,m,bodies,events));
        }
        print(before," ",charge(eng,copy));
        if index > 5 { continue; }
        let p = eng.function_plans[wrt::function_plan_index(eng,copy,0)];
        if index == 1 {
            assert(p.body == 0 && p.type_index == 0 && p.local_count == 0 && p.stack_peak == 2 && p.maximum_nesting == 2);
            let label = eng.label_plans[p.labels_start];
            assert(label.source_pc == 0 && label.params == 0 && label.results == 2 && label.handlers_len == 0);
            let dest,ok = wrt::control_destination(eng,m,0,0);
            assert(ok && dest.end == 5 && dest.other == 0xffffffff);
        } else if index == 2 {
            assert(p.local_count == 70001 && p.stack_peak == 1);
            replay(eng,m,index);
        } else if index == 3 {
            assert(p.maximum_nesting == 5 && p.stack_peak == 2 && p.labels_len == 4);
            for j in p.labels_len {
                let label = eng.label_plans[p.labels_start+j];
                assert(label.params == 0 && label.results == 2);
            }
            assert(plans.work == 39 && charge(eng,m) == 280);
            assert(wrt::slot_class(wtype::vt_v128()) == wrt::SlotClass.Vector);
            let t = wtype::vt_ref(wtype::RefType {nullable: false,heap: wtype::heap_exact(70000)});
            assert(wrt::slot_class(t) == wrt::SlotClass.Reference);
        } else if index == 4 {
            let seen = wrt::function_layout(eng,m,0) { params,locals,results =>
                assert(params.len == 0 && locals.len == 1 && results.len == 1);
                assert(wrt::slot_class(locals[0]) == wrt::SlotClass.Reference && results[0] == wtype::vt_i32());
                assert(&locals[0] .== &pool.local_types[pool.bodies[eng.modules[m.index].bodies_start].locals_start]);
            };
            let effect,ok = wrt::planned_effect(eng,m,0,0);
            assert(seen && ok && effect.family == wrt::EffectFamily.Numeric);
        } else if index == 5 {
            let label = eng.label_plans[p.labels_start+2];
            let start,count,ok = wrt::handler_range(eng,m,0,label.source_pc);
            assert(ok && count == 3 && start == label.handlers_start && count == label.handlers_len);
        }
    }
}
