namespace wrt;

import std;
import types.types;
import decode.module;
import runtime.store;
import runtime.plan;
import runtime.effects;
import runtime.register_ir;
import runtime.register_control;

// Exact Rust 64-bit layout constants verified on rust-2fe6f48.
let REG_SIZE_LOWERED: i64 = 360;
let REG_SIZE_LOWER_EXTRA: i64 = 64; // size_of::<LoweredFunction>() - size_of::<RegisterFunction>()
let REG_SIZE_LOWER_LABEL: i64 = 96;
let REG_SIZE_EDGE_REQ: i64 = 40;
let REG_SIZE_EDGE_MOVE: i64 = 12;
let REG_SIZE_TUPLE_3: i64 = 12;
let REG_LOWER_PER_INSN: i64 = 284; // 16 + 40 + 96 + 2*40 + 16 + 2*4 + 2*8 + 12
let REG_LOWER_PER_HEIGHT: i64 = 39; // 8 + 4 + 2*12 + 3*1

struct RegEdgeReq {
    source_pc: i64 = 0,
    target: i64 = 0,
    moves_start: i64 = 0,
    moves_len: i64 = 0,
}

root struct RegLoweredFunction {
    // Embedded verified RegFunction fields
    engine: u64 = 0,
    source: ModuleHandle = ModuleHandle {},
    body: i64 = -1,
    type_index: i64 = -1,
    stack_peak: i64 = 0,
    slots: u32 = 0,
    adm_work: i64 = 0,
    locals: RegNumericType[>..<] = [],
    results_ty: RegNumericType[>..<] = [],
    operations: RegOperation[>..<] = [],
    events: RegSourceEvent[>..<] = [],
    stack_slots: RegStackSlot[>..<] = [],
    targets: u32[>..<] = [],
    constants: RegConstant[>..<] = [],
    memory: RegMemoryArg[>..<] = [],
    result_slots: u32[>..<] = [],
    program_work: i64 = 0,
    program_bytes: i64 = 0,
    // Lowered edges and block entries
    edges: RegEdgeReq[>..<] = [],
    edge_moves: RegEdgeMove[>..<] = [],
    block_entries: i64[>..<] = [],
    work: i64 = 0,
    retained_bytes: i64 = 0,
}

fn reg_clear_lowered(out: RegLoweredFunction&) {
    out.engine = 0;
    out.source = ModuleHandle {};
    out.body = -1;
    out.type_index = -1;
    out.stack_peak = 0;
    out.slots = 0;
    out.adm_work = 0;
    out.locals.clear();
    out.results_ty.clear();
    out.operations.clear();
    out.events.clear();
    out.stack_slots.clear();
    out.targets.clear();
    out.constants.clear();
    out.memory.clear();
    out.result_slots.clear();
    out.program_work = 0;
    out.program_bytes = 0;
    out.edges.clear();
    out.edge_moves.clear();
    out.block_entries.clear();
    out.work = 0;
    out.retained_bytes = 0;
}

fn reg_lowered_copy_program(src: const RegLoweredFunction&, dst: RegFunction&) {
    reg_clear_function(dst);
    dst.engine = src.engine;
    dst.source = src.source;
    dst.body = src.body;
    dst.type_index = src.type_index;
    dst.stack_peak = src.stack_peak;
    dst.slots = src.slots;
    dst.adm_work = src.adm_work;
    dst.locals.append(src.locals[..]);
    dst.results_ty.append(src.results_ty[..]);
    dst.operations.append(src.operations[..]);
    dst.events.append(src.events[..]);
    dst.stack_slots.append(src.stack_slots[..]);
    dst.targets.append(src.targets[..]);
    dst.constants.append(src.constants[..]);
    dst.memory.append(src.memory[..]);
    dst.result_slots.append(src.result_slots[..]);
    dst.work = src.program_work;
    dst.retained_bytes = src.program_bytes;
}

fn reg_lowered_find_edge(f: const RegLoweredFunction&, pc: i64, target: i64) -> i64 {
    for e, i in f.edges {
        if e.source_pc == pc && e.target == target { return i; }
    }
    return -1;
}

fn reg_tail(stack: const RegNumericType[:], expected: const RegNumericType[:]) -> i64, RegDeclined {
    if expected.len > stack.len { return 0, RegDeclined.Metadata; }
    let start = stack.len - expected.len;
    for i in expected.len {
        if stack[start + i] != expected[i] { return 0, RegDeclined.Metadata; }
    }
    return start, RegDeclined.Ok;
}

fn reg_replace_shape(stack: RegNumericType[>..]&, prefix: const RegNumericType[:],
        values: const RegNumericType[:], peak: i64) -> RegDeclined {
    let total, ok = reg_add(prefix.len, values.len);
    if !ok || total > peak { return RegDeclined.Metadata; }
    stack.clear();
    stack.append(prefix);
    stack.append(values);
    return RegDeclined.Ok;
}

fn reg_push_type(stack: RegNumericType[>..]&, ty: RegNumericType, peak: i64) -> RegDeclined {
    if stack.len >= peak { return RegDeclined.Metadata; }
    stack.push(ty);
    return RegDeclined.Ok;
}

fn reg_pop_type(stack: RegNumericType[>..]&, expected: RegNumericType) -> i64, RegDeclined {
    if stack.len == 0 || stack[stack.len - 1] != expected { return 0, RegDeclined.Metadata; }
    let _ = stack.pop();
    return stack.len, RegDeclined.Ok;
}

struct RegLowerLabel {
    start: i64 = 0,
    end: i64 = 0,
    is_loop: bool = false,
    prefix_start: i64 = 0,
    prefix_len: i64 = 0,
    params_start: i64 = 0,
    params_len: i64 = 0,
    results_start: i64 = 0,
    results_len: i64 = 0,
    parent_dead: bool = false,
}

fn reg_block_signature(eng: const Engine&, m: ModuleHandle, ins: wdec::Instruction, peak: i64,
        pool: RegNumericType[>..]&) -> i64, i64, i64, i64, RegDeclined {
    if ins.imm_kind == wdec::IMM_BLOCK_TYPE { return 0, 0, 0, 0, RegDeclined.Unsupported; }
    if ins.imm_kind != wdec::IMM_BLOCK { return 0, 0, 0, 0, RegDeclined.Unsupported; }
    let bt = ins.u64_val as! i64;
    let ps = pool.len;
    if bt == -64 { return ps, 0, ps, 0, RegDeclined.Ok; }
    if bt < 0 {
        if peak < 1 { return 0, 0, 0, 0, RegDeclined.Metadata; }
        if bt == -1 { pool.push(RegNumericType.I32); }
        else if bt == -2 { pool.push(RegNumericType.I64); }
        else if bt == -3 { pool.push(RegNumericType.F32); }
        else if bt == -4 { pool.push(RegNumericType.F64); }
        else { return 0, 0, 0, 0, RegDeclined.Unsupported; }
        return ps, 0, ps, 1, RegDeclined.Ok;
    }
    if bt >= eng.modules[m.index].subtypes_len { return 0, 0, 0, 0, RegDeclined.Metadata; }
    let ty = eng_subtype(eng, m.index, bt as u32);
    if ty.comp_kind != wtype::CompositeKind.Func { return 0, 0, 0, 0, RegDeclined.Metadata; }
    if ty.len1 > peak || ty.len2 > peak { return 0, 0, 0, 0, RegDeclined.Metadata; }
    for vt in eng.pool.val_types[ty.start1..ty.start1 + ty.len1] {
        let nt, ok = reg_admitted_type(vt);
        if !ok { return 0, 0, 0, 0, RegDeclined.Unsupported; }
        pool.push(nt);
    }
    let rs = pool.len;
    for vt in eng.pool.val_types[ty.start2..ty.start2 + ty.len2] {
        let nt, ok = reg_admitted_type(vt);
        if !ok { return 0, 0, 0, 0, RegDeclined.Unsupported; }
        pool.push(nt);
    }
    return ps, ty.len1, rs, ty.len2, RegDeclined.Ok;
}

fn reg_build_edge(pc: i64, depth: i64, terminal: i64, locals: i64, stack: const RegNumericType[:],
        labels: const RegLowerLabel[:], lpool: const RegNumericType[:], returns: const RegNumericType[:],
        edges: RegEdgeReq[>..]&, moves: RegEdgeMove[>..]&) -> i64, RegDeclined {
    var target: i64 = 0;
    var base: i64 = 0;
    var expected_len: i64 = 0;
    var use_returns = false;
    var expected_start: i64 = 0;
    if depth == labels.len {
        target = terminal;
        base = 0;
        use_returns = true;
        expected_len = returns.len;
    } else {
        if depth > labels.len { return 0, RegDeclined.Metadata; }
        let lbl = labels[labels.len - 1 - depth];
        target = if lbl.is_loop { lbl.start } else { lbl.end + 1 };
        base = lbl.prefix_len;
        if lbl.is_loop {
            expected_start = lbl.params_start;
            expected_len = lbl.params_len;
        } else {
            expected_start = lbl.results_start;
            expected_len = lbl.results_len;
        }
    }
    let exp_slice = if use_returns { returns } else { lpool[expected_start..expected_start + expected_len] };
    let from_h, st = reg_tail(stack, exp_slice);
    if st != RegDeclined.Ok { return 0, st; }
    let ms = moves.len;
    for i in exp_slice.len {
        let fslot = locals + from_h + i;
        let tslot = locals + base + i;
        if fslot > 0xffffffff || tslot > 0xffffffff { return 0, RegDeclined.Budget; }
        moves.push(RegEdgeMove { from: fslot as u32, to: tslot as u32, ty: exp_slice[i] });
    }
    edges.push(RegEdgeReq { source_pc: pc, target: target, moves_start: ms, moves_len: exp_slice.len });
    return target, RegDeclined.Ok;
}

fn reg_translate(eng: Engine&, m: ModuleHandle, body: i64, budget: RegBudget&,
        has_prefix: bool, prefix_end: i64, out: RegLoweredFunction&) -> RegDeclined {
    reg_clear_lowered(out);
    var tx = budget;
    var adm = RegAdmission {};
    let ast = if has_prefix {
        reg_inspect_prefix(eng, m, body, tx, prefix_end, adm)
    } else {
        reg_inspect(eng, m, body, tx, adm)
    };
    if ast != RegDeclined.Ok { return ast; }
    let locals = adm.locals.len;
    let peak = (adm.slots as i64) - locals;
    let bi = module_body_index(eng, m, body);
    if bi < 0 { return RegDeclined.Metadata; }
    let b = eng.pool.bodies[bi];
    let n = if has_prefix { prefix_end + 1 } else { b.insns_len };
    var table_extra: i64 = 0;
    var memory_count: i64 = 0;
    for ins in eng.pool.insns[b.insns_start..b.insns_start + n] {
        if ins.opcode >= 0x28 && ins.opcode <= 0x3e {
            let nm, okm = reg_add(memory_count, 1);
            if !okm { return RegDeclined.Budget; }
            memory_count = nm;
        }
        if ins.imm_kind == wdec::IMM_BR_TABLE {
            let t1, ok1 = reg_add(wdec::pool_len(ins), 1);
            if !ok1 { return RegDeclined.Budget; }
            let nt, ok2 = reg_add(table_extra, t1);
            if !ok2 { return RegDeclined.Budget; }
            table_extra = nt;
        }
    }
    let n2, okn2 = reg_mul(n, 2);
    if !okn2 { return RegDeclined.Budget; }
    let edge_cap, okec = reg_add(n2, table_extra);
    if !okec { return RegDeclined.Budget; }
    let pool, okpl = reg_mul(n, peak);
    if !okpl { return RegDeclined.Budget; }

    // Planned peak bytes and analysis work (identical to Rust lower.rs).
    let b_ins, okbi = reg_mul(n, REG_LOWER_PER_INSN);
    if !okbi { return RegDeclined.Budget; }
    let b_pool, okbp = reg_mul(pool, REG_LOWER_PER_HEIGHT);
    if !okbp { return RegDeclined.Budget; }
    let pt0, okpt0 = reg_add(b_ins, b_pool);
    if !okpt0 { return RegDeclined.Budget; }
    let pt1, okpt1 = reg_add(pt0, REG_SIZE_LOWERED);
    if !okpt1 { return RegDeclined.Budget; }
    let b_mem, okbm = reg_mul(memory_count, REG_SIZE_MEM_ARG);
    if !okbm { return RegDeclined.Budget; }
    let planned_tables, okpt2 = reg_add(pt1, b_mem);
    if !okpt2 { return RegDeclined.Budget; }
    let l2, okl2 = reg_mul(locals, 2);
    if !okl2 { return RegDeclined.Budget; }
    let r2, okr2 = reg_mul(adm.results.len, 2);
    if !okr2 { return RegDeclined.Budget; }
    let lr0, oklr0 = reg_add(r2, peak);
    if !oklr0 { return RegDeclined.Budget; }
    let b_types, okbt = reg_add(l2, lr0);
    if !okbt { return RegDeclined.Budget; }
    let planned0, okp0 = reg_add(planned_tables, b_types);
    if !okp0 { return RegDeclined.Budget; }
    let pm_peak, okpmp = reg_mul(peak, REG_SIZE_EDGE_MOVE);
    if !okpmp { return RegDeclined.Budget; }
    let te_per0, okte0 = reg_add(REG_SIZE_EDGE_REQ, pm_peak);
    if !okte0 { return RegDeclined.Budget; }
    let te_per, okte1 = reg_add(te_per0, 12); // usize + u32 = 8 + 4
    if !okte1 { return RegDeclined.Budget; }
    let b_te, okbte = reg_mul(table_extra, te_per);
    if !okbte { return RegDeclined.Budget; }
    let planned, okpln = reg_add(planned0, b_te);
    if !okpln { return RegDeclined.Budget; }

    let aw0, okaw0 = reg_mul(n, 8);
    if !okaw0 { return RegDeclined.Budget; }
    let aw1, okaw1 = reg_mul(pool, 4);
    if !okaw1 { return RegDeclined.Budget; }
    let aw2, okaw2 = reg_add(aw0, aw1);
    if !okaw2 { return RegDeclined.Budget; }
    let pk4, okpk4 = reg_mul(peak, 4);
    if !okpk4 { return RegDeclined.Budget; }
    let pk44, okpk44 = reg_add(pk4, 4);
    if !okpk44 { return RegDeclined.Budget; }
    let aw_te, okawt = reg_mul(table_extra, pk44);
    if !okawt { return RegDeclined.Budget; }
    let aw3, okaw3 = reg_add(aw2, aw_te);
    if !okaw3 { return RegDeclined.Budget; }
    let imp4, okimp4 = reg_add(eng.modules[m.index].imports_len, 4);
    if !okimp4 { return RegDeclined.Budget; }
    let aw_mem, okawm = reg_mul(memory_count, imp4);
    if !okawm { return RegDeclined.Budget; }
    let analysis_work, okaw = reg_add(aw3, aw_mem);
    if !okaw || planned > tx.bytes || analysis_work > tx.work { return RegDeclined.Budget; }

    ensure_controls(eng, bi);
    let ctrl_base = eng.fast_fns[bi].control_start;

    var draft = RegDraft {};
    draft.cap_ops = n;
    draft.cap_events = n;
    draft.cap_stack = pool;
    draft.cap_targets = edge_cap;
    draft.cap_consts = n;
    draft.cap_memory = memory_count;
    draft.cap_results = pool;

    var stack: RegNumericType[>..] = [];
    var labels: RegLowerLabel[>..] = [];
    var lpool: RegNumericType[>..] = [];
    var edges: RegEdgeReq[>..] = [];
    var edge_moves: RegEdgeMove[>..] = [];
    var block_entries: i64[>..] = [];
    var dead = false;

    for pc in n {
        let ins = eng.pool.insns[b.insns_start + pc];
        if ins.opcode == 0xb && dead {
            if labels.len > 0 {
                let lbl = labels[labels.len - 1];
                let st = reg_replace_shape(stack,
                    lpool[lbl.prefix_start..lbl.prefix_start + lbl.prefix_len],
                    lpool[lbl.results_start..lbl.results_start + lbl.results_len], peak);
                if st != RegDeclined.Ok { return st; }
            } else {
                let empty_nt: RegNumericType[0] = [];
                let st = reg_replace_shape(stack, empty_nt, adm.results[..], peak);
                if st != RegDeclined.Ok { return st; }
            }
        }
        if stack.len > peak { return RegDeclined.Metadata; }
        let stack_start = draft.stack_slots.len as u32;
        for ty, h in stack {
            let slot = locals + h;
            if slot > 0xffffffff { return RegDeclined.Budget; }
            draft.stack_slots.push(RegStackSlot { slot: slot as u32, ty: ty });
        }
        let stack_end = draft.stack_slots.len as u32;
        let edge_start = draft.targets.len as u32;
        var tgt0: i64 = pc + 1;
        var tgt1: i64 = 0;
        var tgt_count: i64 = 1;
        var table_tgts: i64[>..] = [];
        var has_table = false;
        var op = RegOperation {};

        if has_prefix && pc == prefix_end {
            tgt_count = 0;
            op = RegOperation { kind: ROP_EXIT_TO_DECODED, .. };
        } else {
            let opc = ins.opcode;
            if opc == 0x20 && ins.imm_kind == wdec::IMM_INDEX {
                if (ins.a as i64) >= adm.locals.len { return RegDeclined.Metadata; }
                let ty = adm.locals[ins.a];
                let to = locals + stack.len;
                if to > 0xffffffff { return RegDeclined.Budget; }
                let st = reg_push_type(stack, ty, peak);
                if st != RegDeclined.Ok { return st; }
                op = RegOperation { kind: ROP_MOVE, a: ins.a, b: to as u32, in_ty: ty, out_ty: ty, .. };
            } else if (opc == 0x21 || opc == 0x22) && ins.imm_kind == wdec::IMM_INDEX {
                if (ins.a as i64) >= adm.locals.len { return RegDeclined.Metadata; }
                let ty = adm.locals[ins.a];
                let h, st = reg_pop_type(stack, ty);
                if st != RegDeclined.Ok { return st; }
                let from = locals + h;
                if from > 0xffffffff { return RegDeclined.Budget; }
                if opc == 0x22 {
                    let pst = reg_push_type(stack, ty, peak);
                    if pst != RegDeclined.Ok { return pst; }
                }
                op = RegOperation { kind: ROP_MOVE, a: from as u32, b: ins.a, in_ty: ty, out_ty: ty, .. };
            } else if opc >= 0x41 && opc <= 0x44 {
                var c = RegConstant {};
                if ins.imm_kind == wdec::IMM_I32 { c = RegConstant { ty: RegNumericType.I32, bits: ins.a as u64 }; }
                else if ins.imm_kind == wdec::IMM_I64 { c = RegConstant { ty: RegNumericType.I64, bits: ins.u64_val }; }
                else if ins.imm_kind == wdec::IMM_F32 { c = RegConstant { ty: RegNumericType.F32, bits: ins.a as u64 }; }
                else if ins.imm_kind == wdec::IMM_F64 { c = RegConstant { ty: RegNumericType.F64, bits: ins.u64_val }; }
                else { return RegDeclined.Metadata; }
                let to = locals + stack.len;
                if to > 0xffffffff { return RegDeclined.Budget; }
                let st = reg_push_type(stack, c.ty, peak);
                if st != RegDeclined.Ok { return st; }
                let cidx = draft.constants.len as u32;
                draft.constants.push(c);
                op = RegOperation { kind: ROP_CONST, a: cidx, b: to as u32, .. };
            } else if opc >= 0x28 && opc <= 0x3e && ins.imm_kind == wdec::IMM_MEMARG {
                let mty, _, is_store, mok = reg_memory_signature(opc);
                if !mok { return RegDeclined.Unsupported; }
                var val_slot: u32 = 0;
                if is_store {
                    let vh, vst = reg_pop_type(stack, mty);
                    if vst != RegDeclined.Ok { return vst; }
                    if locals + vh > 0xffffffff { return RegDeclined.Budget; }
                    val_slot = (locals + vh) as u32;
                }
                let ah, ast2 = reg_pop_type(stack, RegNumericType.I32);
                if ast2 != RegDeclined.Ok { return ast2; }
                if locals + ah > 0xffffffff { return RegDeclined.Budget; }
                let addr_slot = (locals + ah) as u32;
                if !is_store {
                    let pst = reg_push_type(stack, mty, peak);
                    if pst != RegDeclined.Ok { return pst; }
                    val_slot = addr_slot;
                }
                let arg_idx = draft.memory.len as u32;
                draft.memory.push(RegMemoryArg { memory: ins.b, offset: ins.u64_val, align: ins.a });
                op = RegOperation { kind: ROP_MEMORY, a: arg_idx, b: addr_slot, c: val_slot, .. };
            } else if (opc >= 0x45 && opc <= 0xc4) || (opc >= 0xfc00 && opc <= 0xfc07) {
                let ity, rty, is_bin, sok = reg_numeric_signature(opc);
                if !sok { return RegDeclined.Unsupported; }
                let rh, rst = reg_pop_type(stack, ity);
                if rst != RegDeclined.Ok { return rst; }
                if locals + rh > 0xffffffff { return RegDeclined.Budget; }
                let right = (locals + rh) as u32;
                if is_bin {
                    let lh, lst = reg_pop_type(stack, ity);
                    if lst != RegDeclined.Ok { return lst; }
                    if locals + lh > 0xffffffff { return RegDeclined.Budget; }
                    let left = (locals + lh) as u32;
                    op = RegOperation {
                        kind: ROP_BINARY, opcode: opc, a: left, b: right, c: left, in_ty: ity, out_ty: rty,
                    };
                } else {
                    op = RegOperation {
                        kind: ROP_UNARY, opcode: opc, a: right, b: right, c: 0, in_ty: ity, out_ty: rty,
                    };
                }
                let pst = reg_push_type(stack, rty, peak);
                if pst != RegDeclined.Ok { return pst; }
            } else if opc == 1 {
                op = RegOperation { kind: ROP_JUMP, a: (pc + 1) as u32, .. };
            } else if opc == 0x1a {
                if stack.len == 0 { return RegDeclined.Metadata; }
                let _ = stack.pop();
                op = RegOperation { kind: ROP_JUMP, a: (pc + 1) as u32, .. };
            } else if opc >= 2 && opc <= 4 {
                var cond_slot: u32 = 0;
                if opc == 4 {
                    let ch, cst = reg_pop_type(stack, RegNumericType.I32);
                    if cst != RegDeclined.Ok { return cst; }
                    if locals + ch > 0xffffffff { return RegDeclined.Budget; }
                    cond_slot = (locals + ch) as u32;
                }
                let ps, plen, rs, rlen, bst = reg_block_signature(eng, m, ins, peak, lpool);
                if bst != RegDeclined.Ok { return bst; }
                let base, tst = reg_tail(stack, lpool[ps..ps + plen]);
                if tst != RegDeclined.Ok { return tst; }
                let ce = eng.controls[ctrl_base + pc];
                if ce.end == 0xffffffff { return RegDeclined.Metadata; }
                let end_pc = ce.end as i64;
                if end_pc <= pc || end_pc >= b.insns_len || eng.pool.insns[b.insns_start + end_pc].opcode != 0xb {
                    return RegDeclined.Metadata;
                }
                if ce.other != 0xffffffff {
                    let oth = ce.other as i64;
                    if opc != 4 || oth <= pc || oth >= end_pc || eng.pool.insns[b.insns_start + oth].opcode != 5 {
                        return RegDeclined.Metadata;
                    }
                }
                let pfx_start = lpool.len;
                lpool.append(stack[..base]);
                labels.push(RegLowerLabel {
                    start: pc + 1, end: end_pc, is_loop: opc == 3,
                    prefix_start: pfx_start, prefix_len: base,
                    params_start: ps, params_len: plen,
                    results_start: rs, results_len: rlen,
                    parent_dead: dead,
                });
                block_entries.push(pc + 1);
                if opc == 4 {
                    let no = if ce.other != 0xffffffff { (ce.other as i64) + 1 } else { end_pc };
                    tgt1 = no;
                    tgt_count = 2;
                    block_entries.push(no);
                    op = RegOperation { kind: ROP_BRANCH, a: cond_slot, b: (pc + 1) as u32, c: no as u32, .. };
                } else {
                    op = RegOperation { kind: ROP_JUMP, a: (pc + 1) as u32, .. };
                }
            } else if opc == 5 {
                if labels.len == 0 { return RegDeclined.Metadata; }
                let lbl = labels[labels.len - 1];
                if !dead {
                    let rslice = lpool[lbl.results_start..lbl.results_start + lbl.results_len];
                    let rh, rst = reg_tail(stack, rslice);
                    if rst != RegDeclined.Ok || stack.len != lbl.prefix_len + lbl.results_len || rh != lbl.prefix_len {
                        return RegDeclined.Metadata;
                    }
                }
                tgt0 = lbl.end;
                let rst2 = reg_replace_shape(stack,
                    lpool[lbl.prefix_start..lbl.prefix_start + lbl.prefix_len],
                    lpool[lbl.params_start..lbl.params_start + lbl.params_len], peak);
                if rst2 != RegDeclined.Ok { return rst2; }
                dead = lbl.parent_dead;
                op = RegOperation { kind: ROP_JUMP, a: lbl.end as u32, .. };
            } else if (opc == 0xc || opc == 0xd) && ins.imm_kind == wdec::IMM_INDEX {
                var cond_slot: u32 = 0;
                if opc == 0xd {
                    let ch, cst = reg_pop_type(stack, RegNumericType.I32);
                    if cst != RegDeclined.Ok { return cst; }
                    if locals + ch > 0xffffffff { return RegDeclined.Budget; }
                    cond_slot = (locals + ch) as u32;
                }
                let target, est = reg_build_edge(pc, ins.a as i64, n, locals, stack, labels, lpool, adm.results[..], edges, edge_moves);
                if est != RegDeclined.Ok { return est; }
                tgt0 = target;
                if opc == 0xd {
                    tgt1 = pc + 1;
                    tgt_count = 2;
                    op = RegOperation { kind: ROP_BRANCH, a: cond_slot, b: target as u32, c: (pc + 1) as u32, .. };
                } else {
                    dead = true;
                    op = RegOperation { kind: ROP_JUMP, a: target as u32, .. };
                }
            } else if opc == 0xe && ins.imm_kind == wdec::IMM_BR_TABLE {
                let sh, sst = reg_pop_type(stack, RegNumericType.I32);
                if sst != RegDeclined.Ok { return sst; }
                if locals + sh > 0xffffffff { return RegDeclined.Budget; }
                let sel_slot = (locals + sh) as u32;
                let dlen = wdec::pool_len(ins);
                for j in dlen {
                    let depth = eng.pool.u32_pool[wdec::pool_start(ins) + j] as i64;
                    let target, est = reg_build_edge(pc, depth, n, locals, stack, labels, lpool, adm.results[..], edges, edge_moves);
                    if est != RegDeclined.Ok { return est; }
                    table_tgts.push(target);
                }
                let dtarget, dest = reg_build_edge(pc, ins.b as i64, n, locals, stack, labels, lpool, adm.results[..], edges, edge_moves);
                if dest != RegDeclined.Ok { return dest; }
                table_tgts.push(dtarget);
                let tend = draft.targets.len + table_tgts.len;
                if tend > 0xffffffff { return RegDeclined.Budget; }
                has_table = true;
                dead = true;
                op = RegOperation { kind: ROP_TABLE, a: sel_slot, b: edge_start, c: tend as u32, .. };
            } else if opc == 0xb && labels.len > 0 {
                let lbl = labels.pop();
                let rslice = lpool[lbl.results_start..lbl.results_start + lbl.results_len];
                let rh, rst = reg_tail(stack, rslice);
                if pc != lbl.end || rst != RegDeclined.Ok || stack.len != lbl.prefix_len + lbl.results_len || rh != lbl.prefix_len {
                    return RegDeclined.Metadata;
                }
                dead = lbl.parent_dead;
                op = RegOperation { kind: ROP_JUMP, a: (pc + 1) as u32, .. };
            } else if opc == 0xb || opc == 0xf {
                let start, rst = reg_tail(stack, adm.results[..]);
                if rst != RegDeclined.Ok { return rst; }
                let first = draft.results.len as u32;
                for h in start..stack.len {
                    if locals + h > 0xffffffff { return RegDeclined.Budget; }
                    draft.results.push((locals + h) as u32);
                }
                tgt0 = n;
                if opc == 0xf { dead = true; }
                op = RegOperation { kind: ROP_EXIT, a: first, b: draft.results.len as u32, .. };
            } else {
                return RegDeclined.Unsupported;
            }
        }

        if stack.len > peak || draft.stack_slots.len > pool || draft.results.len > pool {
            return RegDeclined.Metadata;
        }
        if has_table {
            for t in table_tgts { draft.targets.push(t as u32); }
        } else {
            if tgt_count >= 1 { draft.targets.push(tgt0 as u32); }
            if tgt_count == 2 { draft.targets.push(tgt1 as u32); }
        }
        draft.events.push(RegSourceEvent {
            source_pc: pc, opcode: ins.opcode, effect: source_effect(ins.opcode),
            fuel_charge: 1, cancellation_checkpoint: true,
            stack_start: stack_start, stack_end: stack_end,
            succ_start: edge_start, succ_end: draft.targets.len as u32,
        });
        draft.operations.push(op);
    }

    if !has_prefix && labels.len != 0 { return RegDeclined.Metadata; }

    let be_bytes, okbe = reg_mul(n2, 8);
    if !okbe { return RegDeclined.Budget; }
    let er_bytes, oker = reg_mul(edge_cap, REG_SIZE_EDGE_REQ);
    if !oker { return RegDeclined.Budget; }
    let eb0, okeb0 = reg_add(er_bytes, be_bytes);
    if !okeb0 { return RegDeclined.Budget; }
    var extra_bytes, okeb = reg_add(REG_SIZE_LOWER_EXTRA, eb0);
    if !okeb { return RegDeclined.Budget; }
    let em_bytes, okem = reg_mul(edge_moves.len, REG_SIZE_EDGE_MOVE);
    if !okem { return RegDeclined.Budget; }
    extra_bytes, okeb = reg_add(extra_bytes, em_bytes);
    if !okeb { return RegDeclined.Budget; }

    var program = RegFunction {};
    let pst = if has_prefix {
        reg_from_prefix_draft(eng, m, adm, draft, tx, prefix_end, program)
    } else {
        reg_from_draft(eng, m, adm, draft, tx, program)
    };
    if pst != RegDeclined.Ok { return pst; }
    let rst = reg_budget_reserve(tx, analysis_work, extra_bytes);
    if rst != RegDeclined.Ok { return rst; }

    let total_work, oktw = reg_add(program.work, analysis_work);
    if !oktw { return RegDeclined.Budget; }
    let total_bytes, oktb = reg_add(program.retained_bytes, extra_bytes);
    if !oktb { return RegDeclined.Budget; }

    budget = tx;
    out.engine = program.engine;
    out.source = program.source;
    out.body = program.body;
    out.type_index = program.type_index;
    out.stack_peak = program.stack_peak;
    out.slots = program.slots;
    out.adm_work = program.adm_work;
    out.locals.append(program.locals[..]);
    out.results_ty.append(program.results_ty[..]);
    out.operations.append(program.operations[..]);
    out.events.append(program.events[..]);
    out.stack_slots.append(program.stack_slots[..]);
    out.targets.append(program.targets[..]);
    out.constants.append(program.constants[..]);
    out.memory.append(program.memory[..]);
    out.result_slots.append(program.result_slots[..]);
    out.program_work = program.work;
    out.program_bytes = program.retained_bytes;
    out.edges.append(edges[..]);
    out.edge_moves.append(edge_moves[..]);
    out.block_entries.append(block_entries[..]);
    out.work = total_work;
    out.retained_bytes = total_bytes;
    return RegDeclined.Ok;
}

fn reg_lower(eng: Engine&, m: ModuleHandle, body: i64, budget: RegBudget&, out: RegLoweredFunction&) -> RegDeclined {
    return reg_translate(eng, m, body, budget, false, 0, out);
}

fn reg_lower_prefix(eng: Engine&, m: ModuleHandle, body: i64, budget: RegBudget&, out: RegLoweredFunction&) -> RegDeclined {
    reg_clear_lowered(out);
    let bi = module_body_index(eng, m, body);
    if bi < 0 { return RegDeclined.Metadata; }
    let b = eng.pool.bodies[bi];
    let imports_len = eng.modules[m.index].imports_len;
    var scan: i64 = 0;
    var end: i64 = -1;
    for pc in b.insns_len {
        let ins = eng.pool.insns[b.insns_start + pc];
        let s1, ok1 = reg_add(scan, 1);
        if !ok1 { return RegDeclined.Budget; }
        scan = s1;
        if ins.imm_kind == wdec::IMM_MEMARG {
            let s2, ok2 = reg_add(scan, imports_len);
            if !ok2 { return RegDeclined.Budget; }
            scan = s2;
        }
        if scan > budget.work { return RegDeclined.Budget; }
        if !reg_prefix_instruction(eng, m, ins) {
            end = pc;
            break;
        }
    }
    if end <= 0 { return RegDeclined.Unsupported; }
    var tx = budget;
    let rst = reg_budget_reserve(tx, scan, 0);
    if rst != RegDeclined.Ok { return rst; }
    let lst = reg_translate(eng, m, body, tx, true, end, out);
    if lst != RegDeclined.Ok { return lst; }
    let nw, okw = reg_add(out.work, scan);
    if !okw { reg_clear_lowered(out); return RegDeclined.Budget; }
    out.work = nw;
    budget = tx;
    return RegDeclined.Ok;
}

fn reg_exits_transition(op: u16) -> bool {
    return op == 0x08 || op == 0x0a || (op >= 0x10 && op <= 0x15) || op == 0x1f ||
           (op >= 0xd0 && op <= 0xd6) || (op >= 0xe0 && op <= 0xe6) || (op >= 0xfb00 && op <= 0xfbff);
}

fn reg_exits_prepare(eng: Engine&, m: ModuleHandle, body: i64, budget: RegBudget&, out: RegLoweredFunction&) -> bool {
    reg_clear_lowered(out);
    let bi = module_body_index(eng, m, body);
    if bi < 0 { return false; }
    let b = eng.pool.bodies[bi];
    var tx = budget;
    if reg_budget_reserve(tx, b.insns_len, 0) != RegDeclined.Ok { return false; }
    var has_trans = false;
    for ins in eng.pool.insns[b.insns_start..b.insns_start + b.insns_len] {
        if reg_exits_transition(ins.opcode) { has_trans = true; break; }
    }
    if !has_trans { return false; }
    if reg_lower_prefix(eng, m, body, tx, out) != RegDeclined.Ok { return false; }
    let nw, okw = reg_add(out.work, b.insns_len);
    if !okw { reg_clear_lowered(out); return false; }
    out.work = nw;
    budget = tx;
    return true;
}
