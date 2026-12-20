// Resolve the runtime first to bound goosew stack use.
import runtime.exec;
import std;
import os;
import types.error;
import types.types;
import types.features;
import decode.module;
import runtime.store;
import runtime.plan;
import runtime.effects;
import runtime.cursor;
import runtime.invoke;
import runtime.gc;
import runtime.links;
import runtime.linker;
import runtime.register_ir;
import runtime.register_control;
import runtime.register_lower;
import runtime.register_exec;
import runtime.register_cache;

fn expect(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind, " ", e.msg); exit(1); }
}

fn read_bytes(path: const u8[:], out: u8[>..]&) {
    out.clear();
    if !read_file(path, out) {
        print("failed to read ", path);
        exit(1);
    }
}

fn compile_plan(eng: wrt::Engine&, bytes: const u8[:]) -> wrt::ModuleHandle {
    let m, ec = wrt::engine_compile_module(eng, bytes);
    expect(ec);
    assert(wrt::prepare_function_plans(eng, m));
    return m;
}

fn join_path(base: const u8[:], rel: const u8[:], out: u8[>..]&) {
    out.clear();
    format(out, base, "/", rel);
}

fn val_zero(ty: wrt::RegNumericType) -> wtype::Value {
    if ty == wrt::RegNumericType.I32 { return wtype::val_i32(0); }
    if ty == wrt::RegNumericType.I64 { return wtype::val_i64(0); }
    if ty == wrt::RegNumericType.F32 { return wtype::val_f32_bits(0); }
    return wtype::val_f64_bits(0);
}

fn val_to_reg_ty(v: wtype::Value) -> wrt::RegNumericType {
    if v.kind == wtype::ValKind.I32 { return wrt::RegNumericType.I32; }
    if v.kind == wtype::ValKind.I64 { return wrt::RegNumericType.I64; }
    if v.kind == wtype::ValKind.F32 { return wrt::RegNumericType.F32; }
    assert(v.kind == wtype::ValKind.F64);
    return wrt::RegNumericType.F64;
}

fn val_to_bits(v: wtype::Value) -> u64 {
    if v.kind == wtype::ValKind.I32 || v.kind == wtype::ValKind.F32 { return (v.lo as! u32) as u64; }
    return v.lo;
}

fn diag_matches_val(d: wrt::DiagnosticValue, v: wtype::Value) -> bool {
    if d.kind != v.kind { return false; }
    if v.kind == wtype::ValKind.I32 || v.kind == wtype::ValKind.F32 {
        return (d.lo as! u32) == (v.lo as! u32);
    }
    return d.lo == v.lo;
}

// ---- P057 + P063 tests ----

fn build_p057_loop(eng: wrt::Engine&, bytes: const u8[:], adm: wrt::RegAdmission&, draft: wrt::RegDraft&) -> wrt::ModuleHandle {
    let m = compile_plan(eng, bytes);
    let bdg = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
    assert(wrt::reg_inspect(eng, m, 0, bdg, adm) == wrt::RegDeclined.Ok);
    assert(adm.locals.len == 3 && adm.stack_peak == 2 && adm.slots == 5);
    let heights: u32[25] = [
        0, 1, 0, 1, 0, 1, 0, 0, 0, 1, 2, 1, 0, 1, 2, 1, 0, 1, 2, 1, 0, 0, 0, 0, 1,
    ];
    let b = eng.pool.bodies[eng.modules[m.index].bodies_start];
    assert(b.insns_len == 25);
    wrt::reg_clear_draft(draft);
    draft.results.push(3);
    for pc in 25 {
        let ins = eng.pool.insns[b.insns_start + pc];
        let h = heights[pc];
        let ss = draft.stack_slots.len as u32;
        for j in h { draft.stack_slots.push(wrt::RegStackSlot { slot: 3 + j, ty: wrt::RegNumericType.I32 }); }
        let se = draft.stack_slots.len as u32;
        let es = draft.targets.len as u32;
        if pc == 11 { draft.targets.push(23); draft.targets.push(12); }
        else if pc == 20 { draft.targets.push(8); }
        else { draft.targets.push((pc + 1) as u32); }
        let ee = draft.targets.len as u32;
        draft.events.push(wrt::RegSourceEvent {
            source_pc: pc, opcode: ins.opcode, effect: wrt::source_effect(ins.opcode),
            fuel_charge: 1, cancellation_checkpoint: true,
            stack_start: ss, stack_end: se, succ_start: es, succ_end: ee,
        });
        var op = wrt::RegOperation {};
        if ins.opcode == 0x20 {
            op = wrt::RegOperation { kind: wrt::ROP_MOVE, a: ins.a, b: 3 + h, in_ty: wrt::RegNumericType.I32, out_ty: wrt::RegNumericType.I32, .. };
        } else if ins.opcode == 0x21 {
            op = wrt::RegOperation { kind: wrt::ROP_MOVE, a: 3 + h - 1, b: ins.a, in_ty: wrt::RegNumericType.I32, out_ty: wrt::RegNumericType.I32, .. };
        } else if ins.opcode == 0x41 {
            let ci = draft.constants.len as u32;
            draft.constants.push(wrt::RegConstant { ty: wrt::RegNumericType.I32, bits: ins.a as u64 });
            op = wrt::RegOperation { kind: wrt::ROP_CONST, a: ci, b: 3 + h, .. };
        } else if ins.opcode == 0x4e || ins.opcode == 0x6a {
            op = wrt::RegOperation { kind: wrt::ROP_BINARY, opcode: ins.opcode, a: 3, b: 4, c: 3, in_ty: wrt::RegNumericType.I32, out_ty: wrt::RegNumericType.I32 };
        } else if ins.opcode == 0xd {
            op = wrt::RegOperation { kind: wrt::ROP_BRANCH, a: 3, b: 23, c: 12, .. };
        } else if ins.opcode == 0xb && pc == 24 {
            op = wrt::RegOperation { kind: wrt::ROP_EXIT, a: 0, b: 1, .. };
        } else {
            op = wrt::RegOperation { kind: wrt::ROP_JUMP, a: draft.targets[es], .. };
        }
        draft.operations.push(op);
    }
    return m;
}

fn test_p057_and_p063(fixtures: const u8[:]) {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    expect(wrt::engine_init(eng, wtype::config_all_phase3()));
    var path: u8[>..] = [];
    var bytes: u8[>..] = [];
    join_path(fixtures, "performance/p047/p047_branch_loop.wasm", path);
    read_bytes(path, bytes);

    var adm = wrt::RegAdmission {};
    var draft = wrt::RegDraft {};
    var f = wrt::RegFunction {};
    let m = build_p057_loop(eng, bytes, adm, draft);
    var budget = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
    assert(wrt::reg_from_draft(eng, m, adm, draft, budget, f) == wrt::RegDeclined.Ok);
    assert(f.events.len == 25);
    let spc, ss, se, mok = wrt::reg_materialization_range(eng, m, f, 10);
    assert(mok && f.body == 0 && spc == 10 && f.locals.len == 3 && se - ss == 2);
    assert(f.stack_slots[ss].slot == 3 && f.stack_slots[ss + 1].slot == 4);
    let _, _, _, oob = wrt::reg_materialization_range(eng, m, f, 25);
    assert(!oob);
    let ev20 = f.events[20];
    assert(ev20.succ_end - ev20.succ_start == 1 && f.targets[ev20.succ_start] == 8);
    assert(f.work > 0 && f.retained_bytes > 0);
    assert(budget.work + f.work == wrt::MAX_REG_WORK && budget.bytes + f.retained_bytes == wrt::MAX_REG_BYTES);
    assert(wrt::reg_function_matches(eng, m, f));
    var fpool = wdec::Module {};
    var feng = wrt::Engine { pool: fpool, .. };
    expect(wrt::engine_init(feng, wtype::config_all_phase3()));
    let fm = compile_plan(feng, bytes);
    assert(!wrt::reg_function_matches(feng, fm, f));

    // Unsupported types & effects decline without guest work
    let unsup_paths: const u8[:][3] = [
        "performance/p047/p047_mixed_externref_local.wasm",
        "performance/p047/p047_effects_prefix.wasm",
        "performance/simd/splat_zero_loads.wasm",
    ];
    for up in unsup_paths {
        join_path(fixtures, up, path);
        read_bytes(path, bytes);
        let um = compile_plan(eng, bytes);
        let b0 = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
        assert(wrt::reg_inspect(eng, um, 0, b0, adm) == wrt::RegDeclined.Unsupported);
    }

    // 10 bad metadata corruptions + budget + same-engine foreign source
    join_path(fixtures, "performance/p047/p047_branch_loop.wasm", path);
    read_bytes(path, bytes);
    for c in 10 {
        let mc = build_p057_loop(eng, bytes, adm, draft);
        if c == 0 { draft.operations[0] = wrt::RegOperation { kind: wrt::ROP_CONST, a: 0, b: 0xffffffff, .. }; }
        else if c == 1 { draft.events[0].source_pc = 1; }
        else if c == 2 { draft.events[0].opcode = 0x42; }
        else if c == 3 { draft.events[0].fuel_charge = 0; }
        else if c == 4 { draft.events[0].cancellation_checkpoint = false; }
        else if c == 5 { draft.targets[0] = 2; }
        else if c == 6 { draft.stack_slots[0].slot = 4; }
        else if c == 7 { draft.events[0].stack_end = 0xffffffff; }
        else if c == 8 { draft.operations[10] = wrt::RegOperation { kind: wrt::ROP_UNARY, opcode: 0x4e, a: 4, b: 4, c: 0, in_ty: wrt::RegNumericType.I32, out_ty: wrt::RegNumericType.I32 }; }
        else { draft.operations[10] = wrt::RegOperation { kind: wrt::ROP_BINARY, opcode: 0x4e, a: 3, b: 3, c: 3, in_ty: wrt::RegNumericType.I32, out_ty: wrt::RegNumericType.I32 }; }
        var bdg = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
        assert(wrt::reg_from_draft(eng, mc, adm, draft, bdg, f) == wrt::RegDeclined.Metadata);
        assert(bdg.work == wrt::MAX_REG_WORK && bdg.bytes == wrt::MAX_REG_BYTES);
    }
    let mc = build_p057_loop(eng, bytes, adm, draft);
    var zb1 = wrt::reg_budget_new(0, wrt::MAX_REG_BYTES);
    assert(wrt::reg_from_draft(eng, mc, adm, draft, zb1, f) == wrt::RegDeclined.Budget);
    assert(zb1.work == 0 && zb1.bytes == wrt::MAX_REG_BYTES);
    var zb2 = wrt::reg_budget_new(wrt::MAX_REG_WORK, 0);
    assert(wrt::reg_from_draft(eng, mc, adm, draft, zb2, f) == wrt::RegDeclined.Budget);
    assert(zb2.work == wrt::MAX_REG_WORK && zb2.bytes == 0);
    let m2 = compile_plan(eng, bytes);
    var bdg = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
    assert(wrt::reg_from_draft(eng, m2, adm, draft, bdg, f) == wrt::RegDeclined.Metadata);
    assert(bdg.work == wrt::MAX_REG_WORK && bdg.bytes == wrt::MAX_REG_BYTES);
    assert(wrt::reg_inspect(eng, mc, 0, wrt::reg_budget_new(0, wrt::MAX_REG_BYTES), adm) == wrt::RegDeclined.Budget);

    // P063: invalid memory metadata and binding declines
    join_path(fixtures, "performance/p063/scalar_loads.wasm", path);
    read_bytes(path, bytes);
    let pm_mod = compile_plan(eng, bytes);
    var pm = wrt::RegPreparedModule {};
    assert(wrt::reg_prepare_module(eng, pm_mod, pm));
    var lowered = wrt::RegLoweredFunction {};
    for corr in 5 {
        var init_b = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
        assert(wrt::reg_lower(eng, pm_mod, 0, init_b, lowered) == wrt::RegDeclined.Ok);
        assert(wrt::reg_inspect(eng, pm_mod, 0, wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES), adm) == wrt::RegDeclined.Ok);
        wrt::reg_clear_draft(draft);
        draft.operations.append(lowered.operations[..]);
        draft.events.append(lowered.events[..]);
        draft.stack_slots.append(lowered.stack_slots[..]);
        draft.targets.append(lowered.targets[..]);
        draft.constants.append(lowered.constants[..]);
        draft.memory.append(lowered.memory[..]);
        draft.results.append(lowered.result_slots[..]);
        if corr == 0 { draft.memory[0].offset = 1; }
        else if corr == 1 { draft.memory[0].memory = 0xffffffff; }
        else if corr == 2 { draft.memory[0].align = 0xffffffff; }
        else if corr == 3 { draft.operations[1].c = 0; }
        else { draft.memory.push(draft.memory[0]); }
        var tb = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
        assert(wrt::reg_from_draft(eng, pm_mod, adm, draft, tb, f) == wrt::RegDeclined.Metadata);
        assert(tb.work == wrt::MAX_REG_WORK && tb.bytes == wrt::MAX_REG_BYTES);
    }
    var lb0 = wrt::reg_budget_new(0, wrt::MAX_REG_BYTES);
    assert(wrt::reg_lower(eng, pm_mod, 0, lb0, lowered) == wrt::RegDeclined.Budget && lb0.work == 0);
    var lb1 = wrt::reg_budget_new(wrt::MAX_REG_WORK, 0);
    assert(wrt::reg_lower(eng, pm_mod, 0, lb1, lowered) == wrt::RegDeclined.Budget && lb1.bytes == 0);

    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let inst, ei = wrt::instantiate_module(eng, s, pm_mod);
    expect(ei);
    assert(wrt::reg_bindings_admitted(s, pm, inst, 0));
    assert(!wrt::reg_bindings_admitted(s, pm, wrt::REG_I64_MAX, 0));
    assert(!wrt::reg_bindings_admitted(s, pm, inst, wrt::REG_I64_MAX));
    // Mutating instance memory to an ineligible/shared memory fails bindings check
    let maddr = wrt::store_inst_mem(s, inst, 0);
    s.mems[maddr].ty.shared = true;
    assert(!wrt::reg_bindings_admitted(s, pm, inst, 0));
}

// ---- P130 move-plan tests ----

fn check_p130_apply(reqs: const wrt::RegEdgeMove[:], slots: u32, vals: const u64[:], expect_scratch: bool) -> i64, i64, i64, i64 {
    var bdg = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
    var plan = wrt::RegMovePlan {};
    assert(wrt::reg_prepare_move_plan(reqs, slots, bdg, plan) == wrt::RegDeclined.Ok);
    assert(bdg.work == wrt::MAX_REG_WORK - plan.work && bdg.bytes == wrt::MAX_REG_BYTES - plan.retained_bytes);
    if expect_scratch { assert(plan.scratch); }
    var actual: u64[>..] = [];
    var expected: u64[>..] = [];
    actual.append(vals);
    expected.append(vals);
    for r in reqs { expected[r.to] = vals[r.from]; }
    assert(wrt::reg_apply_moves(plan.steps[..], actual[..]));
    assert(actual[..] == expected[..]);
    var saves: i64 = 0;
    for st in plan.steps { if st.is_save { saves += 1; } }
    return plan.steps.len, saves, plan.work, plan.retained_bytes;
}

fn test_p130(fixtures: const u8[:]) {
    var plan = wrt::RegMovePlan {};
    var bdg = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
    let empty: wrt::RegEdgeMove[0] = [];
    assert(wrt::reg_prepare_move_plan(empty, 1, bdg, plan) == wrt::RegDeclined.Ok && plan.steps.len == 0 && !plan.scratch);
    let self_m: wrt::RegEdgeMove[1] = [wrt::RegEdgeMove { from: 0, to: 0, ty: wrt::RegNumericType.I32 }];
    bdg = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
    assert(wrt::reg_prepare_move_plan(self_m, 1, bdg, plan) == wrt::RegDeclined.Ok && plan.steps.len == 0 && !plan.scratch);

    let acyc: wrt::RegEdgeMove[3] = [
        wrt::RegEdgeMove { from: 0, to: 1, ty: wrt::RegNumericType.I32 },
        wrt::RegEdgeMove { from: 1, to: 2, ty: wrt::RegNumericType.I32 },
        wrt::RegEdgeMove { from: 0, to: 3, ty: wrt::RegNumericType.I32 },
    ];
    let vals4: u64[4] = [10, 20, 30, 40];
    let _, sv0, _, _ = check_p130_apply(acyc, 4, vals4, false);
    assert(sv0 == 0);
    // Wide u32 indices
    let wide: wrt::RegEdgeMove[1] = [wrt::RegEdgeMove { from: 0xfffffffd, to: 0xfffffffe, ty: wrt::RegNumericType.F64 }];
    bdg = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
    assert(wrt::reg_prepare_move_plan(wide, 0xffffffff, bdg, plan) == wrt::RegDeclined.Ok && plan.steps.len == 1);
    assert(!plan.steps[0].is_save && plan.steps[0].from == 0xfffffffd && plan.steps[0].to == 0xfffffffe);

    // 2-cycle and 3-cycle
    let cyc2: wrt::RegEdgeMove[2] = [
        wrt::RegEdgeMove { from: 0, to: 1, ty: wrt::RegNumericType.I32 },
        wrt::RegEdgeMove { from: 1, to: 0, ty: wrt::RegNumericType.I32 },
    ];
    let vals3: u64[3] = [10, 20, 30];
    let st2, sv2, _, _ = check_p130_apply(cyc2, 3, vals3, true);
    assert(st2 == 3 && sv2 == 1);
    let cyc3: wrt::RegEdgeMove[3] = [
        wrt::RegEdgeMove { from: 0, to: 1, ty: wrt::RegNumericType.I32 },
        wrt::RegEdgeMove { from: 1, to: 2, ty: wrt::RegNumericType.I32 },
        wrt::RegEdgeMove { from: 2, to: 0, ty: wrt::RegNumericType.I32 },
    ];
    let st3, sv3, _, _ = check_p130_apply(cyc3, 3, vals3, true);
    assert(st3 == 4 && sv3 == 1);

    // Disconnected mixed-type cycles reuse single scratch
    let disc: wrt::RegEdgeMove[4] = [
        wrt::RegEdgeMove { from: 0, to: 1, ty: wrt::RegNumericType.F32 },
        wrt::RegEdgeMove { from: 1, to: 0, ty: wrt::RegNumericType.F32 },
        wrt::RegEdgeMove { from: 2, to: 3, ty: wrt::RegNumericType.F64 },
        wrt::RegEdgeMove { from: 3, to: 2, ty: wrt::RegNumericType.F64 },
    ];
    let dvals: u64[4] = [0x80000000, 0x7fc12345, 0x8000000000000000, 0x7ff8000000001234];
    let _, svd, _, _ = check_p130_apply(disc, 4, dvals, true);
    assert(svd == 2);

    // Fanout + mixed-type swap
    let fan: wrt::RegEdgeMove[3] = [
        wrt::RegEdgeMove { from: 0, to: 1, ty: wrt::RegNumericType.I64 },
        wrt::RegEdgeMove { from: 1, to: 0, ty: wrt::RegNumericType.I64 },
        wrt::RegEdgeMove { from: 0, to: 2, ty: wrt::RegNumericType.I64 },
    ];
    let fan_vals: u64[3] = [11, 22, 33];
    let _ = check_p130_apply(fan, 3, fan_vals, true);
    let mix: wrt::RegEdgeMove[2] = [
        wrt::RegEdgeMove { from: 0, to: 1, ty: wrt::RegNumericType.I32 },
        wrt::RegEdgeMove { from: 1, to: 0, ty: wrt::RegNumericType.I64 },
    ];
    let mix_vals: u64[2] = [11, 0x8000000000000022];
    let _ = check_p130_apply(mix, 2, mix_vals, true);

    // Real P058 edge_values.wasm edge (4 -> 6)
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    expect(wrt::engine_init(eng, wtype::config_all_phase3()));
    var path: u8[>..] = [];
    var bytes: u8[>..] = [];
    join_path(fixtures, "performance/p058/edge_values.wasm", path);
    read_bytes(path, bytes);
    let em = compile_plan(eng, bytes);
    var lbdg = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
    var lowered = wrt::RegLoweredFunction {};
    assert(wrt::reg_lower(eng, em, 0, lbdg, lowered) == wrt::RegDeclined.Ok);
    let ei = wrt::reg_lowered_find_edge(lowered, 4, 6);
    assert(ei >= 0);
    let er = lowered.edges[ei];
    let edge_vals: u64[3] = [99, 7, 9];
    let _ = check_p130_apply(lowered.edge_moves[er.moves_start..er.moves_start + er.moves_len], 3, edge_vals, false);

    // Invalid requests (6 cases) + budget limits + 128-cycle oversize + overflow
    let bad0: wrt::RegEdgeMove[1] = [wrt::RegEdgeMove { from: 3, to: 0, ty: wrt::RegNumericType.I32 }];
    let bad1: wrt::RegEdgeMove[1] = [wrt::RegEdgeMove { from: 0, to: 3, ty: wrt::RegNumericType.I32 }];
    let bad2: wrt::RegEdgeMove[2] = [
        wrt::RegEdgeMove { from: 0, to: 1, ty: wrt::RegNumericType.I32 },
        wrt::RegEdgeMove { from: 2, to: 1, ty: wrt::RegNumericType.I32 },
    ];
    let bad3: wrt::RegEdgeMove[3] = [
        wrt::RegEdgeMove { from: 0, to: 1, ty: wrt::RegNumericType.I32 },
        wrt::RegEdgeMove { from: 1, to: 0, ty: wrt::RegNumericType.I64 },
        wrt::RegEdgeMove { from: 0, to: 2, ty: wrt::RegNumericType.F64 },
    ];
    let bad4: wrt::RegEdgeMove[2] = [
        wrt::RegEdgeMove { from: 0, to: 1, ty: wrt::RegNumericType.I32 },
        wrt::RegEdgeMove { from: 0, to: 2, ty: wrt::RegNumericType.F32 },
    ];
    let bad5: wrt::RegEdgeMove[2] = [
        wrt::RegEdgeMove { from: 0, to: 0, ty: wrt::RegNumericType.I32 },
        wrt::RegEdgeMove { from: 0, to: 1, ty: wrt::RegNumericType.I64 },
    ];
    for bc in 6 {
        var b0 = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
        var st = wrt::RegDeclined.Ok;
        if bc == 0 { st = wrt::reg_prepare_move_plan(bad0, 3, b0, plan); }
        else if bc == 1 { st = wrt::reg_prepare_move_plan(bad1, 3, b0, plan); }
        else if bc == 2 { st = wrt::reg_prepare_move_plan(bad2, 3, b0, plan); }
        else if bc == 3 { st = wrt::reg_prepare_move_plan(bad3, 3, b0, plan); }
        else if bc == 4 { st = wrt::reg_prepare_move_plan(bad4, 3, b0, plan); }
        else { st = wrt::reg_prepare_move_plan(bad5, 3, b0, plan); }
        assert(st == wrt::RegDeclined.Metadata && b0.work == wrt::MAX_REG_WORK && b0.bytes == wrt::MAX_REG_BYTES);
    }
    var refb = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
    assert(wrt::reg_prepare_move_plan(cyc2, 2, refb, plan) == wrt::RegDeclined.Ok);
    let pw = plan.work;
    let pb = plan.retained_bytes;
    let tight_w: i64[4] = [0, wrt::MAX_REG_WORK, pw - 1, wrt::MAX_REG_WORK];
    let tight_b: i64[4] = [wrt::MAX_REG_BYTES, 0, wrt::MAX_REG_BYTES, pb];
    for ti in 4 {
        var tb = wrt::reg_budget_new(tight_w[ti], tight_b[ti]);
        assert(wrt::reg_prepare_move_plan(cyc2, 2, tb, plan) == wrt::RegDeclined.Budget);
        assert(tb.work == tight_w[ti] && tb.bytes == tight_b[ti]);
    }
    var over: wrt::RegEdgeMove[>..] = [];
    for slot in 128 {
        over.push(wrt::RegEdgeMove { from: slot as u32, to: ((slot + 1) % 128) as u32, ty: wrt::RegNumericType.I32 });
    }
    var ob = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
    assert(wrt::reg_prepare_move_plan(over, 128, ob, plan) == wrt::RegDeclined.Budget && ob.work == wrt::MAX_REG_WORK);
    let _, okm = wrt::reg_mul(wrt::REG_I64_MAX, 2);
    let _, oka = wrt::reg_add(wrt::REG_I64_MAX, 1);
    assert(!okm && !oka);

    // 4096 generated move graphs with exact Rust LCG seed
    var seed: u64 = 0x123456789abcdef0;
    var total_steps: i64 = 0;
    var total_cycles: i64 = 0;
    var total_work: i64 = 0;
    var total_bytes: i64 = 0;
    var reqs: wrt::RegEdgeMove[>..] = [];
    var rev: wrt::RegEdgeMove[>..] = [];
    var gvals: u64[>..] = [];
    var rev_plan = wrt::RegMovePlan {};
    var graph: u8[>..] = [];
    for gcase in 4096 {
        let count = 2 + (gcase % 7);
        reqs.clear();
        gvals.clear();
        for to in count {
            seed = seed * 6364136223846793005 + 1442695040888963407;
            let from = ((seed >> 32) as u32) % (count as u32);
            reqs.push(wrt::RegEdgeMove { from: from, to: to as u32, ty: wrt::RegNumericType.I32 });
            gvals.push(((gcase as u64) << 32) | (to as u64));
        }
        var gb = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
        assert(wrt::reg_prepare_move_plan(reqs, count as u32, gb, plan) == wrt::RegDeclined.Ok);
        var act: u64[>..] = [];
        var exp: u64[>..] = [];
        act.append(gvals[..]);
        exp.append(gvals[..]);
        for r in reqs { exp[r.to] = gvals[r.from]; }
        assert(wrt::reg_apply_moves(plan.steps[..], act[..]) && act[..] == exp[..]);
        rev.clear();
        for k in count { rev.push(reqs[count - 1 - k]); }
        var rb = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
        assert(wrt::reg_prepare_move_plan(rev, count as u32, rb, rev_plan) == wrt::RegDeclined.Ok);
        assert(rev_plan.steps[..] == plan.steps[..]);
        graph.clear();
        format(graph, "graph ", gcase);
        observe_moves(graph, plan.work, plan.retained_bytes, plan.scratch, plan.steps);
        print(graph);
        total_steps += plan.steps.len;
        for st in plan.steps { if st.is_save { total_cycles += 1; } }
        total_work += plan.work;
        total_bytes += plan.retained_bytes;
    }
    print("p130_graphs ", total_steps, " ", total_cycles, " ", total_work, " ", total_bytes);
}

// ---- P058 + P131 dynamic source-prefix comparisons ----

fn run_with_snapshot(bytes: const u8[:], args: const wtype::Value[:], fuel: u64,
        req_pc: i64, req_visits: i64, snap: wrt::DiagnosticSnapshot&, mem0_out: u8[>..]&,
        has_mem: bool) -> wrt::RunOutcome, u64, bool {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var cfg = wtype::config_all_phase3();
    cfg.limits.has_fuel = true;
    cfg.limits.fuel = fuel;
    expect(wrt::engine_init(eng, cfg));
    let m = compile_plan(eng, bytes);
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let inst, ei = wrt::instantiate_module(eng, s, m);
    expect(ei);
    let fh, ef = wrt::store_export_func(s, inst, "run");
    expect(ef);
    if req_pc >= 0 {
        expect(wrt::request_materialization_roundtrip_after_visits(eng, s, fh, req_pc, req_visits));
    }
    let out = wrt::invoke_func(eng, s, fh.addr, args);
    let got_snap = wrt::execution_snapshot(s, snap);
    mem0_out.clear();
    if has_mem && s.mems.len > 0 {
        let len = wrt::mem_byte_length(s, 0);
        expect(wrt::mem_read_slice(s, 0, 0, len, mem0_out));
    }
    return out, wrt::materialization_roundtrips(s), got_snap;
}

fn compare_p058_prefixes(bytes: const u8[:], args: const wtype::Value[:],
        expected: const wtype::Value[:], expected_count: i64) {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    expect(wrt::engine_init(eng, wtype::config_all_phase3()));
    let m = compile_plan(eng, bytes);
    var bdg = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
    var lowered = wrt::RegLoweredFunction {};
    assert(wrt::reg_lower(eng, m, 0, bdg, lowered) == wrt::RegDeclined.Ok);
    assert(bdg.work == wrt::MAX_REG_WORK - lowered.work && bdg.bytes == wrt::MAX_REG_BYTES - lowered.retained_bytes);

    let locals_n = lowered.locals.len;
    var slots: wtype::Value[>..] = [];
    for ty in lowered.locals { slots.push(val_zero(ty)); }
    slots.resize(lowered.slots as i64, wtype::val_i32(0));
    for v, i in args { slots[i] = v; }

    var visits: i64[>..] = [];
    visits.resize(lowered.operations.len, 0);
    var pc: i64 = 0;
    var trace: i64 = 0;
    var snap = wrt::DiagnosticSnapshot {};
    var dummy_mem: u8[>..] = [];
    var results: wtype::Value[>..] = [];

    while true {
        assert(trace < 256);
        let ev = lowered.events[pc];
        assert(ev.source_pc == pc);
        let out, rt, ok_snap = run_with_snapshot(bytes, args, (trace + 1) as u64, pc, visits[pc], snap, dummy_mem, false);
        assert(ok_snap && snap.cursor.source_pc == pc && snap.cursor.prepared_pc == pc);
        assert(!snap.truncated && snap.pending_boundary_charged && snap.remaining_fuel == 0);
        assert(snap.frame_count == 1 && rt == 1);
        let f0 = snap.frames[0];
        assert(f0.local_count == locals_n);
        for j in locals_n {
            assert(diag_matches_val(snap.locals[f0.locals_start + j], slots[j]));
        }
        let op_count = (ev.stack_end - ev.stack_start) as i64;
        assert(snap.operand_count == op_count);
        for j in op_count {
            let ss = lowered.stack_slots[(ev.stack_start as i64) + j];
            assert(val_to_reg_ty(slots[ss.slot]) == ss.ty);
            assert(diag_matches_val(snap.operands[j], slots[ss.slot]));
        }
        visits[pc] += 1;
        trace += 1;

        let op = lowered.operations[pc];
        var next: i64 = pc + 1;
        if op.kind == wrt::ROP_MOVE {
            slots[op.b] = slots[op.a];
        } else if op.kind == wrt::ROP_CONST {
            let c = lowered.constants[op.a];
            slots[op.b] = wrt::reg_bits_to_val(c.ty, c.bits);
        } else if op.kind == wrt::ROP_UNARY {
            let a = val_to_bits(slots[op.a]);
            let v, e = if wrt::reg_int_supported(op.opcode) { wrt::reg_int_unary(op.opcode, a) } else { wrt::reg_float_unary(op.opcode, a) };
            expect(e);
            slots[op.b] = wrt::reg_bits_to_val(op.out_ty, v);
        } else if op.kind == wrt::ROP_BINARY {
            let a = val_to_bits(slots[op.a]);
            let b = val_to_bits(slots[op.b]);
            let v, e = if wrt::reg_int_supported(op.opcode) { wrt::reg_int_binary(op.opcode, a, b) } else { wrt::reg_float_binary(op.opcode, a, b) };
            expect(e);
            slots[op.c] = wrt::reg_bits_to_val(op.out_ty, v);
        } else if op.kind == wrt::ROP_JUMP {
            next = op.a as i64;
        } else if op.kind == wrt::ROP_BRANCH {
            next = if (val_to_bits(slots[op.a]) as! u32) != 0 { op.b as i64 } else { op.c as i64 };
        } else if op.kind == wrt::ROP_EXIT {
            assert(out.kind == wrt::OutcomeKind.Returned);
            for j in (op.a as i64)..(op.b as i64) { results.push(slots[lowered.result_slots[j]]); }
            break;
        } else { assert(false); }
        assert(out.kind == wrt::OutcomeKind.Error && out.err.kind == wtype::ErrorKind.ResourceLimit);
        let ei = wrt::reg_lowered_find_edge(lowered, pc, next);
        if ei >= 0 {
            let er = lowered.edges[ei];
            var saved: wtype::Value[>..] = [];
            for k in er.moves_start..er.moves_start + er.moves_len {
                let mv = lowered.edge_moves[k];
                assert(val_to_reg_ty(slots[mv.from]) == mv.ty);
                saved.push(slots[mv.from]);
            }
            for k in er.moves_len {
                let mv = lowered.edge_moves[er.moves_start + k];
                slots[mv.to] = saved[k];
            }
        }
        pc = next;
    }
    assert(trace == expected_count && results.len == expected.len);
    for i in expected.len { assert(results[i] == expected[i]); }
    let full, _, _ = run_with_snapshot(bytes, args, expected_count as u64, -1, 0, snap, dummy_mem, false);
    assert(full.kind == wrt::OutcomeKind.Returned);
    let short, _, _ = run_with_snapshot(bytes, args, (expected_count - 1) as u64, -1, 0, snap, dummy_mem, false);
    assert(short.kind == wrt::OutcomeKind.Error && short.err.kind == wtype::ErrorKind.ResourceLimit);
}

fn compare_p131_prefix(bytes: const u8[:], body: i64, args: const wtype::Value[:]) -> i64, i64, i64 {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    expect(wrt::engine_init(eng, wtype::config_all_phase3()));
    let m = compile_plan(eng, bytes);
    var bdg = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
    var lowered = wrt::RegLoweredFunction {};
    assert(wrt::reg_lower_prefix(eng, m, body, bdg, lowered) == wrt::RegDeclined.Ok);
    assert(bdg.work == wrt::MAX_REG_WORK - lowered.work && bdg.bytes == wrt::MAX_REG_BYTES - lowered.retained_bytes);

    var snap = wrt::DiagnosticSnapshot {};
    var img: u8[>..] = [];
    let _, _, _ = run_with_snapshot(bytes, args, 0, -1, 0, snap, img, true);
    let has_mem = img.len > 0;

    let locals_n = lowered.locals.len;
    var slots: wtype::Value[>..] = [];
    for ty in lowered.locals { slots.push(val_zero(ty)); }
    slots.resize(lowered.slots as i64, wtype::val_i32(0));
    for v, i in args { slots[i] = v; }

    var labels: wrt::DiagnosticLabel[>..] = [];
    var boundaries: i64 = 0;
    var max_labels: i64 = 0;
    var mem_ops: i64 = 0;
    var pc: i64 = 0;
    var before_img: u8[>..] = [];
    let b = eng.pool.bodies[eng.modules[m.index].bodies_start + body];
    wrt::ensure_controls(eng, eng.modules[m.index].bodies_start + body);
    let ctrl_base = eng.fast_fns[eng.modules[m.index].bodies_start + body].control_start;

    while true {
        assert(pc < 128);
        let ev = lowered.events[pc];
        assert(ev.source_pc == pc);
        let _, _, ok_snap = run_with_snapshot(bytes, args, (pc + 1) as u64, pc, 0, snap, before_img, false);
        assert(ok_snap && snap.pending_boundary_charged && snap.remaining_fuel == 0);
        let f0 = snap.frames[0];
        assert(f0.local_count == locals_n);
        for j in locals_n { assert(diag_matches_val(snap.locals[f0.locals_start + j], slots[j])); }
        let op_count = (ev.stack_end - ev.stack_start) as i64;
        assert(snap.operand_count == op_count);
        for j in op_count {
            let ss = lowered.stack_slots[(ev.stack_start as i64) + j];
            assert(val_to_reg_ty(slots[ss.slot]) == ss.ty);
            assert(diag_matches_val(snap.operands[j], slots[ss.slot]));
        }
        assert(f0.label_count == labels.len);
        for j in labels.len {
            let got = snap.labels[f0.labels_start + j];
            let exp = labels[j];
            assert(got.start == exp.start && got.end == exp.end && got.height == exp.height &&
                   got.params == exp.params && got.results == exp.results && got.is_loop == exp.is_loop && got.catches == exp.catches);
        }
        if labels.len > max_labels { max_labels = labels.len; }
        let _, _, _ = run_with_snapshot(bytes, args, pc as u64, -1, 0, snap, before_img, has_mem);
        if has_mem { assert(before_img[..] == img[..]); }
        boundaries += 1;

        let op = lowered.operations[pc];
        if op.kind == wrt::ROP_EXIT_TO_DECODED {
            assert(pc + 1 == lowered.operations.len);
            break;
        }
        if op.kind == wrt::ROP_MOVE { slots[op.b] = slots[op.a]; }
        else if op.kind == wrt::ROP_CONST {
            let c = lowered.constants[op.a];
            slots[op.b] = wrt::reg_bits_to_val(c.ty, c.bits);
        } else if op.kind == wrt::ROP_UNARY {
            let a = val_to_bits(slots[op.a]);
            let v, e = if wrt::reg_int_supported(op.opcode) { wrt::reg_int_unary(op.opcode, a) } else { wrt::reg_float_unary(op.opcode, a) };
            expect(e);
            slots[op.b] = wrt::reg_bits_to_val(op.out_ty, v);
        } else if op.kind == wrt::ROP_BINARY {
            let a = val_to_bits(slots[op.a]);
            let b2 = val_to_bits(slots[op.b]);
            let v, e = if wrt::reg_int_supported(op.opcode) { wrt::reg_int_binary(op.opcode, a, b2) } else { wrt::reg_float_binary(op.opcode, a, b2) };
            expect(e);
            slots[op.c] = wrt::reg_bits_to_val(op.out_ty, v);
        } else if op.kind == wrt::ROP_JUMP {
            assert((op.a as i64) == pc + 1);
        } else if op.kind == wrt::ROP_MEMORY {
            let arg = lowered.memory[op.a];
            let addr = (val_to_bits(slots[op.b]) as! u32) as i64;
            let off = addr + (arg.offset as i64);
            let _, width, is_store, _ = wrt::reg_memory_signature(ev.opcode);
            assert(is_store);
            let bits = val_to_bits(slots[op.c]);
            for k in width { img[off + k] = ((bits >> ((k * 8) as u32)) & 0xff) as u8; }
            mem_ops += 1;
        } else { assert(false); }

        let src = eng.pool.insns[b.insns_start + pc];
        if src.opcode == 2 || src.opcode == 3 {
            let params, rets = wrt::block_param_result_counts(eng, m.index, src);
            let ce = eng.controls[ctrl_base + pc];
            labels.push(wrt::DiagnosticLabel {
                start: pc + 1, end: ce.end as i64, height: op_count - params,
                params: params, results: rets, is_loop: src.opcode == 3, catches: 0,
            });
        } else if src.opcode == 0xb {
            let _ = labels.pop();
        }
        pc += 1;
    }
    return boundaries, max_labels, mem_ops;
}

fn test_p058_and_p131(fixtures: const u8[:]) {
    var path: u8[>..] = [];
    var bytes: u8[>..] = [];
    let empty_v: wtype::Value[0] = [];
    join_path(fixtures, "performance/p058/numeric_slots.wasm", path);
    read_bytes(path, bytes);
    compare_p058_prefixes(bytes, [wtype::val_i32(21), wtype::val_i32(4)], [wtype::val_i32(14)], 16);

    join_path(fixtures, "performance/p058/edge_values.wasm", path);
    read_bytes(path, bytes);
    compare_p058_prefixes(bytes, empty_v, [wtype::val_i32(7), wtype::val_i64(9)], 6);

    join_path(fixtures, "performance/p040/multivalue_loop.wasm", path);
    read_bytes(path, bytes);
    compare_p058_prefixes(bytes, empty_v, [wtype::val_i32(2), wtype::val_i64(40)], 27);

    join_path(fixtures, "performance/p047/p047_branch_loop.wasm", path);
    read_bytes(path, bytes);
    compare_p058_prefixes(bytes, empty_v, [wtype::val_i32(32)], 66);

    join_path(fixtures, "performance/p040/nested_if_results.wasm", path);
    read_bytes(path, bytes);
    compare_p058_prefixes(bytes, [wtype::val_i32(1), wtype::val_i32(1)], [wtype::val_i32(41), wtype::val_i64(420)], 11);
    compare_p058_prefixes(bytes, [wtype::val_i32(1), wtype::val_i32(0)], [wtype::val_i32(42), wtype::val_i64(421)], 10);
    compare_p058_prefixes(bytes, [wtype::val_i32(0), wtype::val_i32(0)], [wtype::val_i32(-1), wtype::val_i64(-2)], 6);

    // P058 invalid joins & budgets
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    expect(wrt::engine_init(eng, wtype::config_all_phase3()));
    join_path(fixtures, "performance/p058/numeric_slots.wasm", path);
    read_bytes(path, bytes);
    let mnum = compile_plan(eng, bytes);
    var lowered = wrt::RegLoweredFunction {};
    let bw: i64[3] = [0, wrt::MAX_REG_WORK, wrt::MAX_REG_WORK];
    let bb: i64[3] = [wrt::MAX_REG_BYTES, 0, 64];
    for bi in 3 {
        var tb = wrt::reg_budget_new(bw[bi], bb[bi]);
        assert(wrt::reg_lower(eng, mnum, 0, tb, lowered) == wrt::RegDeclined.Budget);
        assert(tb.work == bw[bi] && tb.bytes == bb[bi]);
    }
    var stk: wrt::RegNumericType[>..] = [];
    stk.push(wrt::RegNumericType.I32);
    stk.push(wrt::RegNumericType.I64);
    let _, tst = wrt::reg_tail(stk, [wrt::RegNumericType.I32]);
    assert(tst == wrt::RegDeclined.Metadata);
    assert(wrt::reg_replace_shape(stk, [wrt::RegNumericType.I32], [wrt::RegNumericType.I64], 1) == wrt::RegDeclined.Metadata);
    assert(stk.len == 2);
    // Corrupted control map
    join_path(fixtures, "performance/p040/multivalue_loop.wasm", path);
    read_bytes(path, bytes);
    let mcor = compile_plan(eng, bytes);
    let cbi = eng.modules[mcor.index].bodies_start;
    wrt::ensure_controls(eng, cbi);
    eng.controls[eng.fast_fns[cbi].control_start + 3] = wrt::ControlEntry { end: 0, other: 0xffffffff };
    var cb = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
    assert(wrt::reg_lower(eng, mcor, 0, cb, lowered) == wrt::RegDeclined.Metadata && cb.work == wrt::MAX_REG_WORK);

    // P131 prefix values, open labels, memory prefixes & corruptions
    join_path(fixtures, "performance/accounting/transient_stack.wasm", path);
    read_bytes(path, bytes);
    let b1, _, _ = compare_p131_prefix(bytes, 1, empty_v);
    assert(b1 == 2);

    join_path(fixtures, "performance/p060/multivalue_caller.wasm", path);
    read_bytes(path, bytes);
    let ns: i32[3] = [0, 17, 10000];
    for nv in ns {
        let bn, _, _ = compare_p131_prefix(bytes, 1, [wtype::val_i32(nv)]);
        assert(bn == 8);
    }
    let l1, ml1, mm1 = compare_p131_prefix(bytes, 1, [wtype::val_i32(17)]);
    join_path(fixtures, "performance/p047/p047_effects_prefix.wasm", path);
    read_bytes(path, bytes);
    let l2, ml2, mm2 = compare_p131_prefix(bytes, 0, [wtype::val_i32(21)]);
    let l3, ml3, mm3 = compare_p131_prefix(bytes, 0, [wtype::val_i32(-15)]);
    assert(l1 + l2 + l3 == 26 && max(ml1, max(ml2, ml3)) == 2 && mm1 + mm2 + mm3 == 2);

    // P131 invalid barriers, corruptions & budgets
    join_path(fixtures, "performance/p060/multivalue_caller.wasm", path);
    read_bytes(path, bytes);
    let mloop = compile_plan(eng, bytes);
    let mfor = compile_plan(eng, bytes);
    var adm = wrt::RegAdmission {};
    assert(wrt::reg_inspect_prefix(eng, mloop, 1, wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES), 0, adm) == wrt::RegDeclined.Metadata);
    assert(wrt::reg_inspect_prefix(eng, mloop, 1, wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES), wrt::REG_I64_MAX, adm) == wrt::RegDeclined.Metadata);
    var draft = wrt::RegDraft {};
    var rf = wrt::RegFunction {};
    for corr in 8 {
        var b0 = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
        assert(wrt::reg_lower_prefix(eng, mloop, 1, b0, lowered) == wrt::RegDeclined.Ok);
        assert(wrt::reg_inspect_prefix(eng, mloop, 1, wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES), 7, adm) == wrt::RegDeclined.Ok);
        wrt::reg_clear_draft(draft);
        draft.operations.append(lowered.operations[..]);
        draft.events.append(lowered.events[..]);
        draft.stack_slots.append(lowered.stack_slots[..]);
        draft.targets.append(lowered.targets[..]);
        draft.constants.append(lowered.constants[..]);
        draft.memory.append(lowered.memory[..]);
        draft.results.append(lowered.result_slots[..]);
        var tb = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
        let owner = if corr == 7 { mfor } else { mloop };
        if corr == 0 { draft.operations[7] = wrt::RegOperation { kind: wrt::ROP_JUMP, a: 8, .. }; }
        else if corr == 1 { draft.events[7].source_pc = 6; }
        else if corr == 2 { draft.stack_slots[draft.events[7].stack_start].ty = wrt::RegNumericType.F64; }
        else if corr == 3 {
            for k in 0..draft.events.len - 1 { draft.events[k] = draft.events[k + 1]; }
            let _ = draft.events.pop();
        } else if corr == 4 { draft.operations[0].b = 0xffffffff; }
        else if corr == 5 { draft.events[7].fuel_charge = 0; }
        let st = if corr == 6 {
            wrt::reg_from_draft(eng, owner, adm, draft, tb, rf)
        } else {
            wrt::reg_from_prefix_draft(eng, owner, adm, draft, tb, 7, rf)
        };
        assert(st != wrt::RegDeclined.Ok && tb.work == wrt::MAX_REG_WORK && tb.bytes == wrt::MAX_REG_BYTES);
    }
    join_path(fixtures, "performance/p063/growth-caller.wasm", path);
    read_bytes(path, bytes);
    let mfc = compile_plan(eng, bytes);
    var fb = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
    assert(wrt::reg_lower_prefix(eng, mfc, 1, fb, lowered) != wrt::RegDeclined.Ok && fb.work == wrt::MAX_REG_WORK);
    var nb = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
    assert(wrt::reg_lower_prefix(eng, mnum, 0, nb, lowered) != wrt::RegDeclined.Ok);
}

// ---- P060, P061, P062, P064, P065, P132 tests ----

fn test_p060_to_p132(fixtures: const u8[:]) {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    expect(wrt::engine_init(eng, wtype::config_all_phase3()));
    var path: u8[>..] = [];
    var bytes: u8[>..] = [];
    var pm = wrt::RegPreparedModule {};
    var pf = wrt::RegPreparedFn {};
    var act = wrt::RegActivation {};

    // P060 swaps/rotations + multivalue_table.wasm
    let swap2: wrt::RegEdgeMove[2] = [
        wrt::RegEdgeMove { from: 0, to: 1, ty: wrt::RegNumericType.I32 },
        wrt::RegEdgeMove { from: 1, to: 0, ty: wrt::RegNumericType.I64 },
    ];
    let p60_vals: u64[3] = [0x80000000, 0xdeadbeef12345678, 0xffffffffffffffff];
    let _ = check_p130_apply(swap2, 3, p60_vals, true);
    let rot3: wrt::RegEdgeMove[3] = [
        wrt::RegEdgeMove { from: 0, to: 1, ty: wrt::RegNumericType.I64 },
        wrt::RegEdgeMove { from: 1, to: 2, ty: wrt::RegNumericType.I64 },
        wrt::RegEdgeMove { from: 2, to: 0, ty: wrt::RegNumericType.I64 },
    ];
    let _ = check_p130_apply(rot3, 3, p60_vals, true);

    join_path(fixtures, "performance/p060/multivalue_table.wasm", path);
    read_bytes(path, bytes);
    let mt = compile_plan(eng, bytes);
    assert(wrt::reg_prepare_module(eng, mt, pm) && pm.prepared_count == 1);
    assert(wrt::reg_module_load_fn(pm, 0, pf));
    assert(pf.operations[6].kind == wrt::ROP_TABLE);
    let ts = pf.operations[6].b as i64;
    let te = pf.operations[6].c as i64;
    assert(te - ts == 3 && pf.targets[ts] == 8 && pf.targets[ts + 1] == 9 && pf.targets[ts + 2] == 10);
    let mt_for = compile_plan(eng, bytes);
    assert(!wrt::reg_activate_fn(eng, mt_for, pf, 0, [wtype::val_i32(0)], -1, act));
    // Malformed control -> prepared_count == 0
    let mt_mal = compile_plan(eng, bytes);
    let bi_mal = eng.modules[mt_mal.index].bodies_start;
    wrt::ensure_controls(eng, bi_mal);
    eng.controls[eng.fast_fns[bi_mal].control_start] = wrt::ControlEntry { end: 0, other: 0xffffffff };
    assert(wrt::reg_prepare_module(eng, mt_mal, pm) && pm.prepared_count == 0);
    // Excessive stack_peak -> prepare_module returns false
    let mt_exc = compile_plan(eng, bytes);
    eng.function_plans[wrt::function_plan_index(eng, mt_exc, 0)].stack_peak = wrt::REG_I64_MAX;
    assert(!wrt::reg_prepare_module(eng, mt_exc, pm));

    // P061 guards
    join_path(fixtures, "performance/p047/p047_branch_loop.wasm", path);
    read_bytes(path, bytes);
    let m61 = compile_plan(eng, bytes);
    assert(wrt::reg_prepare_module(eng, m61, pm) && pm.prepared_count == 1);
    assert(wrt::reg_module_load_fn(pm, 0, pf));
    assert(!wrt::reg_activate_fn(eng, m61, pf, 0, [wtype::val_i32(0)], -1, act));
    assert(!wrt::reg_activate_fn(eng, m61, pf, 0, [wtype::val_f32_bits(0), wtype::val_f32_bits(0), wtype::val_f32_bits(0)], -1, act));
    assert(wrt::reg_activate_fn(eng, m61, pf, 0, [wtype::val_i32(0), wtype::val_i32(0), wtype::val_i32(0)], -1, act));
    let m61_noplan, ec_np = wrt::engine_compile_module(eng, bytes);
    expect(ec_np);
    assert(!wrt::reg_prepare_module(eng, m61_noplan, pm));

    // P062 float raw bits & guards
    join_path(fixtures, "performance/p062/mixed_slots.wasm", path);
    read_bytes(path, bytes);
    let m62 = compile_plan(eng, bytes);
    assert(wrt::reg_prepare_module(eng, m62, pm) && pm.prepared_count == 1);
    assert(wrt::reg_module_load_fn(pm, 0, pf));
    let raw62: wtype::Value[8] = [
        wtype::val_i32(-1),
        wtype::val_u64(0x8000000000000000),
        wtype::val_f32_bits(0xff812345),
        wtype::val_f64_bits(0xfff0000000001234),
        wtype::val_i32(0),
        wtype::val_i64(0),
        wtype::val_f32_bits(0),
        wtype::val_f64_bits(0),
    ];
    assert(wrt::reg_activate_fn(eng, m62, pf, 0, raw62, -1, act));
    assert(act.slots[0] == 0xffffffff && act.slots[1] == 0x8000000000000000 &&
           act.slots[2] == 0xff812345 && act.slots[3] == 0xfff0000000001234);
    var wrong62: wtype::Value[8] = raw62;
    wrong62[2] = wtype::val_u32(0xff812345);
    assert(!wrt::reg_activate_fn(eng, m62, pf, 0, wrong62, -1, act));
    assert(!wrt::reg_float_supported(0xfd00));
    let _, efu = wrt::reg_float_unary(0xfd00, 0);
    let _, efb = wrt::reg_float_binary(0xfd00, 0, 0);
    assert(!wtype::err_is_ok(efu) && !wtype::err_is_ok(efb));

    // P064 prefix preparation limits & owner guards
    join_path(fixtures, "performance/p064/direct_call.wasm", path);
    read_bytes(path, bytes);
    let m64 = compile_plan(eng, bytes);
    assert(wrt::reg_prepare_module(eng, m64, pm) && pm.prepared_count == 2);
    assert(wrt::reg_module_load_fn(pm, 1, pf));
    assert(pf.operations.len == 8 && pf.operations[7].kind == wrt::ROP_EXIT_TO_DECODED);
    assert(wrt::reg_activate_fn(eng, m64, pf, 1, [wtype::val_i32(21), wtype::val_i32(0)], -1, act));
    assert(!wrt::reg_activate_fn(eng, m64, pf, 1, [wtype::val_i32(21), wtype::val_f32_bits(0)], -1, act));
    var lowered = wrt::RegLoweredFunction {};
    var b64 = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
    assert(!wrt::reg_exits_prepare(eng, m64, 0, b64, lowered) && b64.work == wrt::MAX_REG_WORK);
    var b64z = wrt::reg_budget_new(0, wrt::MAX_REG_BYTES);
    assert(!wrt::reg_exits_prepare(eng, m64, 1, b64z, lowered) && b64z.work == 0);

    // P065 root barrier recipes & transitions
    let p65_files: const u8[:][3] = [
        "performance/p065/numeric_capture.wasm",
        "performance/p065/exact_capture.wasm",
        "performance/p065/numeric_exception.wasm",
    ];
    let p65_ends: i64[3] = [5, 5, 3];
    let p65_locs: i64[3] = [1, 1, 0];
    for i in 3 {
        join_path(fixtures, p65_files[i], path);
        read_bytes(path, bytes);
        let m65 = compile_plan(eng, bytes);
        assert(wrt::reg_prepare_module(eng, m65, pm) && wrt::reg_module_load_fn(pm, 0, pf));
        let end = p65_ends[i];
        assert(pf.operations.len == end + 1 && pf.operations[end].kind == wrt::ROP_EXIT_TO_DECODED);
        assert(pf.locals.len == p65_locs[i]);
        let ev = pf.events[end];
        assert(ev.source_pc == end && (ev.stack_end - ev.stack_start) == 1);
    }
    let trans_ops: u16[10] = [0x08, 0x0a, 0x10, 0x15, 0x1f, 0xd0, 0xe2, 0xe6, 0xfb00, 0xfb1a];
    for top in trans_ops { assert(wrt::reg_exits_transition(top)); }

    // P132 barrier_guards.wasm declines & ordered aggregate budget
    join_path(fixtures, "performance/p065/barrier_guards.wasm", path);
    read_bytes(path, bytes);
    let m132 = compile_plan(eng, bytes);
    assert(eng.modules[m132.index].bodies_len == 4);
    assert(wrt::reg_prepare_module(eng, m132, pm) && pm.prepared_count == 2);
    var bdg = wrt::reg_budget_new(wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES);
    var att = wrt::MAX_REG_WORK;
    assert(wrt::reg_prepare_function(eng, m132, wrt::REG_I64_MAX, bdg, att, pf) == wrt::RegPrepKind.Invalid);
    assert(att == wrt::MAX_REG_WORK && bdg.work == wrt::MAX_REG_WORK);
    for bidx in 2 {
        let before = att;
        assert(wrt::reg_prepare_function(eng, m132, bidx, bdg, att, pf) == wrt::RegPrepKind.Declined);
        assert(att < before && bdg.work == wrt::MAX_REG_WORK && bdg.bytes == wrt::MAX_REG_BYTES);
    }
    var zero_att: i64 = 0;
    assert(wrt::reg_prepare_function(eng, m132, 2, bdg, zero_att, pf) == wrt::RegPrepKind.Exhausted && zero_att == 0);
    var zb = wrt::reg_budget_new(wrt::MAX_REG_WORK, 0);
    var att2 = wrt::MAX_REG_WORK;
    assert(wrt::reg_prepare_function(eng, m132, 2, zb, att2, pf) == wrt::RegPrepKind.Declined && att2 < wrt::MAX_REG_WORK && zb.bytes == 0);
}

// ---- P133, P138, P134, P144 cache + execution + working-bytes tests ----

fn test_p133_p138_p134_p144(fixtures: const u8[:]) {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    expect(wrt::engine_init(eng, wtype::config_all_phase3()));
    var path: u8[>..] = [];
    var bytes: u8[>..] = [];

    // P133: cold threshold 3, single publish, 20 hits
    join_path(fixtures, "performance/p061/integer_ops.wasm", path);
    read_bytes(path, bytes);
    let m_int = compile_plan(eng, bytes);
    assert(eng.modules[m_int.index].bodies_len == 66);
    var cache = wrt::RegCache {};
    assert(wrt::reg_cache_init(eng, m_int, 64, 3, wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES, cache));
    var builds: i64 = 0;
    assert(wrt::reg_cache_enter_with(cache, eng, m_int, 0) { e, mh, b, lease, out =>
        builds += 1;
        wrt::reg_prepare_function(e, mh, b, lease.budget, lease.attempted, out)
    } < 0);
    assert(wrt::reg_cache_enter_with(cache, eng, m_int, 0) { e, mh, b, lease, out =>
        builds += 1;
        wrt::reg_prepare_function(e, mh, b, lease.budget, lease.attempted, out)
    } < 0);
    assert(builds == 0);
    let aid0 = wrt::reg_cache_enter_with(cache, eng, m_int, 0) { e, mh, b, lease, out =>
        builds += 1;
        wrt::reg_prepare_function(e, mh, b, lease.budget, lease.attempted, out)
    };
    assert(aid0 >= 0 && builds == 1);
    let c_att = cache.attempted;
    let c_work = cache.work;
    let c_bytes = cache.bytes;
    for _ in 20 {
        let same = wrt::reg_cache_enter(cache, eng, m_int, 0);
        assert(same == aid0);
        wrt::reg_cache_release_pin(cache, same);
    }
    assert(cache.attempted == c_att && cache.work == c_work && cache.bytes == c_bytes);
    wrt::reg_cache_release_pin(cache, aid0);

    // P133 + P138: active unlocked builder observes Compiling & refuses duplicate/sibling
    join_path(fixtures, "performance/p138/uniform66.wasm", path);
    read_bytes(path, bytes);
    let m_u66 = compile_plan(eng, bytes);
    assert(wrt::reg_cache_init(eng, m_u66, 2, 1, wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES, cache));
    var snap = wrt::RegCacheSnapshot {};
    var observed_active = false;
    let aid_u = wrt::reg_cache_enter_with(cache, eng, m_u66, 0) { e, mh, b, lease, out =>
        assert(wrt::reg_cache_snapshot(cache, e, mh, snap));
        assert(snap.active_body == 0 && snap.lifecycle.preparation_starts == 1 && snap.lifecycle.builder_starts == 1 && snap.lifecycle.completed == 0);
        assert(snap.entries[0].state == wrt::RCE_COMPILING);
        assert(wrt::reg_cache_enter(cache, e, mh, 0) < 0);
        assert(wrt::reg_cache_enter(cache, e, mh, 1) < 0);
        observed_active = true;
        wrt::reg_prepare_function(e, mh, b, lease.budget, lease.attempted, out)
    };
    assert(observed_active && aid_u >= 0);
    assert(wrt::reg_cache_snapshot(cache, eng, m_u66, snap) && snap.active_body < 0 && snap.lifecycle.published == 1);

    // P138: snapshots do not pin evicted artifacts
    let bytes_u0 = wrt::reg_cache_artifact_bytes(cache, aid_u);
    assert(wrt::reg_cache_pin_count(cache, aid_u) == 2);
    assert(wrt::reg_cache_snapshot(cache, eng, m_u66, snap));
    assert(wrt::reg_cache_pin_count(cache, aid_u) == 2);
    let aid_u1 = wrt::reg_cache_enter(cache, eng, m_u66, 1);
    assert(aid_u1 >= 0);
    wrt::reg_cache_release_pin(cache, aid_u1);
    let aid_u2 = wrt::reg_cache_enter(cache, eng, m_u66, 2);
    assert(aid_u2 >= 0);
    wrt::reg_cache_release_pin(cache, aid_u2);
    assert(wrt::reg_cache_snapshot(cache, eng, m_u66, snap));
    assert(snap.entries.len == 2 && snap.entries[0].body == 1 && snap.entries[1].body == 2);
    assert(wrt::reg_cache_pin_count(cache, aid_u) == 1 && snap.lifecycle.evictions == 1);
    let ev_bytes = snap.retained_bytes;
    let ev_att = snap.remaining_attempted_work;
    let ev_work = snap.remaining_retained_work;
    wrt::reg_cache_release_pin(cache, aid_u);
    assert(wrt::reg_cache_snapshot(cache, eng, m_u66, snap));
    assert(snap.retained_bytes + bytes_u0 == ev_bytes);
    assert(snap.remaining_attempted_work == ev_att && snap.remaining_retained_work == ev_work);

    // P138: saturating u64::MAX lifecycle counters
    let max64: u64 = 0xffffffffffffffff;
    cache.lifecycle = wrt::RegCacheLifecycle {
        preparation_starts: max64, builder_starts: max64, completed: max64, published: max64,
        publication_failures: max64, declined: max64, exhausted: max64, invalid: max64,
        aborted: max64, evictions: max64,
    };
    let aid_s1 = wrt::reg_cache_enter(cache, eng, m_u66, 3);
    assert(aid_s1 >= 0);
    wrt::reg_cache_release_pin(cache, aid_s1);
    assert(wrt::reg_cache_snapshot(cache, eng, m_u66, snap));
    assert(snap.lifecycle.evictions == max64 && snap.lifecycle.published == max64);

    // P133 + P138: decline -> cooldown 128 with saturated counter -> 2nd decline -> permanent negative
    join_path(fixtures, "performance/p065/barrier_guards.wasm", path);
    read_bytes(path, bytes);
    let m_bg = compile_plan(eng, bytes);
    assert(wrt::reg_cache_init(eng, m_bg, 64, 1, wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES, cache));
    assert(wrt::reg_cache_enter(cache, eng, m_bg, 0) < 0);
    assert(wrt::reg_cache_snapshot(cache, eng, m_bg, snap));
    assert(snap.lifecycle.declined == 1 && snap.entries[0].state == wrt::RCE_COOLDOWN && snap.entries[0].cooldown == 128);
    cache.entries[0].entries = max64;
    for _ in 127 {
        assert(wrt::reg_cache_enter_with(cache, eng, m_bg, 0) { e, mh, b, lease, out =>
            assert(false);
            wrt::RegPrepKind.Declined
        } < 0);
    }
    assert(wrt::reg_cache_snapshot(cache, eng, m_bg, snap) && snap.entries[0].cooldown == 1);
    assert(wrt::reg_cache_enter(cache, eng, m_bg, 0) < 0);
    assert(wrt::reg_cache_snapshot(cache, eng, m_bg, snap));
    assert(snap.entries[0].state == wrt::RCE_NEGATIVE && snap.entries[0].attempts == 2 && snap.lifecycle.declined == 2);
    for _ in 100 {
        assert(wrt::reg_cache_enter_with(cache, eng, m_bg, 0) { e, mh, b, lease, out =>
            assert(false);
            wrt::RegPrepKind.Declined
        } < 0);
    }

    // Aborted builder, foreign publication failure, Invalid, Exhausted work, Exhausted wrapper, Poisoned state/ledger
    assert(wrt::reg_cache_init(eng, m_u66, 64, 1, wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES, cache));
    let base_att = cache.attempted;
    let base_work = cache.work;
    let base_bytes = cache.bytes;
    assert(wrt::reg_cache_enter_with(cache, eng, m_u66, 0) { e, mh, b, lease, out =>
        assert(wrt::reg_prepare_function(e, mh, b, lease.budget, lease.attempted, out) == wrt::RegPrepKind.Complete);
        wrt::RegPrepKind.Aborted
    } < 0);
    assert(cache.active_body < 0 && cache.lifecycle.aborted == 1 && cache.entries[0].state == wrt::RCE_NEGATIVE);
    assert(cache.attempted < base_att && cache.work < base_work && cache.bytes == base_bytes);

    join_path(fixtures, "performance/p138/uniform66.wasm", path);
    read_bytes(path, bytes);
    let m_u66_for = compile_plan(eng, bytes);
    assert(!wrt::reg_cache_snapshot(cache, eng, m_u66_for, snap));
    assert(wrt::reg_cache_init(eng, m_u66, 64, 1, wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES, cache));
    assert(wrt::reg_cache_enter_with(cache, eng, m_u66, 0) { e, mh, b, lease, out =>
        let _ = mh;
        wrt::reg_prepare_function(e, m_u66_for, b, lease.budget, lease.attempted, out)
    } < 0);
    assert(cache.lifecycle.completed == 1 && cache.lifecycle.published == 0 && cache.lifecycle.publication_failures == 1);

    assert(wrt::reg_cache_init(eng, m_u66, 1, 1, wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES, cache));
    let oh1 = cache.bytes;
    assert(wrt::reg_cache_init(eng, m_u66, 1, 1, wrt::MAX_REG_WORK, oh1, cache));
    assert(wrt::reg_cache_enter_with(cache, eng, m_u66, 0) { e, mh, b, lease, out =>
        assert(false);
        wrt::RegPrepKind.Exhausted
    } < 0);
    assert(cache.lifecycle.preparation_starts == 1 && cache.lifecycle.builder_starts == 0 && cache.lifecycle.exhausted == 1);

    assert(wrt::reg_cache_init(eng, m_u66, 1, 1, 1, wrt::MAX_REG_BYTES, cache));
    assert(wrt::reg_cache_enter(cache, eng, m_u66, 0) < 0 && cache.lifecycle.exhausted == 1 && cache.lifecycle.builder_starts == 1);

    assert(wrt::reg_cache_init(eng, m_u66, 1, 1, wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES, cache));
    cache.state_poisoned = true;
    assert(!wrt::reg_cache_snapshot(cache, eng, m_u66, snap) && wrt::reg_cache_enter(cache, eng, m_u66, 0) < 0);

    assert(wrt::reg_cache_init(eng, m_u66, 1, 1, wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES, cache));
    let paid = wrt::reg_cache_enter(cache, eng, m_u66, 0);
    assert(paid >= 0);
    let charged_b = cache.bytes;
    cache.ledger_poisoned = true;
    assert(!wrt::reg_cache_snapshot(cache, eng, m_u66, snap) && wrt::reg_cache_enter(cache, eng, m_u66, 0) < 0);
    wrt::reg_cache_evict_all_entries(cache);
    wrt::reg_cache_release_pin(cache, paid);
    assert(cache.bytes == charged_b);

    // P133 66-body FIFO eviction + P134 pinned step execution + budget churn + sticky negatives
    assert(wrt::reg_cache_init(eng, m_int, 64, 1, wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES, cache));
    let oh64 = cache.bytes;
    let p0 = wrt::reg_cache_enter(cache, eng, m_int, 0);
    assert(p0 >= 0 && wrt::reg_cache_pin_count(cache, p0) == 2);
    let p0_bytes = wrt::reg_cache_artifact_bytes(cache, p0);
    for body in 1..64 {
        let a = wrt::reg_cache_enter(cache, eng, m_int, body);
        assert(a >= 0);
        wrt::reg_cache_release_pin(cache, a);
    }
    let before_ev_bytes = cache.bytes;
    let a64 = wrt::reg_cache_enter(cache, eng, m_int, 64);
    assert(a64 >= 0);
    let a64_bytes = wrt::reg_cache_artifact_bytes(cache, a64);
    assert(cache.bytes == before_ev_bytes + a64_bytes);
    assert(wrt::reg_cache_pin_count(cache, p0) == 1 && cache.entries.len == 64 && cache.entries[0].body == 1 && cache.entries[63].body == 64);
    wrt::reg_cache_release_pin(cache, a64);
    // Execute pinned body 0 (i32_eqz(0) -> 1) across all 3 steps while evicted from cache!
    var pf0 = wrt::RegPreparedFn {};
    assert(wrt::reg_cache_load_artifact(cache, p0, pf0));
    var act0 = wrt::RegActivation {};
    assert(wrt::reg_activate_fn(eng, m_int, pf0, 0, [wtype::val_i32(0)], p0, act0));
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let inst0, ei0 = wrt::instantiate_module(eng, s, m_int);
    expect(ei0);
    var out_stk: wtype::Value[>..] = [];
    for step_i in 3 {
        assert(act0.pc == step_i && wrt::reg_cache_pin_count(cache, p0) == 1);
        let sk, se = wrt::reg_step_fn(eng, s, m_int, inst0, pf0, act0, out_stk, 0);
        expect(se);
        assert((sk == wrt::RegStepKind.Continue) == (step_i < 2));
        assert((sk == wrt::RegStepKind.Return) == (step_i == 2));
    }
    assert(out_stk.len == 1 && out_stk[0] == wtype::val_i32(1));
    let before_drop = cache.bytes;
    wrt::reg_cache_release_pin(cache, p0);
    assert(cache.bytes == before_drop - p0_bytes);
    print("cache_fifo ", oh64, " ", p0_bytes, " ", cache.attempted, " ", cache.work, " ", cache.bytes);

    // Sticky negatives under capacity 2
    assert(wrt::reg_cache_init(eng, m_bg, 2, 1, wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES, cache));
    for _ in 129 {
        let _ = wrt::reg_cache_enter(cache, eng, m_bg, 0);
        let _ = wrt::reg_cache_enter(cache, eng, m_bg, 1);
    }
    let st_att = cache.attempted;
    for _ in 128 {
        assert(wrt::reg_cache_enter(cache, eng, m_bg, 0) < 0);
        assert(wrt::reg_cache_enter(cache, eng, m_bg, 2) < 0);
    }
    assert(cache.attempted == st_att && cache.entries.len == 2);

    // P144: capacity-not-length, nested scopes, reject reset, unwind restores zero, separate code vs working bytes
    var trk = wrt::RegActivationTracker {};
    var pf_u = wrt::RegPreparedFn {};
    assert(wrt::reg_cache_init(eng, m_u66, 64, 1, wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES, cache));
    let au0 = wrt::reg_cache_enter(cache, eng, m_u66, 0);
    assert(au0 >= 0 && wrt::reg_cache_load_artifact(cache, au0, pf_u));
    var act_u = wrt::RegActivation {};
    assert(wrt::reg_activate_fn(eng, m_u66, pf_u, 0, [wtype::val_i32(7)], au0, act_u));
    let sc0 = wrt::reg_tracker_enter_scope(trk);
    let b_before = wrt::reg_activation_bytes(act_u);
    wrt::reg_tracker_observe_scope(trk, sc0, b_before, 1);
    assert(trk.snap.current_bytes == b_before);
    act_u.slots_cap += 128;
    act_u.labels_cap += 64;
    let b_after = wrt::reg_activation_bytes(act_u);
    assert(b_after > b_before);
    wrt::reg_tracker_observe_scope(trk, sc0, b_after, 1);
    assert(trk.snap.peak_bytes == b_after && trk.snap.peak_frames == 1);
    // Nested scope + reject reset while active
    let sc1 = wrt::reg_tracker_enter_scope(trk);
    wrt::reg_tracker_observe_scope(trk, sc1, b_before, 1);
    assert(trk.snap.current_bytes == b_after + b_before && trk.snap.current_frames == 2 && trk.snap.active_scopes == 2);
    assert(!wrt::reg_tracker_reset(trk));
    wrt::reg_tracker_leave_scope(trk, sc1);
    assert(trk.snap.current_bytes == b_after && trk.snap.active_scopes == 1);
    // Evict body 0 across bodies 1..66 and verify code bytes vs working bytes stay separate
    for bi in 1..66 {
        let ai = wrt::reg_cache_enter(cache, eng, m_u66, bi);
        assert(ai >= 0);
        wrt::reg_cache_release_pin(cache, ai);
    }
    assert(cache.lifecycle.evictions >= 2 && trk.snap.current_bytes == b_after && cache.bytes > b_after);
    wrt::reg_cache_release_pin(cache, au0);
    wrt::reg_tracker_leave_scope(trk, sc0);
    assert(trk.snap.current_bytes == 0 && trk.snap.current_frames == 0 && trk.snap.active_scopes == 0);
    assert(trk.snap.peak_bytes == b_after + b_before && !trk.snap.overflowed);
    assert(wrt::reg_tracker_reset(trk) && trk.snap.peak_bytes == 0);

    // P134 continuation capture/resume: resuming saved decoded frame never re-enters register cache
    join_path(fixtures, "performance/p065/provider.wasm", path);
    read_bytes(path, bytes);
    let m_prov = compile_plan(eng, bytes);
    join_path(fixtures, "performance/p065/numeric_capture.wasm", path);
    read_bytes(path, bytes);
    let m_cons = compile_plan(eng, bytes);
    assert(wrt::reg_cache_init(eng, m_cons, 64, 1, wrt::MAX_REG_WORK, wrt::MAX_REG_BYTES, cache));
    var cs = wrt::Store {};
    wrt::store_init(cs, eng);
    let p_inst, ep = wrt::instantiate_module(eng, cs, m_prov);
    expect(ep);
    let yield_h, ey = wrt::store_export_handle(cs, p_inst, "yield");
    expect(ey);
    var lnk = wrt::Linker {};
    wrt::linker_init(lnk, eng);
    expect(wrt::linker_define(lnk, "provider", "yield", yield_h));
    let c_inst, ec2 = wrt::linker_instantiate(lnk, eng, cs, m_cons);
    expect(ec2);
    let f_run, erun = wrt::store_export_func(cs, c_inst.index, "run");
    let f_make, emake = wrt::store_export_func(cs, c_inst.index, "make");
    let f_res, eres = wrt::store_export_func(cs, c_inst.index, "resume");
    expect(erun);
    expect(emake);
    expect(eres);
    // Entry to body 0 populates cache once before prefix exit to decoded suspension
    let cap_art = wrt::reg_cache_enter(cache, eng, m_cons, 0);
    assert(cap_art >= 0);
    wrt::reg_cache_release_pin(cache, cap_art);
    let empty_args: wtype::Value[0] = [];
    let susp = wrt::invoke_func(eng, cs, f_run.addr, empty_args);
    assert(susp.kind == wrt::OutcomeKind.Suspended);
    let cont_val = wtype::val_ref(susp.continuation);
    let mk_out = wrt::invoke_func(eng, cs, f_make.addr, empty_args);
    assert(mk_out.kind == wrt::OutcomeKind.Returned && mk_out.results_len == 1);
    let obj_val = cs.last_results[mk_out.results_start];
    let before_entries = cache.entries[0].entries;
    let before_attempts = cache.entries[0].attempts;
    assert(before_entries == 1 && before_attempts == 1 && cache.entries[0].state == wrt::RCE_READY);
    let res_args: wtype::Value[2] = [cont_val, obj_val];
    let res_out = wrt::invoke_func(eng, cs, f_res.addr, res_args);
    assert(res_out.kind == wrt::OutcomeKind.Returned && res_out.results_len == 1);
    assert(cs.last_results[res_out.results_start] == wtype::val_i32(112));
    assert(cache.entries[0].entries == before_entries && cache.entries[0].attempts == before_attempts);
}

// ---- Corpus observer matching Rust byte-for-byte ----

fn observed_type(t: wrt::RegNumericType) -> const u8[:] {
    match t {
        I32 => { return "I32"; },
        I64 => { return "I64"; },
        F32 => { return "F32"; },
        F64 => { return "F64"; },
    }
}

fn observe_moves(out: u8[>..]&, work: i64, bytes: i64, scratch: bool, steps: const wrt::RegMoveStep[:]) {
    format(out, " M.", work, ".", bytes, if scratch { ".1" } else { ".0" });
    for step in steps {
        if step.is_save { format(out, " S.", step.from, ".", observed_type(step.ty)); }
        else if step.from_scratch { format(out, " R.", step.to, ".", observed_type(step.ty)); }
        else { format(out, " C.", step.from, ".", step.to, ".", observed_type(step.ty)); }
    }
}

fn observe_body(out: u8[>..]&, f: const wrt::RegPreparedFn&) {
    for pc in f.operations.len {
        let e = f.events[pc];
        format(out, " @", e.source_pc, ".", e.opcode, ".", e.fuel_charge,
            if e.cancellation_checkpoint { ".1." } else { ".0." }, e.stack_start, ".",
            e.stack_end, ".", e.succ_start, ".", e.succ_end);
        let op = f.operations[pc];
        if op.kind == wrt::ROP_EXIT_TO_DECODED { out.append(" decoded"); }
        else if op.kind == wrt::ROP_MOVE { format(out, " move.", op.a, ".", op.b, ".", observed_type(op.in_ty)); }
        else if op.kind == wrt::ROP_CONST { format(out, " const.", op.a, ".", op.b); }
        else if op.kind == wrt::ROP_UNARY {
            format(out, " unary.", op.opcode, ".", op.a, ".", op.b, ".", observed_type(op.in_ty), ".", observed_type(op.out_ty));
        } else if op.kind == wrt::ROP_BINARY {
            format(out, " binary.", op.opcode, ".", op.a, ".", op.b, ".", op.c, ".", observed_type(op.in_ty), ".", observed_type(op.out_ty));
        } else if op.kind == wrt::ROP_JUMP { format(out, " jump.", op.a); }
        else if op.kind == wrt::ROP_BRANCH { format(out, " branch.", op.a, ".", op.b, ".", op.c); }
        else if op.kind == wrt::ROP_TABLE { format(out, " table.", op.a, ".", op.b, ".", op.c); }
        else if op.kind == wrt::ROP_MEMORY { format(out, " memory.", op.a, ".", op.b, ".", op.c); }
        else {
            assert(op.kind == wrt::ROP_EXIT);
            format(out, " exit.", op.a, ".", op.b);
        }
        let edges = f.pc_edges[pc];
        for i in edges.start..edges.start + edges.len {
            let edge = f.edge_plans[i];
            format(out, " E.", edge.target);
            observe_moves(out, edge.work, edge.retained_bytes, edge.scratch,
                f.move_steps[edge.steps_start..edge.steps_start + edge.steps_len]);
        }
    }
    for c in f.constants { format(out, " K.", observed_type(c.ty), ".", c.bits); }
    for x in f.stack_slots { format(out, " V.", x.slot, ".", observed_type(x.ty)); }
    for x in f.memory { format(out, " A.", x.memory, ".", x.offset, ".", x.align); }
    for x in f.targets { format(out, " T.", x); }
    for x in f.result_slots { format(out, " O.", x); }
}

fn observe_corpus() {
    let argv = args();
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var cfg = wtype::config_all_phase3();
    cfg.limits.max_locals = 70001;
    expect(wrt::engine_init(eng, cfg));
    var input: u8[>..] = [];
    var pm = wrt::RegPreparedModule {};
    var body = wrt::RegPreparedFn {};
    var line: u8[>..] = [];
    for i in 2..argv.len {
        read_bytes(argv[i], input);
        let m = compile_plan(eng, input);
        line.clear();
        line.append("regmod");
        if wrt::reg_prepare_module(eng, m, pm) {
            format(line, " ", pm.slots.len, " ", pm.prepared_count);
            for slot, bi in pm.slots {
                if !slot.present {
                    line.append(" -");
                } else {
                    format(line, " P.", slot.ops_len, ".", slot.slots, ".", slot.program_work, ".", slot.program_bytes,
                           ".", slot.lowered_work, ".", slot.lowered_bytes, ".", slot.edge_plans_len);
                    assert(wrt::reg_module_load_fn(pm, bi, body));
                    observe_body(line, body);
                }
            }
        }
        print(line);
    }
}

fn main() {
    let argv = args();
    assert(argv.len >= 2);
    let fixtures = argv[1];
    test_p057_and_p063(fixtures);
    test_p130(fixtures);
    test_p058_and_p131(fixtures);
    test_p060_to_p132(fixtures);
    test_p133_p138_p134_p144(fixtures);
    observe_corpus();
}
