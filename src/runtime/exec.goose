namespace wrt;

import std;
import os;
import math;
import binary;
import types.error;
import types.features;
import types.types;
import decode.module;
import validate.subtype;
import runtime.numeric;
import runtime.scalar_memory;
import runtime.v128;
import runtime.store;
import runtime.links;
import runtime.cursor;
import runtime.view_io;
import runtime.packed;
import runtime.gc;
import runtime.rollback;
import runtime.canonical;
import runtime.fast;
import runtime.lowered;
import runtime.budget;

// ---- Subtype / runtime type matching helpers over Engine ----

fn eng_is_supertype(eng: const Engine&, m1: i64, sub: u32, m2: i64, sup: u32) -> bool {
    // Both IDs belong to this engine. Registration already checked each
    // declared chain against the engine's work budget.
    let matches, _ = canonical_subtype(eng, canonical_id(eng, m1, sub), canonical_id(eng, m2, sup), false, eng.config.limits.max_type_work);
    return matches;
}

fn pooled_ref(eng: const Engine&, mod_id: i64, ty: wtype::RefType) -> wtype::RefType {
    var result = ty;
    if ty.heap.kind == wtype::HeapKind.Defined || ty.heap.kind == wtype::HeapKind.ExactDefined {
        result.heap.idx += eng.modules[mod_id].subtypes_start as u32;
    }
    return result;
}

fn null_matches(eng: const Engine&, source_mod: i64, source: wtype::HeapType, target_mod: i64, expected: wtype::RefType) -> bool {
    if !expected.nullable { return false; }
    if source.kind == wtype::HeapKind.Defined || source.kind == wtype::HeapKind.ExactDefined {
        if source_mod < 0 || source.idx >= eng.modules[source_mod].subtypes_len { return false; }
    }
    let actual = pooled_ref(eng, source_mod, wtype::RefType { heap: source, .. });
    return wval::heap_top_kind(eng.pool, actual.heap) == wval::heap_top_kind(eng.pool, pooled_ref(eng, target_mod, expected).heap);
}

fn convert_extern(r: wtype::RefVal&, external: bool) {
    if r.kind == wtype::RefKind.Null {
        r.heap = wtype::heap_abstract(if external { wtype::HeapKind.NoExtern } else { wtype::HeapKind.None });
    } else {
        r.external = external;
    }
}

fn linked_ref_matches(eng: const Engine&, m1: i64, a: wtype::RefType, m2: i64, b: wtype::RefType) -> bool {
    let defined1 = a.heap.kind == wtype::HeapKind.Defined || a.heap.kind == wtype::HeapKind.ExactDefined;
    let defined2 = b.heap.kind == wtype::HeapKind.Defined || b.heap.kind == wtype::HeapKind.ExactDefined;
    if defined1 && defined2 {
        if a.nullable && !b.nullable { return false; }
        if b.heap.kind == wtype::HeapKind.ExactDefined {
            return a.heap.kind == b.heap.kind && canonical_id(eng, m1, a.heap.idx) == canonical_id(eng, m2, b.heap.idx);
        }
        return eng_is_supertype(eng, m1, a.heap.idx, m2, b.heap.idx);
    }
    return wval::ref_matches(eng.pool, pooled_ref(eng, m1, a), pooled_ref(eng, m2, b));
}

fn func_inst_matches(eng: const Engine&, fi: FuncInst, mod_id: i64, type_idx: u32, exact: bool = false) -> bool {
    let actual = if fi.is_host {
        CanonicalTypeId { engine: eng.engine_id, index: fi.host_canonical }
    } else {
        canonical_id(eng, fi.mod_id, fi.type_idx)
    };
    let expected = canonical_id(eng, mod_id, type_idx);
    let matches, _ = canonical_subtype(eng, actual, expected, exact, eng.config.limits.max_type_work);
    return matches;
}

fn abstract_ref_matches(rv: wtype::RefVal, target: wtype::HeapKind) -> bool {
    if rv.kind == wtype::RefKind.Null { return false; }
    if rv.external { return target == wtype::HeapKind.Extern; }
    match target {
        Any => rv.kind == wtype::RefKind.I31 || rv.kind == wtype::RefKind.Struct || rv.kind == wtype::RefKind.Array || rv.kind == wtype::RefKind.Extern,
        Eq => rv.kind == wtype::RefKind.I31 || rv.kind == wtype::RefKind.Struct || rv.kind == wtype::RefKind.Array,
        I31 => rv.kind == wtype::RefKind.I31,
        Struct => rv.kind == wtype::RefKind.Struct,
        Array => rv.kind == wtype::RefKind.Array,
        Func => rv.kind == wtype::RefKind.Func,
        Extern => false,
        Exn => rv.kind == wtype::RefKind.Exn,
        Cont => rv.kind == wtype::RefKind.Cont,
        None => false,
        NoFunc => false,
        NoExtern => false,
        NoExn => false,
        NoCont => false,
        Defined => false,
        ExactDefined => false,
    }
}

fn ref_matches_heap_runtime(
    eng: const Engine&,
    s: const Store&,
    mod_id: i64,
    rv: wtype::RefVal,
    nullable: bool,
    target: wtype::HeapType,
) -> bool {
    let counters = s.perf;
    if counters { counter_add(counters.subtype_probes,1); }
    if rv.kind == wtype::RefKind.Null {
        return nullable;
    }
    if rv.external { return target.kind == wtype::HeapKind.Extern; }
    match target.kind {
        Defined => {
            if rv.kind == wtype::RefKind.Struct || rv.kind == wtype::RefKind.Array {
                let obj = s.gc_objs[rv.idx];
                return eng_is_supertype(eng, obj.mod_id, obj.type_idx, mod_id, target.idx);
            }
            if rv.kind == wtype::RefKind.Func {
                let fi = s.funcs[rv.idx];
                return func_inst_matches(eng, fi, mod_id, target.idx);
            }
            if rv.kind == wtype::RefKind.Cont {
                let ct = s.conts[rv.idx];
                if ct.synthetic { return ct.canonical == canonical_id(eng, mod_id, target.idx).index; }
                return eng_is_supertype(eng, ct.mod_id, ct.type_idx, mod_id, target.idx);
            }
            return false;
        },
        ExactDefined => {
            if rv.kind == wtype::RefKind.Struct || rv.kind == wtype::RefKind.Array {
                let obj = s.gc_objs[rv.idx];
                return canonical_id(eng, obj.mod_id, obj.type_idx) == canonical_id(eng, mod_id, target.idx);
            }
            if rv.kind == wtype::RefKind.Cont {
                let ct = s.conts[rv.idx];
                let id = if ct.synthetic { ct.canonical } else { canonical_id(eng, ct.mod_id, ct.type_idx).index };
                return id == canonical_id(eng, mod_id, target.idx).index;
            }
            if rv.kind == wtype::RefKind.Func {
                let fi = s.funcs[rv.idx];
                return func_inst_matches(eng, fi, mod_id, target.idx, true);
            }
            return false;
        },
        _ => abstract_ref_matches(rv,target.kind),
    }
}

fn array_bounds_trap(message: const u8[:] = "out of bounds") -> wtype::Error {
    var err = wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds,message);
    err.array_bounds = true;
    return err;
}

fn descriptor_matches(s: const Store&, value: wtype::RefVal, descriptor: wtype::RefVal) -> bool {
    let counters = s.perf;
    if counters { counter_add(counters.subtype_probes,1); }
    if value.kind != wtype::RefKind.Struct || value.external || descriptor.external
        || gc_check(s,value).kind != wtype::ErrorKind.None
        || gc_check(s,descriptor).kind != wtype::ErrorKind.None { return false; }
    let obj = s.gc_objs[value.idx];
    return obj.has_desc && obj.desc_ref.idx == descriptor.idx && obj.desc_ref.gen == descriptor.gen;
}

// ---- Constant expression evaluator ----

fn eval_const_expr(
    eng: const Engine&,
    s: Store&,
    mod_id: i64,
    inst_id: i64,
    expr: wdec::ExprSpan,
) -> wtype::Value, wtype::Error {
    var estack: wtype::Value[>..<] = [];
    for ip in expr.start..expr.start + expr.len {
        let ins = eng.pool.insns[ip];
        let op = ins.opcode;
        record_opcode(s, op);
        if op == 0x0B { break; }
        else if op == 0x41 { estack.push(wtype::val_u32(ins.a)); }
        else if op == 0x42 { estack.push(wtype::val_u64(ins.u64_val)); }
        else if op == 0x43 { estack.push(wtype::val_f32_bits(ins.a)); }
        else if op == 0x44 { estack.push(wtype::val_f64_bits(ins.u64_val)); }
        else if op == 0xFD0C { estack.push(wtype::val_v128(ins.u64_val, ins.u64_val2)); }
        else if op == 0x23 {
            let gaddr = store_inst_global(s, inst_id, ins.a);
            estack.push(s.globals[gaddr].val);
        } else if op == 0xD0 {
            estack.push(wtype::val_ref(wtype::ref_null(wdec::heap_immediate(ins))));
        } else if op == 0xD2 {
            let faddr = store_inst_func(s, inst_id, ins.a);
            estack.push(wtype::val_ref(store_func_ref(s, faddr)));
        } else if op == 0x6A {
            let b = wtype::val_as_u32(estack.pop());
            let a = wtype::val_as_u32(estack.pop());
            estack.push(wtype::val_u32(a + b));
        } else if op == 0x6B {
            let b = wtype::val_as_u32(estack.pop());
            let a = wtype::val_as_u32(estack.pop());
            estack.push(wtype::val_u32(a - b));
        } else if op == 0x6C {
            let b = wtype::val_as_u32(estack.pop());
            let a = wtype::val_as_u32(estack.pop());
            estack.push(wtype::val_u32(a * b));
        } else if op == 0x7C {
            let b = wtype::val_as_u64(estack.pop());
            let a = wtype::val_as_u64(estack.pop());
            estack.push(wtype::val_u64(a + b));
        } else if op == 0x7D {
            let b = wtype::val_as_u64(estack.pop());
            let a = wtype::val_as_u64(estack.pop());
            estack.push(wtype::val_u64(a - b));
        } else if op == 0x7E {
            let b = wtype::val_as_u64(estack.pop());
            let a = wtype::val_as_u64(estack.pop());
            estack.push(wtype::val_u64(a * b));
        } else if op == 0xFB1C {
            let v = wtype::val_as_u32(estack.pop());
            estack.push(wtype::val_ref(wtype::ref_i31(v)));
        } else if op == 0xFB00 || op == 0xFB01 || op == 0xFB20 || op == 0xFB21 {
            let sr = eng_subtype(eng, mod_id, ins.a);
            var has_desc = false;
            var desc_ref = wtype::RefVal {};
            if op == 0xFB20 || op == 0xFB21 {
                desc_ref = estack.pop().ref_val;
                if desc_ref.kind == wtype::RefKind.Null {
                    return wtype::Value {}, wtype::err_trap(wtype::TrapCode.NullReference, "null descriptor");
                }
                has_desc = true;
            }
            let budget = gc_check_payload(s, sr.len1, false);
            if !wtype::err_is_ok(budget) { return wtype::Value {}, budget; }
            var fvals: wtype::Value[>..] = [];
            if op == 0xFB00 || op == 0xFB20 {
                fvals.resize(sr.len1, wtype::Value {});
                var fi = sr.len1 - 1;
                while fi >= 0 {
                    fvals[fi] = estack.pop();
                    fi -= 1;
                }
            } else {
                for fi in 0..sr.len1 {
                    let ft = eng.pool.fields[sr.start1 + fi];
                    fvals.push(wtype::val_default(wtype::storage_unpacked(ft.storage)));
                }
            }
            let rv, egc = gc_alloc_struct(eng, s, mod_id, ins.a, fvals, has_desc, desc_ref);
            if !wtype::err_is_ok(egc) { return wtype::Value {}, egc; }
            estack.push(wtype::val_ref(rv));
        } else if op == 0xFB06 || op == 0xFB07 || op == 0xFB08 {
            let ft = eng.pool.fields[eng_subtype(eng, mod_id, ins.a).start1];
            let n: i64 = if op == 0xFB08 { ins.b as i64 } else { wtype::val_as_u32(estack.pop()) as i64 };
            let budget = gc_check_payload(s, n, true);
            if !wtype::err_is_ok(budget) { return wtype::Value {}, budget; }
            var init = wtype::Value {};
            var evals: wtype::Value[>..] = [];
            if op == 0xFB08 {
                evals.resize(n, wtype::Value {});
                var ei = n;
                while ei > 0 { ei -= 1; evals[ei] = estack.pop(); }
            } else {
                init = if op == 0xFB06 { estack.pop() } else { wtype::val_default(wtype::storage_unpacked(ft.storage)) };
            }
            let rv, egc = new_guest_array(s,mod_id,ins.a,n,ft.storage,init,evals);
            if !wtype::err_is_ok(egc) { return wtype::Value {}, egc; }
            estack.push(wtype::val_ref(rv));
        } else if op == 0xFB1A || op == 0xFB1B {
            convert_extern(estack[estack.len - 1].ref_val, op == 0xFB1B);
        }
    }
    if estack.len == 0 {
        return wtype::Value {}, wtype::err_new(wtype::ErrorKind.Validation, "empty constant expression");
    }
    return estack[estack.len - 1], wtype::err_ok();
}

// ---- Helper: prepare & push a call frame ----

fn push_guest_frame(eng: const Engine&, s: Store&, faddr: u32, arg_start: i64) -> wtype::Error {
    if s.frames.len >= s.limits.max_call_depth {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit, "call depth exhausted");
    }
    let fi = s.funcs[faddr];
    let st = eng_subtype(eng, fi.mod_id, fi.type_idx);
    let me = eng.modules[fi.mod_id];
    let body = eng.pool.bodies[me.bodies_start + fi.local_idx];

    let locs_base = s.locals.len;
    let total_locs = st.len1 + body.locals_len;
    if total_locs > local_slot_limit(s.limits) - locs_base {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit, "active local slots limit");
    }
    // Move params from stack[arg_start..arg_start+len1] into locals
    for i in 0..st.len1 {
        s.locals.push(s.stack[arg_start + i]);
    }
    s.stack.resize(arg_start, wtype::Value {});
    // Default-initialize declared locals
    if eng.fast_fns[me.bodies_start + fi.local_idx].i32_locals {
        s.locals.resize(locs_base + total_locs,wtype::val_i32(0));
    } else {
        for i in 0..body.locals_len {
            let lt = eng.pool.local_types[body.locals_start + i];
            s.locals.push(wtype::val_default(lt));
        }
    }

    let lbl_base = s.labels.len;
    let end_ip = body.insns_start + body.insns_len - 1;
    s.labels.push(LabelFrame {
        opcode: 0x00,
        stack_height: arg_start,
        arity: st.len2,
        target_ip: end_ip,
        open_ip: -1,
    });
    let counters = s.perf;
    if counters { counter_add(counters.frame_entries,1); }
    s.frames.push(CallFrame {
        func_addr: faddr,
        mod_id: fi.mod_id,
        inst_id: fi.inst_id,
        ip: body.insns_start,
        entry_ip: body.insns_start,
        end_ip: end_ip,
        locals_base: locs_base,
        locals_count: total_locs,
        stack_base: arg_start,
        labels_base: lbl_base,
        arity: st.len2,
        ..
    });
    return wtype::err_ok();
}

// ---- Helper: pop active frame on return ----

fn pop_active_frame(s: Store&) {
    let f = s.frames.pop();
    let counters = s.perf;
    if counters && f.arity > 0 { counter_add(counters.branch_result_allocations,1); }
    let res_start = s.stack.len - f.arity;
    for i in 0..f.arity {
        s.stack[f.stack_base + i] = s.stack[res_start + i];
    }
    s.stack.resize(f.stack_base + f.arity, wtype::Value {});
    s.locals.resize(f.locals_base, wtype::Value {});
    s.labels.resize(f.labels_base, LabelFrame {});
}

// ---- Helper: branch to relative label depth ----

fn table_depth(eng: const Engine&, ins: const wdec::Instruction&, selector: i64) -> i64 {
    return if selector < wdec::pool_len(ins) { eng.pool.u32_pool[wdec::pool_start(ins)+selector] } else { ins.b };
}

fn do_branch(s: Store&, frame_idx: i64, depth: i64) {
    let f = s.frames[frame_idx];
    let target_lbl_idx = s.labels.len - 1 - depth;
    let lbl = s.labels[target_lbl_idx];
    let arity = lbl.arity;
    let vals_start = s.stack.len - arity;
    // Move branch values down to lbl.stack_height
    for i in 0..arity {
        s.stack[lbl.stack_height + i] = s.stack[vals_start + i];
    }
    s.stack.resize(lbl.stack_height + arity, wtype::Value {});
    if lbl.opcode == 0x03 {
        // Loop: keep loop label, jump to loop body start (target_ip + 1)
        s.labels.resize(target_lbl_idx + 1, LabelFrame {});
        s.frames[frame_idx].ip = lbl.target_ip + 1;
    } else if target_lbl_idx == f.labels_base {
        // Branching out of function root label == return
        pop_active_frame(s);
    } else {
        // Block / If / TryTable: pop label, jump past matching end
        s.labels.resize(target_lbl_idx, LabelFrame {});
        s.frames[frame_idx].ip = lbl.target_ip + 1;
    }
}

// ---- Exception propagation ----

fn unwind_exception(eng: const Engine&, s: Store&, exn_idx: u32, start_frames: i64) -> bool {
    let exn = s.exns[exn_idx];
    while s.frames.len > start_frames {
        let fi = s.frames.len - 1;
        let f = s.frames[fi];
        var li = s.labels.len - 1;
        while li >= f.labels_base {
            let lbl = s.labels[li];
            if lbl.opcode == 0x1F {
                let tins = eng.pool.insns[lbl.open_ip];
                for ci in wdec::pool_start(tins)..wdec::pool_start(tins) + wdec::pool_len(tins) {
                    let c = eng.pool.catches[ci];
                    var matched = false;
                    if c.kind == 2 || c.kind == 3 {
                        matched = true;
                    } else if c.has_tag {
                        let c_tag_addr = store_inst_tag(s, f.inst_id, c.tag);
                        if c_tag_addr == exn.tag_addr { matched = true; }
                    }
                    if matched {
                        // Target label is relative to the try_table's enclosing label!
                        let enclosing_top = li - 1;
                        let target_li = enclosing_top - (c.label as i64);
                        let tlbl = s.labels[target_li];
                        s.stack.resize(tlbl.stack_height, wtype::Value {});
                        if c.kind == 0 || c.kind == 1 {
                            for k in 0..exn.vals_len {
                                s.stack.push(s.exn_vals[exn.vals_start + k]);
                            }
                        }
                        if c.kind == 1 || c.kind == 3 {
                            s.stack.push(exception_value(s, exn_idx));
                        }
                        if tlbl.opcode == 0x03 {
                            s.labels.resize(target_li + 1, LabelFrame {});
                            s.frames[fi].ip = tlbl.target_ip + 1;
                        } else if target_li == f.labels_base {
                            pop_active_frame(s);
                        } else {
                            s.labels.resize(target_li, LabelFrame {});
                            s.frames[fi].ip = tlbl.target_ip + 1;
                        }
                        return true;
                    }
                }
            }
            li -= 1;
        }
        // No catch in this frame; pop frame and continue unwinding
        s.stack.resize(f.stack_base, wtype::Value {});
        s.locals.resize(f.locals_base, wtype::Value {});
        s.labels.resize(f.labels_base, LabelFrame {});
        let _ = s.frames.pop();
    }
    return false;
}

fn tag_signature(eng: const Engine&, tag: TagInst) -> wtype::SubTypeRec {
    if tag.mod_id < 0 { return tag.host_signature; }
    return eng_subtype(eng, tag.mod_id, tag.type_idx);
}

fn tag_matches(eng: const Engine&, s: const Store&, tag: TagInst, mod_id: i64, type_idx: u32) -> bool {
    if tag.mod_id >= 0 { return canonical_id(eng, tag.mod_id, tag.type_idx) == canonical_id(eng, mod_id, type_idx); }
    let ty = eng_subtype(eng, mod_id, type_idx);
    let st = tag.host_signature;
    if st.len1 != ty.len1 || st.len2 != ty.len2 { return false; }
    for i in st.len1 { if s.host_val_types[st.start1 + i] != eng.pool.val_types[ty.start1 + i] { return false; } }
    for i in st.len2 { if s.host_val_types[st.start2 + i] != eng.pool.val_types[ty.start2 + i] { return false; } }
    return true;
}

fn allocate_exception(eng: const Engine&, s: Store&, tag_addr: u32, payload: const wtype::Value[:], source_mod: i64 = -1) -> u32, wtype::Error {
    return allocate_tag_exception(eng,s,handle(s,wtype::ExternalKind.Tag,tag_addr),payload,source_mod);
}

fn allocate_tag_exception(eng: const Engine&, s: Store&, tag: HostHandle, payload: const wtype::Value[:], source_mod: i64 = -1) -> u32, wtype::Error {
    let budget = reserve_objects(s, 1);
    if !wtype::err_is_ok(budget) { return 0, budget; }
    let valid = validate_values(s,payload);
    if !wtype::err_is_ok(valid) { return 0,valid; }
    if !handle_valid(s,tag,wtype::ExternalKind.Tag,s.tags.len) {
        return 0,wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle");
    }
    let tag_addr = tag.addr;
    let tg = s.tags[tag_addr];
    let ty = tag_signature(eng, tg);
    if ty.len2 != 0 { return 0, wtype::err_new(wtype::ErrorKind.Host, "exception tag must have no results"); }
    if ty.len1 != payload.len { return 0, wtype::err_new(wtype::ErrorKind.Host, "exception payload type mismatch"); }
    for j in ty.len1 {
        let expected = if tg.mod_id < 0 { s.host_val_types[ty.start1 + j] } else { eng.pool.val_types[ty.start1 + j] };
        if !validated_value_matches(eng, s, tg.mod_id, payload[j], expected, source_mod) {
            return 0, wtype::err_new(wtype::ErrorKind.Host, "exception payload type mismatch");
        }
    }
    let vstart = s.exn_vals.len;
    s.exn_vals.append(payload);
    var idx = s.exns.len as u32;
    if s.exn_free.len > 0 { idx = s.exn_free.pop(); }
    else { s.exns.push(ExnRec {}); }
    let gen = s.exns[idx].gen;
    s.exn_serial += 1;
    s.exns[idx] = ExnRec { serial: s.exn_serial, gen: gen, tag_addr: tag_addr, vals_start: vstart, vals_len: ty.len1, .. };
    s.exn_order.push(idx);
    return idx, wtype::err_ok();
}

fn exception_from_stack(eng: const Engine&, s: Store&, source_mod: i64, tag_addr: u32) -> u32, wtype::Error {
    let base = s.stack.len - tag_signature(eng, s.tags[tag_addr]).len1;
    let idx, err = allocate_exception(eng, s, tag_addr, s.stack[base..], source_mod);
    if wtype::err_is_ok(err) { s.stack.resize(base, wtype::Value {}); }
    return idx, err;
}

// A prompt belongs to the boundary between the resumer and the resumed
// call. A tail call replaces the callee but keeps that boundary intact.
fn set_prompt(s: Store&, fi: i64, cont_idx: u32, resume_ip: i64) {
    s.frames[fi].is_cont_root = true;
    s.frames[fi].resume_ins_ip = resume_ip;
    s.frames[fi].cont_idx = cont_idx;
}

fn continuation_ready(s: const Store&, rv: wtype::RefVal) -> wtype::Error {
    if rv.kind == wtype::RefKind.Null {
        return wtype::err_trap(wtype::TrapCode.NullReference, "null continuation reference");
    }
    if !continuation_valid(s, rv) || s.conts[rv.idx].used {
        return wtype::err_trap(wtype::TrapCode.Other, "continuation already consumed");
    }
    return wtype::err_ok();
}

fn continuation_ref(s: const Store&, idx: u32, ty: u32) -> wtype::Value {
    wtype::val_ref(wtype::RefVal { kind: wtype::RefKind.Cont, heap: wtype::heap_defined(ty), idx: idx, gen: s.conts[idx].gen, owner: s.store_id, .. })
}

fn find_prompt(eng: const Engine&, s: const Store&, start: i64, tag: u32, switching: bool) -> i64, i64 {
    var fi = s.frames.len - 1;
    while fi > start {
        let f = s.frames[fi];
        if f.is_cont_root {
            let ins = eng.pool.insns[f.resume_ins_ip];
            for i in wdec::pool_start(ins)..wdec::pool_start(ins) + wdec::pool_len(ins) {
                let h = eng.pool.resume_handlers[i];
                if h.is_switch == switching && store_inst_tag(s, s.frames[fi - 1].inst_id, h.tag) == tag {
                    return fi, h.label;
                }
            }
        }
        fi -= 1;
    }
    return -1, -1;
}

// Validation ensures that the last branch operand is a typed continuation.
fn handler_type(eng: const Engine&, s: const Store&, root_idx: i64, depth: i64) -> u32 {
    let parent = s.frames[root_idx - 1];
    let lbl = s.labels[s.frames[root_idx].labels_base - 1 - depth];
    if lbl.open_ip < 0 {
        let ft = eng_subtype(eng, parent.mod_id, s.funcs[parent.func_addr].type_idx);
        return eng.pool.val_types[ft.start2 + ft.len2 - 1].ref_type.heap.idx;
    }
    let ins = eng.pool.insns[lbl.open_ip];
    if ins.imm_kind == wdec::IMM_BLOCK_TYPE || (ins.imm_kind == wdec::IMM_TRY_TABLE && ins.aux == 1) {
        return wdec::heap_immediate(ins).idx;
    }
    let ft = eng_subtype(eng, parent.mod_id, ins.u64_val as u32);
    if lbl.opcode == 0x03 { return eng.pool.val_types[ft.start1 + ft.len1 - 1].ref_type.heap.idx; }
    return eng.pool.val_types[ft.start2 + ft.len2 - 1].ref_type.heap.idx;
}

// Model the default 64-bit runtime's Vec growth independently of Goose's
// shared pools. split_off retains exactly the moved elements, whereas an
// unhandled suspension moves the entire invocation including spare capacity.
fn retained_capacity(current: i64, needed: i64) -> i64 {
    if needed <= current { return current; }
    var next = current*2;
    if next < 4 { next = 4; }
    return if needed > next { needed } else { next };
}

fn continuation_header(arity: i64) -> i64 {
    // ContinuationState plus a ValType and optional canonical ID per slot.
    return 208 + arity*(12+24);
}

fn continuation_fits(s: const Store&, additional: i64) -> bool {
    return additional <= s.limits.max_continuation_bytes - continuation_bytes(s);
}

// Reclaim abandoned ranges before growing a pool beyond the byte budget.
// No GC identities change. Call before taking offsets into these pools.
fn prepare_continuation_storage(s: Store&, additional: i64) {
    let pooled = s.cont_vals.len*32 + s.cont_labels.len*64 + s.cont_frames.len*144;
    if pooled > s.limits.max_continuation_bytes - additional { compact_continuations(s); }
}

fn captured_bytes(eng: const Engine&, s: const Store&, first: i64, operands: i64,
    whole: bool, caps: CaptureCaps) -> i64 {
    let count = s.frames.len - first;
    var bytes = if whole { caps.frames*144 + caps.operands*32 } else { count*144 + operands*32 };
    var prompts: i64 = 0;
    for i in first..s.frames.len {
        let f = s.frames[i];
        let sig = eng_subtype(eng,f.mod_id,s.funcs[f.func_addr].type_idx);
        bytes += 32*f.locals_count + 64*f.label_capacity + 12*(sig.len1+sig.len2);
        // The delimiter itself stays with the resumer.
        if i > first && f.is_cont_root {
            prompts += 1;
            let handlers = wdec::pool_len(eng.pool.insns[f.resume_ins_ip]);
            bytes += 32*retained_capacity(0,handlers);
        }
    }
    if whole { return bytes + 48*retained_capacity(caps.prompts,prompts); }
    return bytes + 48*prompts;
}

// Save the complete segment above the selected prompt. Keep the payload
// on the caller's stack. All offsets are relative to the captured root so
// the segment may be resumed at a different depth and in another instance.
fn capture_segment(eng: const Engine&, s: Store&, first: i64, payload: i64, mod_id: i64, ty: u32,
    caps: CaptureCaps, unhandled_arity: i64 = -1) -> u32, wtype::Error {
    let base = s.frames[first];
    let end = s.stack.len - payload;
    var arity = unhandled_arity;
    if arity < 0 {
        let sig = eng_subtype(eng,mod_id,eng_subtype(eng,mod_id,ty).cont_func);
        arity = sig.len1 + sig.len2;
    }
    let segment = captured_bytes(eng,s,first,end-base.stack_base,unhandled_arity >= 0,caps);
    let header = continuation_header(arity);
    if !continuation_fits(s,header+segment) {
        return 0, wtype::err_new(wtype::ErrorKind.ResourceLimit, "continuation byte budget");
    }
    prepare_continuation_storage(s,segment);
    let c = ContRec {
        header_bytes: header, segment_bytes: segment,
        func_addr: base.func_addr, mod_id: mod_id, type_idx: ty, suspended: true,
        saved_frames_start: s.cont_frames.len, saved_frames_len: s.frames.len - first,
        saved_labels_start: s.cont_labels.len, saved_labels_len: s.labels.len - base.labels_base,
        saved_stack_start: s.cont_vals.len, saved_stack_len: end - base.stack_base,
        saved_locals_start: s.cont_vals.len + end - base.stack_base, saved_locals_len: s.locals.len - base.locals_base,
        fuel_active: s.fuel_active, fuel_remaining: s.fuel_remaining,
        ..
    };
    let idx, err = reserve_continuation(s, c, s.stack[base.stack_base..end], s.locals[base.locals_base..]);
    if !wtype::err_is_ok(err) { return 0, err; }
    for i in first..s.frames.len {
        var f = s.frames[i];
        f.stack_base -= base.stack_base;
        f.locals_base -= base.locals_base;
        f.labels_base -= base.labels_base;
        s.cont_frames.push(f);
    }
    for i in base.labels_base..s.labels.len {
        var l = s.labels[i];
        l.stack_height -= base.stack_base;
        s.cont_labels.push(l);
    }
    for i in base.stack_base..end { s.cont_vals.push(s.stack[i]); }
    for i in base.locals_base..s.locals.len { s.cont_vals.push(s.locals[i]); }
    for i in payload { s.stack[base.stack_base + i] = s.stack[end + i]; }
    s.stack.resize(base.stack_base + payload, wtype::Value {});
    s.locals.resize(base.locals_base, wtype::Value {});
    s.labels.resize(base.labels_base, LabelFrame {});
    s.frames.resize(first, CallFrame {});
    return idx, wtype::err_ok();
}

fn capture_unhandled(eng: Engine&, s: Store&, first: i64, payload: i64, tag: TagInst, switching: bool, caps: CaptureCaps) -> u32, wtype::Error {
    let outer = s.funcs[s.frames[first].func_addr];
    let ret = eng_subtype(eng, outer.mod_id, outer.type_idx);
    let params = tag_signature(eng, tag);
    let n = if switching { 0 } else { params.len2 };
    let args = if tag.mod_id < 0 {
        s.host_val_types[params.start2..params.start2 + n]
    } else {
        eng.pool.val_types[params.start2..params.start2 + n]
    };
    let id, err = intern_suspension(eng, tag.mod_id, args, outer.mod_id, eng.pool.val_types[ret.start2..ret.start2 + ret.len2]);
    if !wtype::err_is_ok(err) { return 0, err; }
    let idx, e = capture_segment(eng,s,first,payload,outer.mod_id,0,caps,n+ret.len2);
    if !wtype::err_is_ok(e) { return 0, e; }
    s.conts[idx].synthetic = true;
    s.conts[idx].param_owner = tag.mod_id;
    s.conts[idx].param_start = params.start2;
    s.conts[idx].param_len = n;
    s.conts[idx].canonical = id;
    return idx, e;
}

// Host callbacks consume their arguments on the Store stack. Validate both
// boundaries, including calls through guest code and resumed continuations.
fn value_matches(eng: const Engine&, s: const Store&, mod_id: i64, v: wtype::Value, ty: wtype::ValType, source_mod: i64 = -1) -> bool {
    return validate_value(s,v).kind == wtype::ErrorKind.None && validated_value_matches(eng,s,mod_id,v,ty,source_mod);
}

fn validated_value_matches(eng: const Engine&, s: const Store&, mod_id: i64, v: wtype::Value, ty: wtype::ValType, source_mod: i64 = -1) -> bool {
    if v.kind != ty.kind { return false; }
    if v.kind != wtype::ValKind.Ref { return true; }
    let r = v.ref_val;
    if r.kind == wtype::RefKind.Null {
        // Guest throws carry type indices from the throwing module. For a
        // host-created exception the tag owner supplies both type spaces.
        let owner = if source_mod < 0 { mod_id } else { source_mod };
        return null_matches(eng, owner, r.heap, mod_id, ty.ref_type);
    }
    return ref_matches_heap_runtime(eng, s, mod_id, r, ty.ref_type.nullable, ty.ref_type.heap);
}

fn check_host_values(eng: const Engine&, s: const Store&, mod_id: i64, base: i64, start: i64, len: i64, direct_result: bool = false) -> wtype::Error {
    if base < 0 || base > s.stack.len { return wtype::err_new(wtype::ErrorKind.Host, "function value count mismatch"); }
    return check_host_slice(eng,s,mod_id,s.stack[base..],start,len,direct_result);
}

fn check_host_slice(eng: const Engine&, s: const Store&, mod_id: i64, values: const wtype::Value[:],
    start: i64, len: i64, direct_result: bool) -> wtype::Error {
    // Direct host results validate all handles first. Guest calls check
    // the arity first and validate each handle with its parameter type.
    if direct_result {
        let valid = validate_values(s,values);
        if !wtype::err_is_ok(valid) { return valid; }
    }
    if values.len != len { return wtype::err_new(wtype::ErrorKind.Host, "function value count mismatch"); }
    for i in len {
        let v = values[i];
        if !direct_result && v.kind == wtype::ValKind.Ref {
            let valid = validate_reference(s,v.ref_val);
            if !wtype::err_is_ok(valid) { return valid; }
        }
        if !validated_value_matches(eng, s, mod_id, v, s.host_val_types[start + i]) {
            return wtype::err_new(wtype::ErrorKind.Host, "function value type mismatch");
        }
    }
    return wtype::err_ok();
}

// Adapt callbacks that already put their results on the operand stack.
fn stack_result(err: wtype::Error) -> RunOutcome {
    RunOutcome { kind: if wtype::err_is_ok(err) { OutcomeKind.Returned } else { OutcomeKind.Error },
        results_start: -1, err: err, .. }
}

fn host_error(message: const u8[:]) -> RunOutcome {
    stack_result(wtype::err_new(wtype::ErrorKind.Host, message))
}

fn signature_value(eng: const Engine&, s: const Store&, owner: i64, pos: i64) -> wtype::ValType {
    if owner < 0 { return s.host_val_types[pos]; }
    return eng.pool.val_types[pos];
}

fn same_value_type(eng: const Engine&, a: wtype::ValType, ma: i64, b: wtype::ValType, mb: i64) -> bool {
    if a.kind != b.kind { return false; }
    if a.kind != wtype::ValKind.Ref { return true; }
    let h = a.ref_type.heap;
    if a.ref_type.nullable != b.ref_type.nullable || h.kind != b.ref_type.heap.kind { return false; }
    if h.kind == wtype::HeapKind.Defined || h.kind == wtype::HeapKind.ExactDefined {
        return ma >= 0 && mb >= 0 && canonical_id(eng, ma, h.idx) == canonical_id(eng, mb, b.ref_type.heap.idx);
    }
    return a.ref_type == b.ref_type;
}

// Continuation signatures must agree exactly, even when the function
// and tag use different module-local numbers for the same concrete type.
fn suspension_matches(eng: const Engine&, s: const Store&, c: ContRec, tg: TagInst, fi: FuncInst) -> bool {
    let tag = tag_signature(eng, tg);
    var param_owner = c.mod_id;
    var ft = wtype::SubTypeRec {};
    if c.synthetic {
        ft = eng_subtype(eng, c.mod_id, s.funcs[c.func_addr].type_idx);
        param_owner = c.param_owner;
        ft.start1 = c.param_start;
        ft.len1 = c.param_len;
    } else {
        ft = eng_subtype(eng, c.mod_id, eng_subtype(eng, c.mod_id, c.type_idx).cont_func);
    }
    if ft.len1 != tag.len2 || ft.len2 != fi.host_results_len { return false; }
    for i in ft.len1 {
        let a = signature_value(eng, s, param_owner, ft.start1 + i);
        let b = signature_value(eng, s, tg.mod_id, tag.start2 + i);
        if !same_value_type(eng, a, param_owner, b, tg.mod_id) { return false; }
    }
    for i in ft.len2 {
        let a = eng.pool.val_types[ft.start2 + i];
        let b = s.host_val_types[fi.host_results_start + i];
        if !same_value_type(eng, a, c.mod_id, b, fi.mod_id) { return false; }
    }
    return true;
}

fn forward_suspension(eng: const Engine&, s: Store&, fi: FuncInst, out: RunOutcome) -> RunOutcome {
    if !handle_valid(s, out.tag, wtype::ExternalKind.Tag, s.tags.len) { return host_error("foreign or stale handle"); }
    if continuation_ready(s, out.continuation).kind != wtype::ErrorKind.None {
        return host_error("host suspension requires a live ready continuation");
    }
    let tg = s.tags[out.tag.addr];
    let ty = tag_signature(eng, tg);
    if out.results_len != ty.len1 || out.results_start < 0 || out.results_start > s.last_results.len - ty.len1 {
        return host_error("suspension payload count");
    }
    for i in ty.len1 {
        let expected = signature_value(eng, s, tg.mod_id, ty.start1 + i);
        let v = s.last_results[out.results_start + i];
        let valid = validate_value(s,v);
        if !wtype::err_is_ok(valid) { return stack_result(valid); }
        if !validated_value_matches(eng, s, tg.mod_id, v, expected) {
            return host_error("suspension payload type");
        }
    }
    if !suspension_matches(eng, s, s.conts[out.continuation.idx], tg, fi) {
        return host_error("suspension continuation signature");
    }
    for i in ty.len1 { publish_value(s, s.last_results[out.results_start + i]); }
    publish_value(s, wtype::val_ref(out.continuation));
    return out;
}

// A host can handle a guest trap, invoke more guests and then forward
// the earlier error. Preserve each inner trace until its callback returns.
var next_trace_token: u64 = 1;

fn save_callback_trace(s: Store&, err: wtype::Error&) {
    err.trace_token = next_trace_token;
    next_trace_token += 1;
    for frame in s.trap_funcs {
        var saved = frame;
        saved.token = err.trace_token;
        s.callback_traps.push(saved);
    }
}

fn finish_callback_trace(s: Store&, base: i64, out: const RunOutcome&) {
    if s.trap_funcs.len == 0 && s.callback_traps.len == base { return; }
    s.trap_funcs.clear();
    if out.kind == OutcomeKind.Error && out.err.kind == wtype::ErrorKind.Trap && out.err.trace_token != 0 {
        for j in base..s.callback_traps.len {
            if s.callback_traps[j].token == out.err.trace_token {
                s.trap_funcs.push(s.callback_traps[j]);
            }
        }
    }
    s.callback_traps.resize(base,TrapFrame {});
}

enum HostYieldKind {
    None,
    Call,
    Interrupt,
    ContCall,
    ContThrow,
    FastInterrupt,
}

struct HostYield {
    kind: HostYieldKind = HostYieldKind.None,
    fi: FuncInst = FuncInst {},
    base: i64 = 0,
    allow_suspend: bool = false,
    check_pause: bool = false,
    exn: u32 = 0,
    tail: LoweredOp = LoweredOp {},
    caps: CaptureCaps = CaptureCaps {},
    quantum: i64 = 0,
    remaining: i64 = 0,
    fast_fi_idx: i64 = 0,
    fast_inst_id: i64 = 0,
    fast_bi: i64 = 0,
    fast_ip: i64 = 0,
    fast_fp: i64 = 0,
    fast_csp: i64 = 0,
    fast_wide: bool = false,
    fast_orig_ip: i64 = 0,
    fast_end_ip: i64 = 0,
    fast_mod_id: i64 = 0,
    fast_op: u16 = 0,
}

fn call_host_begin(eng: const Engine&, s: Store&, fi: FuncInst, base: i64, allow_suspend: bool) -> i64, i64, wtype::Error {
    let inputs = check_host_values(eng, s, fi.mod_id, base, fi.host_params_start, fi.host_params_len);
    if !wtype::err_is_ok(inputs) { return 0, 0, inputs; }
    let saved = s.active_roots.len;
    // Direct host invocations (including resumed host functions) retain
    // every argument for reentrant rollback. Calls from guest frames
    // retain only references, as for the other live operands and locals.
    for j in base..s.stack.len {
        if allow_suspend || s.stack[j].kind == wtype::ValKind.Ref { s.active_roots.push(s.stack[j]); }
    }
    let counters = s.perf;
    if counters {
        // Direct invocations retain all arguments. A guest call also
        // exposes references in the caller's operands and live locals.
        var roots = s.active_roots.len > saved;
        if !roots && !allow_suspend {
            for v in s.stack[..base] { if v.kind == wtype::ValKind.Ref { roots = true; break; } }
            for v in s.locals { if v.kind == wtype::ValKind.Ref { roots = true; break; } }
        }
        if roots { counter_add(counters.root_snapshot_allocations,1); }
    }
    s.active_root_groups += 1;
    let trace_base = s.callback_traps.len;
    return saved, trace_base, wtype::err_ok();
}

fn call_host_end(eng: const Engine&, s: Store&, fi: FuncInst, base: i64, allow_suspend: bool,
                 saved: i64, trace_base: i64, out: RunOutcome) -> RunOutcome {
    finish_callback_trace(s,trace_base,out);
    s.active_root_groups -= 1;
    s.active_roots.resize(saved, wtype::Value {});
    if out.kind == OutcomeKind.Returned && out.results_start == -1 {
        return stack_result(check_host_values(eng, s, fi.mod_id, base, fi.host_results_start, fi.host_results_len, allow_suspend));
    }
    s.stack.resize(base, wtype::Value {});
    if out.kind == OutcomeKind.Suspended {
        if !allow_suspend { return host_error("host suspension cannot cross an active guest call"); }
        return forward_suspension(eng, s, fi, out);
    }
    if out.kind == OutcomeKind.Exception {
        if !exception_valid(s, out.exception) { return host_error("foreign or stale handle"); }
        return out;
    }
    if out.kind == OutcomeKind.Error && !wtype::err_is_ok(out.err) { return out; }
    if out.kind != OutcomeKind.Returned || out.results_start < 0 || out.results_len < 0
        || out.results_start > s.last_results.len - out.results_len {
        return host_error("invalid host outcome");
    }
    let results = s.last_results[out.results_start..out.results_start + out.results_len];
    let valid = check_host_slice(eng,s,fi.mod_id,results,fi.host_results_start,fi.host_results_len,allow_suspend);
    if wtype::err_is_ok(valid) { s.stack.append(results); }
    return stack_result(valid);
}

fn call_host<H>(eng: const Engine&, s: Store&, fi: FuncInst, base: i64, allow_suspend: bool) -> RunOutcome {
    let saved, trace_base, err = call_host_begin(eng, s, fi, base, allow_suspend);
    if !wtype::err_is_ok(err) { return stack_result(err); }
    let out = H(fi.host_kind, fi.host_id);
    return call_host_end(eng, s, fi, base, allow_suspend, saved, trace_base, out);
}

fn publish_exception(s: Store&, idx: u32) -> RunOutcome {
    let value = exception_value(s, idx);
    publish_value(s, value);
    return RunOutcome { kind: OutcomeKind.Exception, exception: value.ref_val, .. };
}

fn install_segment_step(eng: const Engine&, s: Store&, idx: u32, ip: i64, argc: i64, throwing: bool, yield: HostYield&) -> wtype::Error {
    let c = s.conts[idx];
    if throwing && !c.suspended {
        consume_continuation(s,idx,true);
        return wtype::err_ok();
    }
    let first = s.frames.len;
    let base = s.stack.len - argc;
    let bound = if throwing { 0 } else { c.bound_len };
    let gap = c.saved_stack_len + bound;
    let needed = if c.suspended { c.saved_frames_len } else { 1 };
    if needed > s.limits.max_call_depth - first {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit, "continuation frame budget");
    }
    // Rust reserves call frames before taking the one-shot body. Failures
    // while restoring live locals or labels cannot give the body back.
    // Check operand height at the next instruction, after fuel and unwind.
    consume_continuation(s,idx);
    if c.saved_locals_len > local_slot_limit(s.limits) - s.locals.len {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit, "active local slots limit");
    }
    if c.saved_labels_len - c.saved_frames_len > remaining_labels(s) {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit, "active control labels limit");
    }
    // Insert the captured stack and bound arguments just below the supplied arguments.
    if gap > 0 {
        s.stack.resize(s.stack.len + gap, wtype::Value {});
        var i = argc;
        while i > 0 {
            i -= 1;
            s.stack[base + gap + i] = s.stack[base + i];
        }
        for j in c.saved_stack_len { s.stack[base + j] = s.cont_vals[c.saved_stack_start + j]; }
        for j in bound { s.stack[base + c.saved_stack_len + j] = s.cont_vals[c.bound_start + j]; }
    }
    if !c.suspended {
        let fi = s.funcs[c.func_addr];
        if fi.is_host {
            yield.kind = HostYieldKind.ContCall;
            yield.fi = fi;
            yield.base = base;
            yield.allow_suspend = true;
            return wtype::err_ok();
        }
        let e = push_guest_frame(eng, s, c.func_addr, base);
        if !wtype::err_is_ok(e) { return e; }
    } else {
        for j in c.saved_frames_len {
            var f = s.cont_frames[c.saved_frames_start + j];
            f.stack_base += base;
            f.locals_base += s.locals.len;
            f.labels_base += s.labels.len;
            s.frames.push(f);
        }
        for j in c.saved_labels_len {
            var l = s.cont_labels[c.saved_labels_start + j];
            l.stack_height += base;
            s.labels.push(l);
        }
        for j in c.saved_locals_len { s.locals.push(s.cont_vals[c.saved_locals_start + j]); }
        if c.fuel_active && (!s.fuel_active || s.fuel_remaining > c.fuel_remaining) {
            s.fuel_active = true;
            s.fuel_remaining = c.fuel_remaining;
        }
    }
    if ip >= 0 { set_prompt(s, first, idx, ip); }
    return wtype::err_ok();
}

fn install_segment<H>(eng: const Engine&, s: Store&, idx: u32, ip: i64, argc: i64, throwing: bool, event: RunOutcome&) -> wtype::Error {
    var yield = HostYield {};
    let err = install_segment_step(eng, s, idx, ip, argc, throwing, yield);
    if !wtype::err_is_ok(err) { return err; }
    if yield.kind == HostYieldKind.ContCall {
        event = call_host(eng, s, yield.fi, yield.base, true) { k, id => H(k, id) };
        return event.err;
    }
    return wtype::err_ok();
}

// ---- Main execution loop ----

fn invoke_func_with_host<H>(eng: Engine&, s: Store&, func_addr: u32, args: const wtype::Value[:]) -> RunOutcome {
    invoke_func_with_outcome(eng, s, func_addr, args) { k, id => stack_result(H(k, id)) }
}

fn invoke_func_with_outcome<H>(
    eng: Engine&,
    s: Store&,
    func_addr: u32,
    args: const wtype::Value[:],
) -> RunOutcome {
    return with_invocation_fuel(s) { invoke_inner(eng,s,func_addr,args,H) };
}

fn with_invocation_fuel<Run>(s: Store&) -> RunOutcome {
    // Each embedding invocation gets a fresh allowance. A reentrant
    // callback must leave the caller's remaining fuel untouched. Parked
    // workers resume directly in run_active_frames with their saved fuel.
    let nested = s.frames.len != 0;
    let active = s.fuel_active;
    let remaining = s.fuel_remaining;
    s.fuel_active = s.limits.has_fuel;
    s.fuel_remaining = s.limits.fuel;
    var out = Run();
    if s.active_root_groups != 0 && out.err.kind == wtype::ErrorKind.Trap && s.trap_funcs.len > 0 {
        save_callback_trace(s,out.err);
    }
    if nested {
        s.fuel_active = active;
        s.fuel_remaining = remaining;
    }
    return out;
}

fn invocation_check(eng: const Engine&, s: Store&, func_addr: u32) -> RunOutcome {
    s.trap_funcs.clear();
    if store_is_cancelled(s) {
        return RunOutcome { kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.ResourceLimit, "execution cancelled"), .. };
    }
    if s.engine_id != eng.engine_id || func_addr >= s.funcs.len {
        return RunOutcome { kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.Host, "invalid function handle"), .. };
    }
    return RunOutcome {};
}

// Both normal invocation and typed direct host calls enter here with
// arguments on the operand stack and a fresh invocation fuel allowance.
fn invoke_host_finish(s: Store&, start_stack: i64, out: RunOutcome) -> RunOutcome {
    if out.kind != OutcomeKind.Returned {
        s.stack.resize(start_stack, wtype::Value {});
        if out.kind == OutcomeKind.Exception { return publish_exception(s, out.exception.idx); }
        return out;
    }
    let rstart = s.last_results.len;
    let rlen = s.stack.len - start_stack;
    for i in 0..rlen { publish_value(s, s.stack[start_stack + i]); s.last_results.push(s.stack[start_stack + i]); }
    s.stack.resize(start_stack, wtype::Value {});
    return RunOutcome { kind: OutcomeKind.Returned, results_start: rstart, results_len: rlen, .. };
}

fn invoke_host_body<H>(eng: const Engine&, s: Store&, fi0: FuncInst, start_stack: i64) -> RunOutcome {
    let out = call_host(eng, s, fi0, start_stack, true) { k, id => H(k, id) };
    return invoke_host_finish(s, start_stack, out);
}

// Rebuild ordinary Wasm frames only on a deferred edge. Lowering permits
// no block parameters or values below these call arguments. Every active
// label therefore has the same stack height. Resume at the instruction
// after each call, including any local.set folded into the register op.
fn grow_frame_cap(current: i64, from: i64, to: i64) -> i64 {
    var cap = current;
    for n in from+1..to+1 {
        if n > cap { cap = retained_capacity(cap, n); }
    }
    return cap;
}

fn restore_callers(eng: Engine&, s: Store&, inst: i64, cursor: FastCursor, base: i64) -> wtype::Error {
    let depth = cursor.csp;
    let pending = eng.fast_code[cursor.ip];
    let pending_op = (pending & 255) as! u8;
    let is_slow = pending_op == FOP_CALL_SLOW;
    let retry = pending_op == FOP_CALL_INDIRECT || is_slow;
    let mod_id = s.instances[inst].mod_id;
    let me = eng.modules[mod_id];
    s.stack.resize(base,wtype::Value {});
    for d in 0..depth+(if retry { 1 } else { 0 }) {
        let ret = if d == depth { cursor.ip+1 } else { s.fast_ret_ip[d] };
        let word = eng.fast_code[ret-1];
        var site: i64 = 0;
        if (word & 255) == FOP_CALL_INDIRECT { site = (word >> 44) as i64; }
        else {
            let saved = eng.fast_calls.get(ret as u64);
            assert(saved);
            site = saved;
        }
        let bi = fast_body_at(eng,ret-1);
        let addr = store_inst_func(s,inst,(bi-me.bodies_start+me.imported_funcs) as u32);
        let fp = if d == depth { cursor.fp } else { s.fast_ret_fp[d] };
        let st = eng_subtype(eng,mod_id,s.funcs[addr].type_idx);
        for i in st.len1 {
            var v = wtype::val_default(eng.pool.val_types[st.start1+i]);
            v.lo = s.fast_regs[fp+i];
            if v.kind == wtype::ValKind.V128 { v.hi = s.fast_regs[fp+i+VHI]; }
            s.stack.push(v);
        }
        let err = push_guest_frame(eng,s,addr,base);
        if !wtype::err_is_ok(err) { return err; }
        let fi = s.frames.len-1;
        let locals = s.frames[fi].locals_base;
        for i in st.len1..s.frames[fi].locals_count {
            s.locals[locals+i].lo = s.fast_regs[fp+i];
            if s.locals[locals+i].kind == wtype::ValKind.V128 {
                s.locals[locals+i].hi = s.fast_regs[fp+i+VHI];
            }
        }
        s.frames[fi].ip = site+1;
        if d < depth || is_slow { s.frames[fi].fast_return = ret; }
        ensure_controls(eng,bi);
        var ip = s.frames[fi].entry_ip;
        while ip < site {
            let ins = eng.pool.insns[ip];
            if ins.opcode >= 0x02 && ins.opcode <= 0x04 {
                let end = control_end(eng,bi,ip);
                if end < site { ip = end+1; continue; }
                let pn,rn = block_param_result_counts(eng,mod_id,ins);
                let is_loop = ins.opcode == 0x03;
                s.labels.push(LabelFrame { opcode: ins.opcode, stack_height: base,
                    arity: if is_loop { pn } else { rn }, target_ip: if is_loop { ip } else { end }, open_ip: ip });
                s.frames[fi].label_capacity = retained_capacity(s.frames[fi].label_capacity,s.labels.len-s.frames[fi].labels_base);
            }
            ip += 1;
        }
    }

    if is_slow {
        let func_idx = (pending >> 44) as u32;
        let addr = store_inst_func(s,inst,func_idx);
        let fi_callee = s.funcs[addr];
        let st = eng_subtype(eng,fi_callee.mod_id,fi_callee.type_idx);
        let arg = cursor.fp+(((pending >> 20) & 4095) as i64);
        for i in st.len1 {
            var v = wtype::val_default(eng.pool.val_types[st.start1+i]);
            v.lo = s.fast_regs[arg+i];
            if v.kind == wtype::ValKind.V128 { v.hi = s.fast_regs[arg+i+VHI]; }
            s.stack.push(v);
        }
        return push_guest_frame(eng,s,addr,base);
    }

    // A table target can change between calls. Recreate just the pending
    // instruction's operands and let normal dispatch perform the full call.
    if retry {
        let ip = (pending >> 44) as i64;
        s.frames[s.frames.len-1].ip = ip;
        let ins = eng.pool.insns[ip];
        let st = eng_subtype(eng,mod_id,ins.a);
        let arg = cursor.fp+(((pending >> 20) & 4095) as i64);
        for i in st.len1 {
            var v = wtype::val_default(eng.pool.val_types[st.start1+i]);
            v.lo = s.fast_regs[arg+i];
            if v.kind == wtype::ValKind.V128 { v.hi = s.fast_regs[arg+i+VHI]; }
            s.stack.push(v);
        }
        let selector = s.fast_regs[cursor.fp+(((pending >> 32) & 4095) as i64)];
        let table = store_inst_table(s,inst,ins.b);
        s.stack.push(if s.tables[table].ty.index_type == wtype::IndexType.I64 {
            wtype::val_u64(selector)
        } else { wtype::val_u32(selector as! u32) });
        return wtype::err_ok();
    }

    // Only the guarded leaf can restart. It has not made visible writes
    // and its original arguments still live in its caller's registers.
    let ret = s.fast_ret_ip[depth-1];
    let word = eng.fast_code[ret-1];
    let arg = s.fast_ret_fp[depth-1]+(((word >> 20) & 4095) as i64);
    let callee = fast_body_at(eng,cursor.ip);
    let addr = store_inst_func(s,inst,(callee-me.bodies_start+me.imported_funcs) as u32);
    let st = eng_subtype(eng,mod_id,s.funcs[addr].type_idx);
    for i in st.len1 {
        var v = wtype::val_default(eng.pool.val_types[st.start1+i]);
        v.lo = s.fast_regs[arg+i];
        if v.kind == wtype::ValKind.V128 { v.hi = s.fast_regs[arg+i+VHI]; }
        s.stack.push(v);
    }
    return push_guest_frame(eng,s,addr,base);
}

fn fast_guest(eng: Engine&, s: Store&, inst: i64, entry: FastEntry, base: i64) -> RunOutcome,bool {
    var cursor = FastCursor { ip: entry.ip, .. };
    let out,handled = fast_slice(eng,s,inst,entry.bi,cursor,entry.wide);
    if handled || (cursor.csp == 0 && (eng.fast_code[cursor.ip] & 255) == FOP_DEFER_CALL) { return out,handled; }
    let frames = s.frames.len;
    let labels = s.labels.len;
    let locals = s.locals.len;
    let err = restore_callers(eng,s,inst,cursor,base);
    if !wtype::err_is_ok(err) {
        s.frames.resize(frames,CallFrame {});
        s.labels.resize(labels,LabelFrame {});
        s.locals.resize(locals,wtype::Value {});
        s.stack.resize(base,wtype::Value {});
        return stack_result(err),true;
    }
    return RunOutcome {},false;
}

fn invoke_prepare(eng: Engine&, s: Store&, func_addr: u32, args: const wtype::Value[:],
                  start_stack: i64, start_frames: i64, fast_entry: FastEntry&, fast_cursor: FastCursor&) -> i32, RunOutcome {
    let status = invocation_check(eng,s,func_addr);
    if status.kind == OutcomeKind.Error { return 0, status; }
    let valid = validate_values(s,args);
    if !wtype::err_is_ok(valid) { return 0, stack_result(valid); }
    let fi0 = s.funcs[func_addr];
    if !fi0.is_host {
        let st0 = eng_subtype(eng, fi0.mod_id, fi0.type_idx);
        if args.len != st0.len1 {
            return 0, RunOutcome { kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.Host, "argument type mismatch"), .. };
        }
        for i in 0..args.len {
            if !validated_value_matches(eng, s, fi0.mod_id, args[i], eng.pool.val_types[st0.start1 + i]) {
                return 0, RunOutcome { kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.Host, "argument type mismatch"), .. };
            }
        }
        // Decide once for the whole call graph before changing guest state.
        // A trap from register execution is final and must never be replayed.
        let counters = s.perf;
        if counters && args.len > 0 { counter_add(counters.argument_allocations,1); }
        if !s.cursor_request.pending && s.perf == null &&
            eng.fast_fns[eng.modules[fi0.mod_id].bodies_start + fi0.local_idx].register_candidate {
            let entry = fast_prepare_invoke(eng,s,fi0,args,-1);
            if entry.ip >= 0 {
                if eng.fast_fns[entry.bi].may_defer {
                    let outcome,handled = fast_guest(eng,s,fi0.inst_id,entry,start_stack);
                    if handled { return 0, outcome; }
                    if s.frames.len > start_frames {
                        s.frames[start_frames].paused_caps.frames = grow_frame_cap(1,0,s.frames.len-start_frames);
                    }
                } else {
                    fast_entry = entry;
                    fast_cursor = FastCursor { ip: entry.ip, .. };
                    return 1, RunOutcome {};
                }
            }
        }
    }
    if s.frames.len == start_frames {
        for a in args { s.stack.push(a); }
        if fi0.is_host { return 2, RunOutcome {}; }
        let epush = push_guest_frame(eng, s, func_addr, start_stack);
        if !wtype::err_is_ok(epush) {
            s.stack.resize(start_stack, wtype::Value {});
            return 0, RunOutcome { kind: OutcomeKind.Error, err: epush, .. };
        }
    }
    return 3, RunOutcome {};
}

fn invoke_fallback_push(eng: Engine&, s: Store&, func_addr: u32, args: const wtype::Value[:], start_stack: i64, start_frames: i64) -> wtype::Error {
    if s.frames.len != start_frames { return wtype::err_ok(); }
    for a in args { s.stack.push(a); }
    let epush = push_guest_frame(eng, s, func_addr, start_stack);
    if !wtype::err_is_ok(epush) { s.stack.resize(start_stack, wtype::Value {}); }
    return epush;
}

fn invoke_inner<H>(eng: Engine&, s: Store&, func_addr: u32, args: const wtype::Value[:]) -> RunOutcome {
    let start_stack = s.stack.len;
    let start_frames = s.frames.len;
    let start_locals = s.locals.len;
    let start_labels = s.labels.len;

    var entry = FastEntry {};
    var cursor = FastCursor { ip: 0, .. };
    let mode, out = invoke_prepare(eng, s, func_addr, args, start_stack, start_frames, entry, cursor);
    if mode == 0 { return out; }
    if mode == 1 {
        let fi0 = s.funcs[func_addr];
        loop {
            let fo, handled = fast_step_until_interrupt(eng, s, fi0.inst_id, entry.bi, cursor, entry.wide);
            if fo.kind == OutcomeKind.Paused {
                let signal = H(HOST_INTERRUPT, 0 as u32);
                if signal.kind != OutcomeKind.Returned { return signal; }
                continue;
            }
            if handled { return fo; }
            break;
        }
        let epush = invoke_fallback_push(eng, s, func_addr, args, start_stack, start_frames);
        if !wtype::err_is_ok(epush) { return RunOutcome { kind: OutcomeKind.Error, err: epush, .. }; }
    } else if mode == 2 {
        return invoke_host_body(eng, s, s.funcs[func_addr], start_stack, H);
    }

    return run_active_frames(eng, s, start_stack, start_frames, start_locals, start_labels) { k, id => H(k, id) };
}

fn pause_invocation(s: Store&, first: i64, caps: CaptureCaps) -> RunOutcome {
    if s.frames.len > first { s.frames[first].paused_caps = caps; }
    return RunOutcome { kind: OutcomeKind.Paused, .. };
}

// The SIMD handlers never call a host. Share one implementation across
// all callback specializations of the interpreter.
fn exec_simd(s: Store&, inst_id: i64, ins: wdec::Instruction) -> wtype::Error {
    let op = ins.opcode;
    let counters = s.perf;
    var step_err = wtype::err_ok();
    // SIMD & Relaxed SIMD
    let is_relaxed = op >= 0xFA00 && op <= 0xFAFF;
    let sub = op & 0xFF;
    if !is_relaxed && (sub <= 10 || sub == 92 || sub == 93) {
        let mem_addr = store_inst_mem(s, inst_id, ins.b);
        let is64 = s.mems[mem_addr].ty.index_type == wtype::IndexType.I64;
        let bv = s.stack.pop();
        let base: u64 = if is64 { wtype::val_as_u64(bv) } else { wtype::val_as_u32(bv) };
        let ea, ok = mem_effective_addr(base, ins.u64_val, is64);
        if !ok {
            step_err = wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "address overflow");
        } else if sub == 0 {
            let lo, e1 = mem_load_u64(s, mem_addr, ea);
            let hi, e2 = mem_load_u64(s, mem_addr, ea + 8);
            if !wtype::err_is_ok(e1) { step_err = e1; }
            else if !wtype::err_is_ok(e2) { step_err = e2; }
            else { s.stack.push(wtype::val_v128(lo, hi)); }
        } else if sub >= 1 && sub <= 6 {
            let raw, e = mem_load_u64(s, mem_addr, ea);
            step_err = e;
            if wtype::err_is_ok(e) {
                var rlo: u64 = 0;
                var rhi: u64 = 0;
                if sub == 1 || sub == 2 {
                    for k in 8 {
                        let b = ((raw >> (k * 8)) & 0xFF) as! u8;
                        let v: u16 = if sub == 1 { ((b as! i8) as i16) as! u16 } else { b };
                        v128_set_u16(rlo, rhi, k, v);
                    }
                } else if sub == 3 || sub == 4 {
                    for k in 4 {
                        let h = ((raw >> (k * 16)) & 0xFFFF) as! u16;
                        let v: u32 = if sub == 3 { ((h as! i16) as i32) as! u32 } else { h };
                        v128_set_u32(rlo, rhi, k, v);
                    }
                } else {
                    for k in 2 {
                        let w = ((raw >> (k * 32)) & 0xFFFFFFFF) as! u32;
                        let v: u64 = if sub == 5 { ((w as! i32) as i64) as! u64 } else { w };
                        v128_set_u64(rlo, rhi, k, v);
                    }
                }
                s.stack.push(wtype::val_v128(rlo, rhi));
            }
        } else if sub >= 7 && sub <= 10 {
            // load*_splat
            var rlo: u64 = 0;
            var rhi: u64 = 0;
            if sub == 7 {
                let v, e = mem_load_u8(s, mem_addr, ea); step_err = e;
                if wtype::err_is_ok(e) { for k in 16 { v128_set_u8(rlo, rhi, k, v); } s.stack.push(wtype::val_v128(rlo, rhi)); }
            } else if sub == 8 {
                let v, e = mem_load_u16(s, mem_addr, ea); step_err = e;
                if wtype::err_is_ok(e) { for k in 8 { v128_set_u16(rlo, rhi, k, v); } s.stack.push(wtype::val_v128(rlo, rhi)); }
            } else if sub == 9 {
                let v, e = mem_load_u32(s, mem_addr, ea); step_err = e;
                if wtype::err_is_ok(e) { for k in 4 { v128_set_u32(rlo, rhi, k, v); } s.stack.push(wtype::val_v128(rlo, rhi)); }
            } else {
                let v, e = mem_load_u64(s, mem_addr, ea); step_err = e;
                if wtype::err_is_ok(e) { s.stack.push(wtype::val_v128(v, v)); }
            }
        } else if sub == 92 {
            let v, e = mem_load_u32(s, mem_addr, ea); step_err = e;
            if wtype::err_is_ok(e) { s.stack.push(wtype::val_v128(v, 0)); }
        } else {
            let v, e = mem_load_u64(s, mem_addr, ea); step_err = e;
            if wtype::err_is_ok(e) { s.stack.push(wtype::val_v128(v, 0)); }
        }
        if counters && wtype::err_is_ok(step_err) { counter_add(counters.read_vec_operations,1); }
    } else if !is_relaxed && sub == 11 {
        let mem_addr = store_inst_mem(s, inst_id, ins.b);
        let is64 = s.mems[mem_addr].ty.index_type == wtype::IndexType.I64;
        let v = s.stack.pop();
        let bv = s.stack.pop();
        let base: u64 = if is64 { wtype::val_as_u64(bv) } else { wtype::val_as_u32(bv) };
        let ea, ok = mem_effective_addr(base, ins.u64_val, is64);
        if !ok {
            step_err = wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "address overflow");
        } else if !mem_check_range(s, mem_addr, ea, 16) {
            step_err = wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "out of bounds");
        } else {
            let _ = mem_store_u64(s, mem_addr, ea, v.lo);
            let _ = mem_store_u64(s, mem_addr, ea + 8, v.hi);
        }
    } else if !is_relaxed && sub == 12 {
        s.stack.push(wtype::val_v128(ins.u64_val, ins.u64_val2));
    } else if !is_relaxed && sub == 13 {
        // i8x16.shuffle
        let b = s.stack.pop();
        let a = s.stack.pop();
        let rlo,rhi = vec_shuffle(a.lo,a.hi,b.lo,b.hi,ins.u64_val,ins.u64_val2);
        s.stack.push(wtype::val_v128(rlo, rhi));
    } else if !is_relaxed && sub >= 15 && sub <= 20 {
        // splats
        let v = s.stack.pop();
        var rlo: u64 = 0;
        var rhi: u64 = 0;
        if sub == 15 { for k in 16 { v128_set_u8(rlo, rhi, k, v.lo as! u8); } }
        else if sub == 16 { for k in 8 { v128_set_u16(rlo, rhi, k, v.lo as! u16); } }
        else if sub == 17 || sub == 19 { for k in 4 { v128_set_u32(rlo, rhi, k, v.lo as! u32); } }
        else { rlo = v.lo; rhi = v.lo; }
        s.stack.push(wtype::val_v128(rlo, rhi));
    } else if !is_relaxed && sub >= 21 && sub <= 34 {
        let lane: i64 = ins.a;
        if sub == 21 { let v = s.stack.pop(); s.stack.push(wtype::val_i32((v128_get_u8(v.lo, v.hi, lane) as! i8))); }
        else if sub == 22 { let v = s.stack.pop(); s.stack.push(wtype::val_u32(v128_get_u8(v.lo, v.hi, lane))); }
        else if sub == 23 { let e = s.stack.pop(); var v = s.stack.pop(); v128_set_u8(v.lo, v.hi, lane, e.lo as! u8); s.stack.push(v); }
        else if sub == 24 { let v = s.stack.pop(); s.stack.push(wtype::val_i32((v128_get_u16(v.lo, v.hi, lane) as! i16))); }
        else if sub == 25 { let v = s.stack.pop(); s.stack.push(wtype::val_u32(v128_get_u16(v.lo, v.hi, lane))); }
        else if sub == 26 { let e = s.stack.pop(); var v = s.stack.pop(); v128_set_u16(v.lo, v.hi, lane, e.lo as! u16); s.stack.push(v); }
        else if sub == 27 { let v = s.stack.pop(); s.stack.push(wtype::val_u32(v128_get_u32(v.lo, v.hi, lane))); }
        else if sub == 28 { let e = s.stack.pop(); var v = s.stack.pop(); v128_set_u32(v.lo, v.hi, lane, e.lo as! u32); s.stack.push(v); }
        else if sub == 29 { let v = s.stack.pop(); s.stack.push(wtype::val_u64(v128_get_u64(v.lo, v.hi, lane))); }
        else if sub == 30 { let e = s.stack.pop(); var v = s.stack.pop(); v128_set_u64(v.lo, v.hi, lane, e.lo); s.stack.push(v); }
        else if sub == 31 { let v = s.stack.pop(); s.stack.push(wtype::val_f32_bits(v128_get_u32(v.lo, v.hi, lane))); }
        else if sub == 32 { let e = s.stack.pop(); var v = s.stack.pop(); v128_set_u32(v.lo, v.hi, lane, e.lo as! u32); s.stack.push(v); }
        else if sub == 33 { let v = s.stack.pop(); s.stack.push(wtype::val_f64_bits(v128_get_u64(v.lo, v.hi, lane))); }
        else { let e = s.stack.pop(); var v = s.stack.pop(); v128_set_u64(v.lo, v.hi, lane, e.lo); s.stack.push(v); }
    } else if !is_relaxed && sub >= 84 && sub <= 91 {
        // load*_lane / store*_lane
        let mem_addr = store_inst_mem(s, inst_id, ins.b);
        let is64 = s.mems[mem_addr].ty.index_type == wtype::IndexType.I64;
        var vec = s.stack.pop();
        let bv = s.stack.pop();
        let base: u64 = if is64 { wtype::val_as_u64(bv) } else { wtype::val_as_u32(bv) };
        let ea, ok = mem_effective_addr(base, ins.u64_val, is64);
        let lane: i64 = ins.aux;
        if !ok { step_err = wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "address overflow"); }
        else if sub == 84 { let x, e = mem_load_u8(s, mem_addr, ea); step_err = e; if wtype::err_is_ok(e) { v128_set_u8(vec.lo, vec.hi, lane, x); s.stack.push(vec); } }
        else if sub == 85 { let x, e = mem_load_u16(s, mem_addr, ea); step_err = e; if wtype::err_is_ok(e) { v128_set_u16(vec.lo, vec.hi, lane, x); s.stack.push(vec); } }
        else if sub == 86 { let x, e = mem_load_u32(s, mem_addr, ea); step_err = e; if wtype::err_is_ok(e) { v128_set_u32(vec.lo, vec.hi, lane, x); s.stack.push(vec); } }
        else if sub == 87 { let x, e = mem_load_u64(s, mem_addr, ea); step_err = e; if wtype::err_is_ok(e) { v128_set_u64(vec.lo, vec.hi, lane, x); s.stack.push(vec); } }
        else if sub == 88 { step_err = mem_store_u8(s, mem_addr, ea, v128_get_u8(vec.lo, vec.hi, lane)); }
        else if sub == 89 { step_err = mem_store_u16(s, mem_addr, ea, v128_get_u16(vec.lo, vec.hi, lane)); }
        else if sub == 90 { step_err = mem_store_u32(s, mem_addr, ea, v128_get_u32(vec.lo, vec.hi, lane)); }
        else { step_err = mem_store_u64(s, mem_addr, ea, v128_get_u64(vec.lo, vec.hi, lane)); }
        if counters && sub <= 87 && wtype::err_is_ok(step_err) { counter_add(counters.read_vec_operations,1); }
    } else if wdec::simd_ternary(op) {
        let c = s.stack.pop();
        let b = s.stack.pop();
        let a = s.stack.pop();
        let rlo, rhi = eval_simd_ternary(op, a.lo, a.hi, b.lo, b.hi, c.lo, c.hi);
        s.stack.push(wtype::val_v128(rlo, rhi));
    } else if !is_relaxed && vec_reduction(sub) {
        let a = s.stack.pop();
        s.stack.push(wtype::val_u32(eval_simd_to_i32(op, a.lo, a.hi)));
    } else if !is_relaxed && vec_shift(sub) {
        let sh = wtype::val_as_u32(s.stack.pop());
        let a = s.stack.pop();
        let rlo, rhi = eval_simd_shift(op, a.lo, a.hi, sh);
        s.stack.push(wtype::val_v128(rlo, rhi));
    } else if wdec::simd_unary(op) {
        let a = s.stack.pop();
        let rlo, rhi = eval_simd_unary(op, a.lo, a.hi);
        s.stack.push(wtype::val_v128(rlo, rhi));
    } else {
        let b = s.stack.pop();
        let a = s.stack.pop();
        let rlo, rhi = eval_simd_binary(op, a.lo, a.hi, b.lo, b.hi);
        s.stack.push(wtype::val_v128(rlo, rhi));
    }
    return step_err;
}

fn enter_if(s: Store&, fi: i64, ip: i64, params: i64, results: i64, other: i64, end: i64) {
    s.frames[fi].label_capacity = retained_capacity(s.frames[fi].label_capacity,s.labels.len-s.frames[fi].labels_base);
    let cond = wtype::val_as_u32(s.stack.pop());
    s.labels.push(LabelFrame {
        opcode: 0x04,
        stack_height: s.stack.len-params,
        arity: results,
        target_ip: end,
        open_ip: ip,
    });
    // The matching end is charged even when the false arm is empty.
    if cond == 0 { s.frames[fi].ip = if other >= 0 { other+1 } else { end }; }
}

fn finish_group(s: Store&, fi: i64, group: LoweredOp) {
    let ip = s.frames[fi].ip;
    s.frames[fi].ip += 1;
    if s.fuel_active { s.fuel_remaining -= 1; }
    if group.form == L_INT_IF {
        let base = s.frames[fi].entry_ip;
        let other = if group.b == 0xffffffff { -1 } else { base+group.b };
        enter_if(s,fi,ip,group.c & 0xffff,group.c >> 16,other,base+group.a);
    } else if group.form == L_INT_BR_IF {
        if wtype::val_as_u32(s.stack.pop()) != 0 { do_branch(s,fi,group.a); }
    } else {
        s.locals[s.frames[fi].locals_base+group.c] = s.stack.pop();
    }
}

fn exec_memory(s: Store&, inst_id: i64, ins: wdec::Instruction) -> wtype::Error {
    let op = ins.opcode;
    let counters = s.perf;
    var step_err = wtype::err_ok();
    if op <= 0x35 {
        // Memory loads
        let mem_addr = store_inst_mem(s, inst_id, ins.b);
        let is64 = s.mems[mem_addr].ty.index_type == wtype::IndexType.I64;
        let base_v = s.stack.pop();
        let base: u64 = if is64 { wtype::val_as_u64(base_v) } else { wtype::val_as_u32(base_v) };
        let ea, ok = mem_effective_addr(base, ins.u64_val, is64);
        if !ok {
            step_err = wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "address overflow");
        } else { step_err = scalar_load(s,mem_addr,ea,op); }
        // The Decoded API records ReadVec even for a fixed scalar
        // load, after the memory bounds check succeeds.
        if counters && wtype::err_is_ok(step_err) { counter_add(counters.read_vec_operations,1); }
    } else {
        // Memory stores
        let mem_addr = store_inst_mem(s, inst_id, ins.b);
        let is64 = s.mems[mem_addr].ty.index_type == wtype::IndexType.I64;
        let val = s.stack.pop();
        let base_v = s.stack.pop();
        let base: u64 = if is64 { wtype::val_as_u64(base_v) } else { wtype::val_as_u32(base_v) };
        let ea, ok = mem_effective_addr(base, ins.u64_val, is64);
        if !ok {
            step_err = wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "address overflow");
        } else { step_err = scalar_store(s,mem_addr,ea,op,val); }
    }
    return step_err;
}

fn exec_compare(s: Store&, op: u16) {
    if op <= 0x4F {
        // i32 comparisons
        if op == 0x45 {
            let a = wtype::val_as_u32(s.stack.pop());
            s.stack.push(wtype::val_u32(if a == 0 { 1 } else { 0 }));
        } else {
            let b = wtype::val_as_u32(s.stack.pop());
            let a = wtype::val_as_u32(s.stack.pop());
            let r = compare_i32(op,a,b);
            s.stack.push(wtype::val_u32(if r { 1 } else { 0 }));
        }
    } else {
        // i64 comparisons
        if op == 0x50 {
            let a = wtype::val_as_u64(s.stack.pop());
            s.stack.push(wtype::val_u32(if a == 0 { 1 } else { 0 }));
        } else {
            let b = wtype::val_as_u64(s.stack.pop());
            let a = wtype::val_as_u64(s.stack.pop());
            let sa = a as! i64;
            let sb = b as! i64;
            var r = false;
            if op == 0x51 { r = a == b; }
            else if op == 0x52 { r = a != b; }
            else if op == 0x53 { r = sa < sb; }
            else if op == 0x54 { r = a < b; }
            else if op == 0x55 { r = sa > sb; }
            else if op == 0x56 { r = a > b; }
            else if op == 0x57 { r = sa <= sb; }
            else if op == 0x58 { r = a <= b; }
            else if op == 0x59 { r = sa >= sb; }
            else { r = a >= b; }
            s.stack.push(wtype::val_u32(if r { 1 } else { 0 }));
        }
    }
}

// Follow side-effect-free paths from function entry to a tail transfer.
// Scratch operands let us abandon an incomplete path without undoing any
// guest state. In particular the dispatcher still sees the original entry
// on a trap, a resource boundary or an unsupported instruction.
fn run_tail_blocks(eng: Engine&, s: Store&, fi: i64, base: i64, capacity: i64&) {
    let locals = s.frames[fi].locals_base;
    let count = s.frames[fi].locals_count;
    let inst = s.frames[fi].inst_id;
    let mid = s.frames[fi].mod_id;
    let room = remaining_labels(s);
    if s.frames.len > s.limits.max_call_depth || s.locals.len > local_slot_limit(s.limits) { return; }
    var bi = frame_body(eng,s,s.frames[fi]);
    var args: wtype::Value[8] = [wtype::Value {}; 8];
    if count > args.len { return; }
    while eng.fast_fns[bi].has_entry_tail {
        var pc = s.frames[fi].entry_ip;
        var depth: i64 = 0;
        var peak: i64 = 0;
        var labels: i64 = 0;
        var cost: u64 = 0;
        loop {
            let op = eng.pool.insns[pc].opcode;
            cost += 1;
            if op == 0x20 || op == 0x23 || op == 0x41 || op == 0x42 {
                if depth == args.len { return; }
                let index = eng.pool.insns[pc].a;
                if op == 0x20 { args[depth] = s.locals[locals+index]; }
                else if op == 0x23 { args[depth] = s.globals[store_inst_global(s,inst,index)].val; }
                else if op == 0x41 { args[depth] = wtype::val_u32(index); }
                else { args[depth] = wtype::val_u64(eng.pool.insns[pc].u64_val); }
                depth += 1;
                if depth > peak { peak = depth; }
            } else if op == 0x45 || op == 0x50 {
                let v = args[depth-1].lo;
                let zero = if op == 0x45 { (v as! u32) == 0 } else { v == 0 };
                args[depth-1] = wtype::val_u32(if zero { 1 } else { 0 });
            } else if op >= 0x6a && op <= 0x6c {
                depth -= 1;
                let a = args[depth-1].lo as! u32;
                let b = args[depth].lo as! u32;
                args[depth-1].lo = if op == 0x6a { a+b } else if op == 0x6b { a-b } else { a*b };
            } else if op >= 0x7c && op <= 0x7e {
                depth -= 1;
                let a = args[depth-1].lo;
                let b = args[depth].lo;
                args[depth-1].lo = if op == 0x7c { a+b } else if op == 0x7d { a-b } else { a*b };
            } else if op == 0x04 {
                labels += 1;
                if labels > room { return; }
                depth -= 1;
                if (args[depth].lo as! u32) == 0 {
                    ensure_controls(eng,bi);
                    pc = control_else(eng,bi,pc);
                    if pc < 0 { return; }
                }
            } else if op == 0x12 || op == 0x15 {
                // The caller prepaid the entry instruction. Charge the path
                // only if the next entry can also be prepaid.
                if (s.fuel_active && s.fuel_remaining < cost) ||
                    peak > s.limits.max_stack_height-s.stack.len { return; }
                var addr: u32 = 0;
                if op == 0x15 {
                    depth -= 1;
                    if args[depth].ref_val.kind == wtype::RefKind.Null { return; }
                    addr = args[depth].ref_val.idx;
                } else { addr = store_inst_func(s,inst,eng.pool.insns[pc].a); }
                // Keep the existing function sentinel, result arity and
                // continuation prompt. A different local layout needs the
                // ordinary dispatcher's argument move and initialization.
                if depth < count || s.funcs[addr].is_host || s.funcs[addr].inst_id != inst ||
                    s.funcs[addr].mod_id != mid { return; }
                bi = eng.modules[mid].bodies_start+s.funcs[addr].local_idx;
                let ti = eng.modules[mid].subtypes_start+s.funcs[addr].type_idx;
                if eng.pool.bodies[bi].locals_len != 0 || eng.pool.subtypes[ti].len1 != count { return; }

                if s.fuel_active { s.fuel_remaining -= cost; }
                while capacity < s.stack.len-base+peak { capacity = retained_capacity(capacity,capacity+1); }
                for k in 0..count { s.locals[locals+k] = args[depth-count+k]; }
                let entry = eng.pool.bodies[bi].insns_start;
                let end = entry+eng.pool.bodies[bi].insns_len-1;
                s.frames[fi].func_addr = addr;
                s.frames[fi].ip = entry;
                s.frames[fi].entry_ip = entry;
                s.frames[fi].end_ip = end;
                s.labels[s.frames[fi].labels_base].target_ip = end;
                break;
            } else { return; }
            pc += 1;
        }
    }
}

// Consecutive empty blocks share a stack height and consecutive opening
// PCs. A switch can discard most of them before anything observes them.
struct BlockRun {
    first: i64 = 0,
    height: i64 = 0,
    count: i64 = 0,
}

fn exit_blocks(eng: const Engine&, s: Store&, fi: i64, run: BlockRun&, depth: i64) -> i64 {
    run.count -= depth+1;
    let bi = frame_body(eng,s,s.frames[fi]);
    if s.stack.len != run.height { s.stack.resize(run.height,wtype::Value {}); }
    return control_end(eng,bi,run.first+run.count)+1;
}

fn publish_blocks(eng: const Engine&, s: Store&, fi: i64, run: BlockRun&) {
    if run.count == 0 { return; }
    let bi = frame_body(eng,s,s.frames[fi]);
    for ip in run.first..run.first+run.count {
        s.labels.push(LabelFrame { opcode: 0x02, stack_height: run.height, arity: 0,
            target_ip: control_end(eng,bi,ip), open_ip: ip });
    }
    run.count = 0;
}

// Cache only the instruction pattern, never an address or a page.
// Each additional word must use the same local and memory. Stop after
// a load that changes the base, and before an offset could wrap.
fn field_count(eng: Engine&, bi: i64, pc: i64, load: bool) -> i64 {
    let body = eng.pool.bodies[bi];
    if eng.fast_fns[bi].field_start < 0 {
        eng.fast_fns[bi].field_start = eng.field_runs.len;
        eng.field_runs.resize(eng.field_runs.len+body.insns_len,0);
    }
    let slot = eng.fast_fns[bi].field_start+pc-body.insns_start;
    if eng.field_runs[slot] != 0 { return eng.field_runs[slot] as i64; }
    let local = eng.pool.insns[pc].a;
    let mem_op = if load { 1 } else { 2 };
    let memory = eng.pool.insns[pc+mem_op].b;
    var offset = eng.pool.insns[pc+mem_op].u64_val;
    var count: i64 = 1;
    while count < 255 {
        let next = offset+4;
        if next < offset { break; }
        let at = pc+count*3;
        if (load && eng.pool.insns[at-1].a == local) ||
            eng.pool.insns[at].opcode != 0x20 || eng.pool.insns[at].a != local ||
            eng.pool.insns[at+1].opcode != eng.pool.insns[pc+1].opcode ||
            eng.pool.insns[at+2].opcode != eng.pool.insns[pc+2].opcode ||
            eng.pool.insns[at+mem_op].b != memory ||
            eng.pool.insns[at+mem_op].u64_val != next { break; }
        count += 1;
        offset = next;
    }
    eng.field_runs[slot] = count as u8;
    return count;
}

inline fn field_value(op: u16, word: u32) -> wtype::Value {
    if op == 0x2a { return wtype::val_f32_bits(word); }
    return wtype::val_u32(word);
}

// Batch only the complete words in this page. The next access may cross
// a page or trap after preceding stores have become visible.
fn sparse_fields(eng: Engine&, s: Store&, fi: i64, pc: i64, addr: u32, ea: u64, load: bool) -> i64 {
    let len = s.mems[addr].byte_len;
    let offset = ea & ((MEM_CHUNK_SIZE as u64)-1);
    if ea > len { return pc; }
    let room = min(len-ea,(MEM_CHUNK_SIZE as u64)-offset) >> 2;
    if room < 2 { return pc; }
    let count = min(field_count(eng,frame_body(eng,s,s.frames[fi]),pc,load),room as i64);
    if count < 2 { return pc; }
    let page = mem_find_chunk(s,addr,ea >> MEM_CHUNK_SHIFT);
    // The scalar store decides when the first nonzero write allocates a page.
    if page < 0 && !load { return pc; }
    let start = page+(offset as i64);
    let locals = s.frames[fi].locals_base;
    if load {
        for i in count {
            let word = if page < 0 { 0 as u32 } else { binary::u32le(s.mem_chunks,start+4*i) };
            s.locals[locals+eng.pool.insns[pc+3*i+2].a] = field_value(eng.pool.insns[pc+1].opcode,word);
        }
    } else {
        for i in count {
            write_chunk_u32(s,start+4*i,s.locals[locals+eng.pool.insns[pc+3*i+1].a].lo as! u32);
        }
    }
    return pc+3*count;
}

// Stay in one frame until an instruction needs the full dispatcher.
// The caller excludes fuel, budgets, scheduling, counters and cursor stops.
// A failing load or store has consumed its operands. Leave pc at that
// instruction so the caller can record the trap without executing it again.
fn run_operands(eng: Engine&, s: Store&, fi: i64, base: i64, capacity: i64&) -> wtype::Error {
    let locals = s.frames[fi].locals_base;
    let inst = s.frames[fi].inst_id;
    var run = BlockRun {};
    var failure = wtype::err_ok();
    var pc = s.frames[fi].ip;
    while s.stack.len <= s.limits.max_stack_height {
        let op = eng.pool.insns[pc].opcode;
        if op == 0x20 {
            // Keep simple field transfers in locals across unsupported
            // control flow. Check the original stack peak before skipping
            // any pushes. Use the same checked memory helpers as the stack path.
            let index = locals+eng.pool.insns[pc].a;
            let next = eng.pool.insns[pc+1].opcode;
            if next == 0x21 && s.stack.len < s.limits.max_stack_height {
                s.locals[locals+eng.pool.insns[pc+1].a] = s.locals[index];
                capacity = retained_capacity(capacity,s.stack.len-base+1);
                pc += 2;
                // Consecutive copies have the same stack peak. A later source
                // can name an earlier destination, so keep the original order.
                while eng.pool.insns[pc].opcode == 0x20 && eng.pool.insns[pc+1].opcode == 0x21 {
                    s.locals[locals+eng.pool.insns[pc+1].a] = s.locals[locals+eng.pool.insns[pc].a];
                    pc += 2;
                }
                continue;
            }
            if (next == 0x28 || next == 0x2a || next == 0x20) && s.limits.max_stack_height-s.stack.len >= 2 {
                let last = eng.pool.insns[pc+2].opcode;
                let load = (next == 0x28 && (last == 0x21 || last == 0x0e)) || (next == 0x2a && last == 0x21);
                if load || (next == 0x20 && (last == 0x36 || last == 0x38)) {
                    let access = pc + (if load { 1 } else { 2 });
                    let addr = store_inst_mem(s,inst,eng.pool.insns[access].b);
                    let wide = s.mems[addr].ty.index_type == wtype::IndexType.I64;
                    let ea,ok = mem_effective_addr(s.locals[index].lo,eng.pool.insns[access].u64_val,wide);
                    if ok {
                        if last != 0x0e && !s.mems[addr].is_flat0 && s.mems[addr].view_base == 0 &&
                            eng.pool.insns[pc+3].opcode == 0x20 && eng.pool.insns[pc+3].a == eng.pool.insns[pc].a &&
                            !synchronized_access(s.mems[addr]) {
                            let end = sparse_fields(eng,s,fi,pc,addr,ea,load);
                            if end > pc {
                                capacity = retained_capacity(capacity,s.stack.len-base+1);
                                if !load { capacity = retained_capacity(capacity,s.stack.len-base+2); }
                                pc = end;
                                continue;
                            }
                        }
                        if load {
                            let word,e = mem_load_u32(s,addr,ea);
                            if !wtype::err_is_ok(e) { pc = access; failure = e; break; }
                            if last == 0x0e {
                                // Dispatch a loaded selector directly when its label is
                                // still pending. Otherwise hand the value to br_table.
                                capacity = retained_capacity(capacity,s.stack.len-base+1);
                                pc += 2;
                                let depth = table_depth(eng,eng.pool.insns[pc],word as i64);
                                if depth < run.count {
                                    pc = exit_blocks(eng,s,fi,run,depth);
                                } else { s.stack.push(wtype::val_u32(word)); }
                                continue;
                            }
                            s.locals[locals+eng.pool.insns[pc+2].a] = field_value(next,word);
                        } else {
                            let err = mem_store_u32(s,addr,ea,s.locals[locals+eng.pool.insns[pc+1].a].lo as! u32);
                            if !wtype::err_is_ok(err) { pc = access; failure = err; break; }
                        }
                        capacity = retained_capacity(capacity,s.stack.len-base+1);
                        if !load { capacity = retained_capacity(capacity,s.stack.len-base+2); }
                        pc += 3;
                        continue;
                    }
                }
            }
            s.stack.push(s.locals[index]);
        } else if op == 0x21 {
            s.locals[locals+eng.pool.insns[pc].a] = s.stack.pop();
        } else if op == 0x22 {
            s.locals[locals+eng.pool.insns[pc].a] = s.stack[s.stack.len-1];
        } else if op == 0x23 {
            let g = store_inst_global(s,inst,eng.pool.insns[pc].a);
            s.stack.push(s.globals[g].val);
        } else if op == 0x24 {
            let g = store_inst_global(s,inst,eng.pool.insns[pc].a);
            s.globals[g].val = s.stack.pop();
        } else if op == 0x41 {
            s.stack.push(wtype::val_u32(eng.pool.insns[pc].a));
        } else if op == 0x42 {
            s.stack.push(wtype::val_u64(eng.pool.insns[pc].u64_val));
        } else if op == 0x43 {
            s.stack.push(wtype::val_f32_bits(eng.pool.insns[pc].a));
        } else if op == 0x44 {
            s.stack.push(wtype::val_f64_bits(eng.pool.insns[pc].u64_val));
        } else if (op >= 0x5b && op <= 0x66) || (op >= 0x8b && op <= 0xc4) {
            let e = exec_float_conv(s,op);
            if !wtype::err_is_ok(e) { failure = e; break; }
        } else if op >= 0x6a && op <= 0x6c {
            let b = s.stack.pop().lo as! u32;
            let t = s.stack.len-1;
            let a = s.stack[t].lo as! u32;
            s.stack[t] = wtype::val_u32(if op == 0x6a { a+b } else if op == 0x6b { a-b } else { a*b });
        } else if op == 0x7c || op == 0x7d || op == 0x88 {
            let b = s.stack.pop().lo;
            let t = s.stack.len-1;
            let a = s.stack[t].lo;
            s.stack[t] = wtype::val_u64(if op == 0x7c { a+b } else if op == 0x7d { a-b } else { a >> ((b & 63) as u32) });
        } else if op == 0xa7 {
            let v = s.stack.pop().lo as! u32;
            s.stack.push(wtype::val_u32(v));
        } else if op == 0xad {
            let v = s.stack.pop().lo as! u32;
            s.stack.push(wtype::val_u64(v));
        } else if op >= 0x45 && op <= 0x5a {
            exec_compare(s,op);
        } else if op >= 0x28 && op <= 0x3e {
            let e = exec_memory(s,inst,eng.pool.insns[pc]);
            if !wtype::err_is_ok(e) { failure = e; break; }
        } else if op == 0xfd00 || op == 0xfd0b {
            let e = exec_simd(s,inst,eng.pool.insns[pc]);
            if !wtype::err_is_ok(e) { failure = e; break; }
        } else if op == 0x02 && eng.pool.insns[pc+1].opcode != 0x03 {
            publish_blocks(eng,s,fi,run);
            let room = remaining_labels(s);
            if room < 1 { break; }
            let bi = frame_body(eng,s,s.frames[fi]);
            ensure_controls(eng,bi);
            // Leave a block enclosing a loop to the register loop compiler.
            let first = pc;
            while pc-first < room && eng.pool.insns[pc].opcode == 0x02 &&
                eng.pool.insns[pc].imm_kind != wdec::IMM_BLOCK_TYPE &&
                eng.pool.insns[pc].u64_val as! i64 == -64 && eng.pool.insns[pc+1].opcode != 0x03 {
                pc += 1;
            }
            if pc > first {
                run = BlockRun { first: first, height: s.stack.len, count: pc-first };
                let peak = s.labels.len-s.frames[fi].labels_base-1+run.count;
                var cap = s.frames[fi].label_capacity;
                while cap < peak { cap = retained_capacity(cap,cap+1); }
                s.frames[fi].label_capacity = cap;
                continue;
            }
            let pn,rn = block_param_result_counts(eng,s.frames[fi].mod_id,eng.pool.insns[pc]);
            s.frames[fi].label_capacity = retained_capacity(s.frames[fi].label_capacity,s.labels.len-s.frames[fi].labels_base);
            s.labels.push(LabelFrame { opcode: op, stack_height: s.stack.len-pn, arity: rn,
                target_ip: control_end(eng,bi,pc), open_ip: pc });
        } else if op >= 0x0c && op <= 0x0e {
            let ins = eng.pool.insns[pc];
            var depth = ins.a as i64;
            if op != 0x0c {
                let selector = wtype::val_as_u32(s.stack[s.stack.len-1]) as i64;
                if op == 0x0d && selector == 0 {
                    let _ = s.stack.pop();
                    pc += 1;
                    continue;
                }
                if op == 0x0e {
                    depth = table_depth(eng,ins,selector);
                }
            }
            if depth < run.count {
                pc = exit_blocks(eng,s,fi,run,depth);
                continue;
            }
            depth -= run.count;
            // Let the outer dispatcher handle function exits and back edges.
            let target = s.labels.len-1-depth;
            if target == s.frames[fi].labels_base || s.labels[target].opcode == 0x03 { break; }
            if op != 0x0c { let _ = s.stack.pop(); }
            run.count = 0;
            do_branch(s,fi,depth);
            pc = s.frames[fi].ip;
            continue;
        } else if op == 0x0b && run.count > 0 {
            run.count -= 1;
        } else if op == 0x0b && s.labels.len-1 > s.frames[fi].labels_base {
            let _ = s.labels.pop();
        } else if op == 0x04 {
            publish_blocks(eng,s,fi,run);
            if remaining_labels(s) < 1 { break; }
            let bi = frame_body(eng,s,s.frames[fi]);
            ensure_controls(eng,bi);
            let pn,rn = block_param_result_counts(eng,s.frames[fi].mod_id,eng.pool.insns[pc]);
            s.frames[fi].ip = pc+1;
            enter_if(s,fi,pc,pn,rn,control_else(eng,bi,pc),control_end(eng,bi,pc));
            pc = s.frames[fi].ip;
            continue;
        } else { break; }
        pc += 1;
        if s.stack.len-base > capacity { capacity = retained_capacity(capacity,s.stack.len-base); }
    }
    publish_blocks(eng,s,fi,run);
    s.frames[fi].ip = pc;
    return failure;
}

// The dispatch loop is specialized for each host callback. Keep the
// host-independent extended instructions shared between specializations.
fn exec_bulk(eng: Engine&, s: Store&, inst_id: i64, ins: wdec::Instruction) -> wtype::Error {
    var step_err = wtype::err_ok();
    let op = ins.opcode;
    let counters = s.perf;
    let sub = op & 0xFF;
    if sub <= 7 {
        let v = s.stack.pop();
        if sub == 0 { s.stack.push(wtype::val_i32(i32_trunc_sat_f64_s(binary::f32_of_bits(wtype::val_as_f32_bits(v))))); }
        else if sub == 1 { s.stack.push(wtype::val_u32(i32_trunc_sat_f64_u(binary::f32_of_bits(wtype::val_as_f32_bits(v))))); }
        else if sub == 2 { s.stack.push(wtype::val_i32(i32_trunc_sat_f64_s(binary::f64_of_bits(wtype::val_as_f64_bits(v))))); }
        else if sub == 3 { s.stack.push(wtype::val_u32(i32_trunc_sat_f64_u(binary::f64_of_bits(wtype::val_as_f64_bits(v))))); }
        else if sub == 4 { s.stack.push(wtype::val_i64(i64_trunc_sat_f64_s(binary::f32_of_bits(wtype::val_as_f32_bits(v))))); }
        else if sub == 5 { s.stack.push(wtype::val_u64(i64_trunc_sat_f64_u(binary::f32_of_bits(wtype::val_as_f32_bits(v))))); }
        else if sub == 6 { s.stack.push(wtype::val_i64(i64_trunc_sat_f64_s(binary::f64_of_bits(wtype::val_as_f64_bits(v))))); }
        else { s.stack.push(wtype::val_u64(i64_trunc_sat_f64_u(binary::f64_of_bits(wtype::val_as_f64_bits(v))))); }
    } else if sub == 8 {
        // memory.init
        let daddr = store_inst_data(s, inst_id, ins.a);
        let maddr = store_inst_mem(s, inst_id, ins.b);
        let is64 = s.mems[maddr].ty.index_type == wtype::IndexType.I64;
        let n: u64 = wtype::val_as_u32(s.stack.pop());
        let src: u64 = wtype::val_as_u32(s.stack.pop());
        let dst_v = s.stack.pop();
        let dst: u64 = if is64 { wtype::val_as_u64(dst_v) } else { wtype::val_as_u32(dst_v) };
        let d = s.datas[daddr];
        let dlen: u64 = if d.dropped { 0 } else { wtype::span_len(d.span) as u64 };
        if src > dlen || n > dlen - src || !mem_check_range(s, maddr, dst, n) {
            step_err = wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "out of bounds");
        } else if n > 0 {
            let bytes = eng_mod_slice(eng, d.mod_id, d.span);
            let s64 = src as i64;
            let n64 = n as i64;
            step_err = mem_write_slice(s, maddr, dst, bytes[s64..s64 + n64]);
        }
    } else if sub == 9 {
        let daddr = store_inst_data(s, inst_id, ins.a);
        s.datas[daddr].dropped = true;
    } else if sub == 10 {
        // memory.copy
        let dst_m = store_inst_mem(s, inst_id, ins.a);
        let src_m = store_inst_mem(s, inst_id, ins.b);
        let d64 = s.mems[dst_m].ty.index_type == wtype::IndexType.I64;
        let s64 = s.mems[src_m].ty.index_type == wtype::IndexType.I64;
        let n_v = s.stack.pop();
        let src_v = s.stack.pop();
        let dst_v = s.stack.pop();
        let n: u64 = if d64 && s64 { wtype::val_as_u64(n_v) } else { wtype::val_as_u32(n_v) };
        let src: u64 = if s64 { wtype::val_as_u64(src_v) } else { wtype::val_as_u32(src_v) };
        let dst: u64 = if d64 { wtype::val_as_u64(dst_v) } else { wtype::val_as_u32(dst_v) };
        step_err = mem_copy(s,dst_m,dst,src_m,src,n);
    } else if sub == 11 {
        // memory.fill
        let maddr = store_inst_mem(s, inst_id, ins.a);
        let is64 = s.mems[maddr].ty.index_type == wtype::IndexType.I64;
        let n_v = s.stack.pop();
        let val_b = wtype::val_as_u32(s.stack.pop()) as! u8;
        let dst_v = s.stack.pop();
        let n: u64 = if is64 { wtype::val_as_u64(n_v) } else { wtype::val_as_u32(n_v) };
        let dst: u64 = if is64 { wtype::val_as_u64(dst_v) } else { wtype::val_as_u32(dst_v) };
        step_err = mem_fill(s,maddr,dst,val_b,n);
    } else if sub == 12 {
        // table.init
        let eaddr = store_inst_elem(s, inst_id, ins.a);
        let taddr = store_inst_table(s, inst_id, ins.b);
        let is64 = s.tables[taddr].ty.index_type == wtype::IndexType.I64;
        let n: u64 = wtype::val_as_u32(s.stack.pop());
        let src: u64 = wtype::val_as_u32(s.stack.pop());
        let dst_v = s.stack.pop();
        let dst: u64 = if is64 { wtype::val_as_u64(dst_v) } else { wtype::val_as_u32(dst_v) };
        let el = s.elems[eaddr];
        let elen: u64 = if el.dropped { 0 } else { el.len as u64 };
        let tlen = s.tables[taddr].ty.limits.min;
        if src > elen || n > elen - src || dst > tlen || n > tlen - dst {
            step_err = wtype::err_trap(wtype::TrapCode.TableOutOfBounds, "out of bounds table.init");
        } else {
            table_init_range(s,taddr,dst,el.start+(src as i64),n as i64);
        }
    } else if sub == 13 {
        let eaddr = store_inst_elem(s, inst_id, ins.a);
        s.elems[eaddr].dropped = true;
    } else if sub == 14 {
        // table.copy
        let dst_t = store_inst_table(s, inst_id, ins.a);
        let src_t = store_inst_table(s, inst_id, ins.b);
        let d64 = s.tables[dst_t].ty.index_type == wtype::IndexType.I64;
        let s64 = s.tables[src_t].ty.index_type == wtype::IndexType.I64;
        let n_v = s.stack.pop();
        let src_v = s.stack.pop();
        let dst_v = s.stack.pop();
        let n: u64 = if d64 && s64 { wtype::val_as_u64(n_v) } else { wtype::val_as_u32(n_v) };
        let src: u64 = if s64 { wtype::val_as_u64(src_v) } else { wtype::val_as_u32(src_v) };
        let dst: u64 = if d64 { wtype::val_as_u64(dst_v) } else { wtype::val_as_u32(dst_v) };
        let src_len = s.tables[src_t].ty.limits.min;
        let dst_len = s.tables[dst_t].ty.limits.min;
        if src > src_len || n > src_len - src || dst > dst_len || n > dst_len - dst {
            step_err = wtype::err_trap(wtype::TrapCode.TableOutOfBounds, "out of bounds table.copy");
        } else {
            if counters && dst_t != src_t && n != 0 {
                counter_add(counters.table_copy_snapshot_chunks,1+(n-1)/4096);
            }
            let to = s.tables[dst_t].slots_start + (dst as i64);
            let from = s.tables[src_t].slots_start + (src as i64);
            // move_from handles both overlap directions, including aliased imports.
            let count = n as i64;
            s.table_slots[to..to+count].move_from(s.table_slots[from..from+count]);
        }
    } else if sub == 15 {
        // table.grow
        let taddr = store_inst_table(s, inst_id, ins.a);
        let is64 = s.tables[taddr].ty.index_type == wtype::IndexType.I64;
        let dv = s.stack.pop();
        let delta: u64 = if is64 { wtype::val_as_u64(dv) } else { wtype::val_as_u32(dv) };
        let init = s.stack.pop().ref_val;
        let prev, ok = table_grow(s, taddr, delta, init);
        if is64 { s.stack.push(wtype::val_u64(if ok { prev } else { 0xFFFFFFFFFFFFFFFF })); }
        else { s.stack.push(wtype::val_u32(if ok { prev as! u32 } else { 0xFFFFFFFF })); }
    } else if sub == 16 {
        let taddr = store_inst_table(s, inst_id, ins.a);
        let len = s.tables[taddr].ty.limits.min;
        if s.tables[taddr].ty.index_type == wtype::IndexType.I64 { s.stack.push(wtype::val_u64(len)); }
        else { s.stack.push(wtype::val_u32(len as! u32)); }
    } else if sub == 17 {
        // table.fill
        let taddr = store_inst_table(s, inst_id, ins.a);
        let is64 = s.tables[taddr].ty.index_type == wtype::IndexType.I64;
        let n_v = s.stack.pop();
        let val = s.stack.pop().ref_val;
        let dst_v = s.stack.pop();
        let n: u64 = if is64 { wtype::val_as_u64(n_v) } else { wtype::val_as_u32(n_v) };
        let dst: u64 = if is64 { wtype::val_as_u64(dst_v) } else { wtype::val_as_u32(dst_v) };
        let tlen = s.tables[taddr].ty.limits.min;
        if dst > tlen || n > tlen - dst {
            step_err = wtype::err_trap(wtype::TrapCode.TableOutOfBounds, "out of bounds table.fill");
        } else {
            let start = s.tables[taddr].slots_start + (dst as i64);
            fill_span(s.table_slots[start..start+(n as i64)],val);
        }
    } else if sub == 19 || sub == 20 {
        // i64.add128 / i64.sub128
        let b_hi = wtype::val_as_u64(s.stack.pop());
        let b_lo = wtype::val_as_u64(s.stack.pop());
        let a_hi = wtype::val_as_u64(s.stack.pop());
        let a_lo = wtype::val_as_u64(s.stack.pop());
        let r_lo, r_hi = if sub == 19 { u64_add128(a_lo, a_hi, b_lo, b_hi) } else { u64_sub128(a_lo, a_hi, b_lo, b_hi) };
        s.stack.push(wtype::val_u64(r_lo));
        s.stack.push(wtype::val_u64(r_hi));
    } else if sub == 21 || sub == 22 {
        // i64.mul_wide_s / i64.mul_wide_u
        let b = wtype::val_as_u64(s.stack.pop());
        let a = wtype::val_as_u64(s.stack.pop());
        let r_lo, r_hi = if sub == 21 { i64_mul_wide_s(a as! i64, b as! i64) } else { u64_mul_wide_u(a, b) };
        s.stack.push(wtype::val_u64(r_lo));
        s.stack.push(wtype::val_u64(r_hi));
    }
    return step_err;
}

// The caller checked both ranges. Each slot already has its declared kind,
// so write the raw bits directly, including float NaNs and both vector lanes.
fn init_array_data(s: Store&, obj: GcObjRec, dst: i64, data: const u8[:], width: i64) {
    if obj.byte_handle != 0 {
        byte_write_slice(s,obj,dst,data);
        return;
    }
    let base = obj.fields_start+dst;
    let values = s.gc_vals[base..base+data.len/width];
    if width == 1 {
        for k in values.len { values[k].lo = data[k]; }
    } else if width == 2 {
        for k in values.len { values[k].lo = binary::u16le(data,2*k); }
    } else if width == 4 {
        for k in values.len {
            // Keep the word load inline on the bootstrap compiler.
            let p = 4*k;
            values[k].lo = (data[p] as u32) | ((data[p+1] as u32)<<8)
                | ((data[p+2] as u32)<<16) | ((data[p+3] as u32)<<24);
        }
    } else if width == 8 {
        for k in values.len { values[k].lo = binary::u64le(data,8*k); }
    } else {
        for k in values.len {
            values[k].lo = binary::u64le(data,16*k);
            values[k].hi = binary::u64le(data,16*k+8);
        }
    }
}

fn exec_gc(eng: Engine&, s: Store&, fi_idx: i64, ins: wdec::Instruction) -> wtype::Error {
    var step_err = wtype::err_ok();
    let op = ins.opcode;
    let mod_id = s.frames[fi_idx].mod_id;
    let inst_id = s.frames[fi_idx].inst_id;
    // GC & Custom Descriptors
    let sub = op & 0xFF;
    if sub == 0 || sub == 1 || sub == 32 || sub == 33 {
        let sr = eng_subtype(eng, mod_id, ins.a);
        var has_desc = false;
        var desc_ref = wtype::RefVal {};
        if sub == 32 || sub == 33 {
            desc_ref = s.stack[s.stack.len-1].ref_val;
            if desc_ref.kind == wtype::RefKind.Null {
                step_err = wtype::err_trap(wtype::TrapCode.NullReference, "null reference");
            } else { has_desc = true; }
        }
        if wtype::err_is_ok(step_err) { step_err = guest_payload(s, sr.len1, false); }
        if has_desc { let _ = s.stack.pop(); }
        if wtype::err_is_ok(step_err) {
            var fvals: wtype::Value[>..] = [];
            if sub == 0 || sub == 32 {
                fvals.resize(sr.len1, wtype::Value {});
                var k = sr.len1 - 1;
                while k >= 0 { fvals[k] = s.stack.pop(); k -= 1; }
            } else {
                for k in 0..sr.len1 {
                    fvals.push(wtype::val_default(wtype::storage_unpacked(eng.pool.fields[sr.start1 + k].storage)));
                }
            }
            let rv, e = gc_alloc_struct(eng, s, mod_id, ins.a, fvals, has_desc, desc_ref);
            step_err = e;
            if wtype::err_is_ok(e) { s.stack.push(wtype::val_ref(rv)); }
        }
    } else if sub >= 2 && sub <= 4 {
        // struct.get / get_s / get_u
        let rv = s.stack.pop().ref_val;
        if rv.kind == wtype::RefKind.Null {
            step_err = wtype::err_trap(wtype::TrapCode.NullReference, "null reference");
        } else {
            let obj = s.gc_objs[rv.idx];
            let v = s.gc_vals[obj.fields_start + (ins.b as i64)];
            let sr = eng_subtype(eng, mod_id, ins.a);
            let ft = eng.pool.fields[sr.start1 + (ins.b as i64)];
            if sub == 2 { s.stack.push(v); }
            else if sub == 3 {
                if ft.storage.kind == wtype::StorageKind.I8 { s.stack.push(wtype::val_i32((wtype::val_as_u32(v) as! i8))); }
                else { s.stack.push(wtype::val_i32((wtype::val_as_u32(v) as! i16))); }
            } else {
                if ft.storage.kind == wtype::StorageKind.I8 { s.stack.push(wtype::val_u32(wtype::val_as_u32(v) & 0xFF)); }
                else { s.stack.push(wtype::val_u32(wtype::val_as_u32(v) & 0xFFFF)); }
            }
        }
    } else if sub == 5 {
        let v = s.stack.pop();
        let rv = s.stack.pop().ref_val;
        if rv.kind == wtype::RefKind.Null {
            step_err = wtype::err_trap(wtype::TrapCode.NullReference, "null reference");
        } else {
            let obj = s.gc_objs[rv.idx];
            s.gc_vals[obj.fields_start + (ins.b as i64)] = v;
        }
    } else if sub == 6 || sub == 7 || sub == 8 {
        let ft = eng.pool.fields[eng_subtype(eng, mod_id, ins.a).start1];
        let n: i64 = if sub == 8 { ins.b as i64 } else { wtype::val_as_u32(s.stack.pop()) as i64 };
        step_err = guest_payload(s, n, true);
        if wtype::err_is_ok(step_err) {
            var init = wtype::Value {};
            var evals: wtype::Value[>..] = [];
            if sub == 8 {
                evals.resize(n, wtype::Value {});
                var k = n;
                while k > 0 { k -= 1; evals[k] = s.stack.pop(); }
            } else {
                init = if sub == 6 { s.stack.pop() } else { wtype::val_default(wtype::storage_unpacked(ft.storage)) };
            }
            let rv, e = new_guest_array(s,mod_id,ins.a,n,ft.storage,init,evals);
            step_err = e;
            if wtype::err_is_ok(e) { s.stack.push(wtype::val_ref(rv)); }
        }
    } else if sub == 9 || sub == 10 || sub == 18 || sub == 19 {
        // Both new and init require a complete, in-bounds source.
        // Validate the destination first and commit only after both checks.
        let init = sub == 18 || sub == 19;
        let n = wtype::val_as_u32(s.stack.pop()) as i64;
        let off = wtype::val_as_u32(s.stack.pop()) as i64;
        var dst: i64 = 0;
        var dest_obj = GcObjRec {};
        if init {
            dst = wtype::val_as_u32(s.stack.pop()) as i64;
            let array = s.stack.pop().ref_val;
            if array.kind == wtype::RefKind.Null {
                return wtype::err_trap(wtype::TrapCode.NullReference, "null reference");
            }
            dest_obj = s.gc_objs[array.idx];
            if dst > dest_obj.fields_len || n > dest_obj.fields_len-dst { return array_bounds_trap(); }
        }
        // Source bounds take precedence over a new object's allocation budget.
        if sub == 9 || sub == 18 {
            let d = s.datas[store_inst_data(s,inst_id,ins.b)];
            let storage = eng.pool.fields[eng_subtype(eng,mod_id,ins.a).start1].storage;
            let width = field_width(storage);
            let dlen = if d.dropped { 0 } else { wtype::span_len(d.span) };
            if off > dlen || n*width > dlen-off {
                return wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "out of bounds");
            }
            if !init {
                let budget = guest_payload(s,n,true);
                if !wtype::err_is_ok(budget) { return budget; }
                let zero = wtype::val_default(wtype::storage_unpacked(storage));
                let rv,e = new_guest_array(s,mod_id,ins.a,n,storage,zero,[]);
                if !wtype::err_is_ok(e) { return e; }
                dest_obj = s.gc_objs[rv.idx];
                s.stack.push(wtype::val_ref(rv));
            }
            let bytes = eng_mod_slice(eng,d.mod_id,d.span);
            init_array_data(s,dest_obj,dst,bytes[off..off+n*width],width);
            return wtype::err_ok();
        }
        let el = s.elems[store_inst_elem(s,inst_id,ins.b)];
        let elen = if el.dropped { 0 } else { el.len };
        if off > elen || n > elen-off {
            return wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "out of bounds table access");
        }
        if init {
            for k in n { array_write(s,dest_obj,dst+k,wtype::val_ref(s.elem_vals[el.start+off+k])); }
            return wtype::err_ok();
        }
        let budget = guest_payload(s,n,true);
        if !wtype::err_is_ok(budget) { return budget; }
        var evals: wtype::Value[>..] = [];
        for k in n { evals.push(wtype::val_ref(s.elem_vals[el.start+off+k])); }
        let rv,e = gc_alloc_array(s,mod_id,ins.a,evals);
        if !wtype::err_is_ok(e) { return e; }
        s.stack.push(wtype::val_ref(rv));
    } else if sub >= 11 && sub <= 13 {
        let idx = wtype::val_as_u32(s.stack.pop()) as i64;
        let rv = s.stack.pop().ref_val;
        if rv.kind == wtype::RefKind.Null {
            step_err = wtype::err_trap(wtype::TrapCode.NullReference, "null reference");
        } else {
            let obj = s.gc_objs[rv.idx];
            if idx >= obj.fields_len {
                step_err = array_bounds_trap("array out of bounds");
            } else {
                let v = array_read(s,obj,idx);
                let ft = eng.pool.fields[eng_subtype(eng, mod_id, ins.a).start1];
                if sub == 11 { s.stack.push(v); }
                else if sub == 12 {
                    if ft.storage.kind == wtype::StorageKind.I8 { s.stack.push(wtype::val_i32((wtype::val_as_u32(v) as! i8))); }
                    else { s.stack.push(wtype::val_i32((wtype::val_as_u32(v) as! i16))); }
                } else {
                    if ft.storage.kind == wtype::StorageKind.I8 { s.stack.push(wtype::val_u32(wtype::val_as_u32(v) & 0xFF)); }
                    else { s.stack.push(wtype::val_u32(wtype::val_as_u32(v) & 0xFFFF)); }
                }
            }
        }
    } else if sub == 14 {
        let v = s.stack.pop();
        let idx = wtype::val_as_u32(s.stack.pop()) as i64;
        let rv = s.stack.pop().ref_val;
        if rv.kind == wtype::RefKind.Null {
            step_err = wtype::err_trap(wtype::TrapCode.NullReference, "null reference");
        } else {
            let obj = s.gc_objs[rv.idx];
            if idx >= obj.fields_len {
                step_err = array_bounds_trap("array out of bounds");
            } else {
                array_write(s,obj,idx,v);
            }
        }
    } else if sub == 15 {
        let rv = s.stack.pop().ref_val;
        if rv.kind == wtype::RefKind.Null {
            step_err = wtype::err_trap(wtype::TrapCode.NullReference, "null reference");
        } else {
            s.stack.push(wtype::val_u32(s.gc_objs[rv.idx].fields_len as u32));
        }
    } else if sub == 16 {
        // array.fill
        let n = wtype::val_as_u32(s.stack.pop()) as i64;
        let val = s.stack.pop();
        let d = wtype::val_as_u32(s.stack.pop()) as i64;
        let rv = s.stack.pop().ref_val;
        if rv.kind == wtype::RefKind.Null {
            step_err = wtype::err_trap(wtype::TrapCode.NullReference, "null reference");
        } else {
            let obj = s.gc_objs[rv.idx];
            if d > obj.fields_len || n > obj.fields_len - d {
                step_err = array_bounds_trap();
            } else if obj.byte_handle == 0 {
                let start = obj.fields_start+d;
                fill_span(s.gc_vals[start..start+n],val);
            } else {
                fill_bytes(s,obj,d,n,val.lo as! u8);
            }
        }
    } else if sub == 17 {
        // array.copy
        let n = wtype::val_as_u32(s.stack.pop()) as i64;
        let src_off = wtype::val_as_u32(s.stack.pop()) as i64;
        let src_ref = s.stack.pop().ref_val;
        let dst_off = wtype::val_as_u32(s.stack.pop()) as i64;
        let dst_ref = s.stack.pop().ref_val;
        if src_ref.kind == wtype::RefKind.Null || dst_ref.kind == wtype::RefKind.Null {
            step_err = wtype::err_trap(wtype::TrapCode.NullReference, "null reference");
        } else {
            step_err = gc_copy_fields(s, src_ref, src_off, src_off + n, dst_ref, dst_off, dst_off + n);
            if step_err.kind == wtype::ErrorKind.Trap { step_err = array_bounds_trap(); }
        }
    } else if sub == 20 || sub == 21 {
        let rv = s.stack.pop().ref_val;
        let ok = ref_matches_heap_runtime(eng, s, mod_id, rv, sub == 21, wdec::heap_immediate(ins));
        s.stack.push(wtype::val_u32(if ok { 1 } else { 0 }));
    } else if sub == 22 || sub == 23 {
        let v = s.stack[s.stack.len - 1];
        if !ref_matches_heap_runtime(eng, s, mod_id, v.ref_val, sub == 23, wdec::heap_immediate(ins)) {
            step_err = wtype::err_trap(wtype::TrapCode.Other, "reference cast failed");
        }
    } else if sub == 24 || sub == 25 {
        let v = s.stack[s.stack.len - 1];
        let ok = ref_matches_heap_runtime(eng, s, mod_id, v.ref_val, (ins.aux & 2) != 0, wdec::cast_target(ins));
        if (sub == 24 && ok) || (sub == 25 && !ok) {
            do_branch(s, fi_idx, ins.a);
        }
    } else if sub == 26 || sub == 27 {
        convert_extern(s.stack[s.stack.len - 1].ref_val, sub == 27);
    } else if sub == 28 {
        let v = wtype::val_as_u32(s.stack.pop());
        s.stack.push(wtype::val_ref(wtype::ref_i31(v)));
    } else if sub == 29 || sub == 30 {
        let rv = s.stack.pop().ref_val;
        if rv.kind == wtype::RefKind.Null {
            step_err = wtype::err_trap(wtype::TrapCode.NullReference, "null i31 reference");
        } else if sub == 29 {
            let s31 = (((rv.idx << 1) as! i32) >> 1);
            s.stack.push(wtype::val_i32(s31));
        } else {
            s.stack.push(wtype::val_u32(rv.idx & 0x7FFFFFFF));
        }
    } else if sub == 34 {
        // ref.get_desc
        let rv = s.stack.pop().ref_val;
        if rv.kind == wtype::RefKind.Null {
            step_err = wtype::err_trap(wtype::TrapCode.NullReference, "null reference");
        } else {
            let obj = s.gc_objs[rv.idx];
            s.stack.push(wtype::val_ref(obj.desc_ref));
        }
    } else if sub == 35 || sub == 36 {
        // ref.cast_desc_eq / ref.cast_desc_eq_null
        let desc = s.stack.pop().ref_val;
        let v = s.stack[s.stack.len - 1];
        if desc.kind == wtype::RefKind.Null {
            step_err = wtype::err_trap(wtype::TrapCode.NullReference, "null reference");
        } else if v.ref_val.kind == wtype::RefKind.Null {
            if sub == 35 { step_err = wtype::err_trap(wtype::TrapCode.Other, "descriptor cast failed"); }
        } else if !descriptor_matches(s, v.ref_val, desc) {
            step_err = wtype::err_trap(wtype::TrapCode.Other, "descriptor cast failed");
        }
    } else if sub == 37 || sub == 38 {
        let desc = s.stack.pop().ref_val;
        let v = s.stack[s.stack.len - 1];
        if desc.kind == wtype::RefKind.Null {
            step_err = wtype::err_trap(wtype::TrapCode.NullReference, "null descriptor");
        } else {
            var ok = false;
            if v.ref_val.kind == wtype::RefKind.Null { ok = (ins.aux & 2) != 0; }
            else { ok = descriptor_matches(s, v.ref_val, desc); }
            if (sub == 37 && ok) || (sub == 38 && !ok) {
                do_branch(s, fi_idx, ins.a);
            }
        }
    }
    return step_err;
}

// Run until the invocation completes or its scheduler needs the stacks.
// A zero quantum is the normal uninterrupted invocation path.
fn finish_fast_call(s: Store&, out: RunOutcome, base: i64) -> wtype::Error {
    s.stack.resize(base,wtype::Value {});
    if out.kind == OutcomeKind.Returned {
        if out.results_len == 1 { s.stack.push(s.last_results.pop()); }
        else if out.results_len > 1 {
            for i in out.results_len { s.stack.push(s.last_results[out.results_start+i]); }
            s.last_results.resize(out.results_start,wtype::Value {});
        }
    }
    return out.err;
}

// Restorable calls have no live operands below their arguments. Once a
// slow callee returns, locals and its result span are the complete state
// at the saved register PC, even when local.set was folded into the call.
fn resume_fast_caller(eng: Engine&, s: Store&, f: CallFrame) -> bool,wtype::Error {
    let bi = frame_body(eng,s,f);
    let ret = f.fast_return;
    if f.is_cont_root || ret <= 0 || ret >= eng.fast_code.len || eng.fast_fns[bi].entry < 0 ||
        fast_body_at(eng,ret-1) != bi || s.fast_regs.len < 4096 || s.fast_ret_ip.len == 0 {
        return false,wtype::err_ok();
    }
    let depth_left = s.limits.max_call_depth - (s.frames.len - 1);
    let stack_left = s.limits.max_stack_height - f.stack_base;
    let labels_left = control_label_limit(s.limits) - (f.labels_base - (s.frames.len - 1));
    if !fast_bounds_fit(eng,bi,depth_left,stack_left,labels_left) {
        return false,wtype::err_ok();
    }
    let wide,ok = fast_memory(eng.fast_fns[bi].uses_memory,s,f.inst_id);
    if !ok { return false,wtype::err_ok(); }
    let word = eng.fast_code[ret-1];
    let dst = ((word >> 8) & 4095) as i64;
    let count = s.stack.len-f.stack_base;
    if (word & 255) == FOP_CALL_INDIRECT {
        if (word >> 44) as i64 != f.ip-1 { return false,wtype::err_ok(); }
    } else {
        let site = eng.fast_calls.get(ret as u64);
        if !site || site != f.ip-1 { return false,wtype::err_ok(); }
    }
    if count > 0 && dst+count > eng.fast_fns[bi].nregs { return false,wtype::err_ok(); }
    for i in f.locals_count {
        let lv = s.locals[f.locals_base+i];
        s.fast_regs[i] = lv.lo;
        if lv.kind == wtype::ValKind.V128 { s.fast_regs[i+VHI] = lv.hi; }
    }
    for i in f.stack_base..s.stack.len {
        let rv = s.stack[i];
        s.fast_regs[dst+i-f.stack_base] = rv.lo;
        if rv.kind == wtype::ValKind.V128 {
            s.fast_regs[dst+i-f.stack_base+VHI] = rv.hi;
        }
    }
    let _ = s.frames.pop();
    s.locals.resize(f.locals_base,wtype::Value {});
    s.labels.resize(f.labels_base,LabelFrame {});
    s.stack.resize(f.stack_base,wtype::Value {});
    let entry = FastEntry { bi: bi, ip: ret, wide: wide };
    let out,ran = fast_guest(eng,s,f.inst_id,entry,f.stack_base);
    if !ran { return true,wtype::err_ok(); }
    return true,finish_fast_call(s,out,f.stack_base);
}

fn fail_frames(s: Store&, step_err: wtype::Error, start_stack: i64, start_frames: i64, start_locals: i64, start_labels: i64) -> RunOutcome {
    if step_err.kind == wtype::ErrorKind.Trap || (s.budget_active && step_err.kind == wtype::ErrorKind.ResourceLimit) {
        var depth = s.frames.len;
        while depth > start_frames {
            depth -= 1;
            record_trap_frame(s,s.funcs[s.frames[depth].func_addr]);
        }
    }
    s.frames.resize(start_frames, CallFrame {});
    s.locals.resize(start_locals, wtype::Value {});
    s.labels.resize(start_labels, LabelFrame {});
    s.stack.resize(start_stack, wtype::Value {});
    return RunOutcome { kind: OutcomeKind.Error, err: step_err, .. };
}

fn fail_with_outcome(s: Store&, out: RunOutcome, start_stack: i64, start_frames: i64, start_locals: i64, start_labels: i64) -> RunOutcome {
    s.frames.resize(start_frames, CallFrame {});
    s.locals.resize(start_locals, wtype::Value {});
    s.labels.resize(start_labels, LabelFrame {});
    s.stack.resize(start_stack, wtype::Value {});
    return out;
}

fn finish_fast_loop(eng: const Engine&, s: Store&, fi_idx: i64, ip: i64, end_ip: i64, mod_id: i64, op: u16,
                    out: RunOutcome, lowered: bool, copy_locals: bool) -> wtype::Error {
    let step_err = out.err;
    if copy_locals && out.kind == OutcomeKind.Returned {
        let frame = s.frames[fi_idx];
        for i in frame.locals_count {
            s.locals[frame.locals_base+i].lo = s.fast_regs[i];
            if s.locals[frame.locals_base+i].kind == wtype::ValKind.V128 {
                s.locals[frame.locals_base+i].hi = s.fast_regs[i+VHI];
            }
        }
    }
    if lowered {
        s.frames[fi_idx].ip = end_ip+1;
    } else {
        // block / loop / try_table
        s.frames[fi_idx].label_capacity = retained_capacity(s.frames[fi_idx].label_capacity,s.labels.len-s.frames[fi_idx].labels_base);
        let pn, rn = block_param_result_counts(eng, mod_id, eng.pool.insns[ip]);
        let h = s.stack.len - pn;
        let arity = if op == 0x03 { pn } else { rn };
        let target = if op == 0x03 { ip } else { end_ip };
        s.labels.push(LabelFrame {
            opcode: op,
            stack_height: h,
            arity: arity,
            target_ip: target,
            open_ip: ip,
        });
    }
    return step_err;
}

fn run_active_frames<H>(eng: Engine&, s: Store&, start_stack: i64, start_frames: i64, start_locals: i64, start_labels: i64) -> RunOutcome {
    var yield = HostYield {};
    var event = RunOutcome {};
    loop {
        let out = step_active_frames(eng, s, start_stack, start_frames, start_locals, start_labels, yield, event);
        if yield.kind == HostYieldKind.None { return out; }
        if yield.kind == HostYieldKind.Interrupt || yield.kind == HostYieldKind.FastInterrupt {
            let signal = H(HOST_INTERRUPT, 0 as u32);
            if signal.kind != OutcomeKind.Returned {
                return fail_with_outcome(s, signal, start_stack, start_frames, start_locals, start_labels);
            }
            event = signal;
        } else {
            let saved, trace_base, err = call_host_begin(eng, s, yield.fi, yield.base, yield.allow_suspend);
            if !wtype::err_is_ok(err) {
                event = stack_result(err);
            } else {
                let reply = H(yield.fi.host_kind, yield.fi.host_id);
                event = call_host_end(eng, s, yield.fi, yield.base, yield.allow_suspend, saved, trace_base, reply);
            }
        }
    }
}

fn exec_float_conv(s: Store&, op: u16) -> wtype::Error {
    var step_err = wtype::err_ok();
    if op >= 0x5B && op <= 0x60 {
        let b = binary::f32_of_bits(wtype::val_as_f32_bits(s.stack.pop()));
        let a = binary::f32_of_bits(wtype::val_as_f32_bits(s.stack.pop()));
        var r = false;
        if op == 0x5B { r = a == b; }
        else if op == 0x5C { r = a != b; }
        else if op == 0x5D { r = a < b; }
        else if op == 0x5E { r = a > b; }
        else if op == 0x5F { r = a <= b; }
        else { r = a >= b; }
        s.stack.push(wtype::val_u32(if r { 1 } else { 0 }));
    } else if op >= 0x61 && op <= 0x66 {
        let b = binary::f64_of_bits(wtype::val_as_f64_bits(s.stack.pop()));
        let a = binary::f64_of_bits(wtype::val_as_f64_bits(s.stack.pop()));
        var r = false;
        if op == 0x61 { r = a == b; }
        else if op == 0x62 { r = a != b; }
        else if op == 0x63 { r = a < b; }
        else if op == 0x64 { r = a > b; }
        else if op == 0x65 { r = a <= b; }
        else { r = a >= b; }
        s.stack.push(wtype::val_u32(if r { 1 } else { 0 }));
    } else if op >= 0x8B && op <= 0x98 {
        if op <= 0x91 {
            let ab = wtype::val_as_f32_bits(s.stack.pop());
            var rb = ab;
            if op == 0x8B { rb = ab & 0x7FFFFFFF; }
            else if op == 0x8C { rb = ab ^ 0x80000000; }
            else if op == 0x8D { rb = if f32_is_nan_bits(ab) { f32_quiet_nan(ab) } else { binary::bits_of_f32(ceil(binary::f32_of_bits(ab))) }; }
            else if op == 0x8E { rb = if f32_is_nan_bits(ab) { f32_quiet_nan(ab) } else { binary::bits_of_f32(floor(binary::f32_of_bits(ab))) }; }
            else if op == 0x8F { rb = if f32_is_nan_bits(ab) { f32_quiet_nan(ab) } else { binary::bits_of_f32(trunc(binary::f32_of_bits(ab))) }; }
            else if op == 0x90 { rb = f32_nearest_bits(ab); }
            else { rb = binary::bits_of_f32(sqrt(binary::f32_of_bits(ab))); }
            s.stack.push(wtype::val_f32_bits(rb));
        } else {
            let bb = wtype::val_as_f32_bits(s.stack.pop());
            let ab = wtype::val_as_f32_bits(s.stack.pop());
            var rb: u32 = 0;
            if op == 0x92 { rb = binary::bits_of_f32(binary::f32_of_bits(ab) + binary::f32_of_bits(bb)); }
            else if op == 0x93 { rb = binary::bits_of_f32(binary::f32_of_bits(ab) - binary::f32_of_bits(bb)); }
            else if op == 0x94 { rb = binary::bits_of_f32(binary::f32_of_bits(ab) * binary::f32_of_bits(bb)); }
            else if op == 0x95 { rb = binary::bits_of_f32(binary::f32_of_bits(ab) / binary::f32_of_bits(bb)); }
            else if op == 0x96 { rb = f32_min_bits(ab, bb); }
            else if op == 0x97 { rb = f32_max_bits(ab, bb); }
            else { rb = (ab & 0x7FFFFFFF) | (bb & 0x80000000); }
            s.stack.push(wtype::val_f32_bits(rb));
        }
    } else if op >= 0x99 && op <= 0xA6 {
        if op <= 0x9F {
            let ab = wtype::val_as_f64_bits(s.stack.pop());
            var rb = ab;
            if op == 0x99 { rb = ab & 0x7FFFFFFFFFFFFFFF; }
            else if op == 0x9A { rb = ab ^ 0x8000000000000000; }
            else if op == 0x9B { rb = if f64_is_nan_bits(ab) { f64_quiet_nan(ab) } else { binary::bits_of_f64(ceil(binary::f64_of_bits(ab))) }; }
            else if op == 0x9C { rb = if f64_is_nan_bits(ab) { f64_quiet_nan(ab) } else { binary::bits_of_f64(floor(binary::f64_of_bits(ab))) }; }
            else if op == 0x9D { rb = if f64_is_nan_bits(ab) { f64_quiet_nan(ab) } else { binary::bits_of_f64(trunc(binary::f64_of_bits(ab))) }; }
            else if op == 0x9E { rb = f64_nearest_bits(ab); }
            else { rb = binary::bits_of_f64(sqrt(binary::f64_of_bits(ab))); }
            s.stack.push(wtype::val_f64_bits(rb));
        } else {
            let bb = wtype::val_as_f64_bits(s.stack.pop());
            let ab = wtype::val_as_f64_bits(s.stack.pop());
            var rb: u64 = 0;
            if op == 0xA0 { rb = binary::bits_of_f64(binary::f64_of_bits(ab) + binary::f64_of_bits(bb)); }
            else if op == 0xA1 { rb = binary::bits_of_f64(binary::f64_of_bits(ab) - binary::f64_of_bits(bb)); }
            else if op == 0xA2 { rb = binary::bits_of_f64(binary::f64_of_bits(ab) * binary::f64_of_bits(bb)); }
            else if op == 0xA3 { rb = binary::bits_of_f64(binary::f64_of_bits(ab) / binary::f64_of_bits(bb)); }
            else if op == 0xA4 { rb = f64_min_bits(ab, bb); }
            else if op == 0xA5 { rb = f64_max_bits(ab, bb); }
            else { rb = (ab & 0x7FFFFFFFFFFFFFFF) | (bb & 0x8000000000000000); }
            s.stack.push(wtype::val_f64_bits(rb));
        }
    } else {
        let v = s.stack.pop();
        if op == 0xA7 { s.stack.push(wtype::val_u32(wtype::val_as_u64(v) as! u32)); }
        else if op == 0xA8 { let r, e = i32_trunc_f32_s(wtype::val_as_f32_bits(v)); step_err = e; if wtype::err_is_ok(e) { s.stack.push(wtype::val_i32(r)); } }
        else if op == 0xA9 { let r, e = i32_trunc_f32_u(wtype::val_as_f32_bits(v)); step_err = e; if wtype::err_is_ok(e) { s.stack.push(wtype::val_u32(r)); } }
        else if op == 0xAA { let r, e = i32_trunc_f64_s(wtype::val_as_f64_bits(v)); step_err = e; if wtype::err_is_ok(e) { s.stack.push(wtype::val_i32(r)); } }
        else if op == 0xAB { let r, e = i32_trunc_f64_u(wtype::val_as_f64_bits(v)); step_err = e; if wtype::err_is_ok(e) { s.stack.push(wtype::val_u32(r)); } }
        else if op == 0xAC { s.stack.push(wtype::val_i64(wtype::val_as_i32(v))); }
        else if op == 0xAD { s.stack.push(wtype::val_u64(wtype::val_as_u32(v))); }
        else if op == 0xAE { let r, e = i64_trunc_f32_s(wtype::val_as_f32_bits(v)); step_err = e; if wtype::err_is_ok(e) { s.stack.push(wtype::val_i64(r)); } }
        else if op == 0xAF { let r, e = i64_trunc_f32_u(wtype::val_as_f32_bits(v)); step_err = e; if wtype::err_is_ok(e) { s.stack.push(wtype::val_u64(r)); } }
        else if op == 0xB0 { let r, e = i64_trunc_f64_s(wtype::val_as_f64_bits(v)); step_err = e; if wtype::err_is_ok(e) { s.stack.push(wtype::val_i64(r)); } }
        else if op == 0xB1 { let r, e = i64_trunc_f64_u(wtype::val_as_f64_bits(v)); step_err = e; if wtype::err_is_ok(e) { s.stack.push(wtype::val_u64(r)); } }
        else if op == 0xB2 { s.stack.push(wtype::val_f32_bits(binary::bits_of_f32(wtype::val_as_i32(v) as! f32))); }
        else if op == 0xB3 { s.stack.push(wtype::val_f32_bits(binary::bits_of_f32(wtype::val_as_u32(v) as! f32))); }
        else if op == 0xB4 { s.stack.push(wtype::val_f32_bits(binary::bits_of_f32(wtype::val_as_i64(v) as! f32))); }
        else if op == 0xB5 { s.stack.push(wtype::val_f32_bits(binary::bits_of_f32(wtype::val_as_u64(v) as! f32))); }
        else if op == 0xB6 { s.stack.push(wtype::val_f32_bits(binary::bits_of_f32(binary::f64_of_bits(wtype::val_as_f64_bits(v)) as! f32))); }
        else if op == 0xB7 { let f: f64 = wtype::val_as_i32(v); s.stack.push(wtype::val_f64_bits(binary::bits_of_f64(f))); }
        else if op == 0xB8 { let f: f64 = wtype::val_as_u32(v); s.stack.push(wtype::val_f64_bits(binary::bits_of_f64(f))); }
        else if op == 0xB9 { let f: f64 = wtype::val_as_i64(v); s.stack.push(wtype::val_f64_bits(binary::bits_of_f64(f))); }
        else if op == 0xBA { let f: f64 = wtype::val_as_u64(v); s.stack.push(wtype::val_f64_bits(binary::bits_of_f64(f))); }
        else if op == 0xBB { let f: f64 = binary::f32_of_bits(wtype::val_as_f32_bits(v)); s.stack.push(wtype::val_f64_bits(binary::bits_of_f64(f))); }
        else if op == 0xBC { s.stack.push(wtype::val_u32(wtype::val_as_f32_bits(v))); }
        else if op == 0xBD { s.stack.push(wtype::val_u64(wtype::val_as_f64_bits(v))); }
        else if op == 0xBE { s.stack.push(wtype::val_f32_bits(wtype::val_as_u32(v))); }
        else if op == 0xBF { s.stack.push(wtype::val_f64_bits(wtype::val_as_u64(v))); }
        else if op == 0xC0 { s.stack.push(wtype::val_i32((wtype::val_as_u32(v) as! i8))); }
        else if op == 0xC1 { s.stack.push(wtype::val_i32((wtype::val_as_u32(v) as! i16))); }
        else if op == 0xC2 { s.stack.push(wtype::val_i64((wtype::val_as_u64(v) as! i8))); }
        else if op == 0xC3 { s.stack.push(wtype::val_i64((wtype::val_as_u64(v) as! i16))); }
        else { s.stack.push(wtype::val_i64((wtype::val_as_u64(v) as! i32))); }
    }
    return step_err;
}

fn exec_atomics(s: Store&, inst_id: i64, ins: wdec::Instruction) -> bool, wtype::Error {
    var step_err = wtype::err_ok();
    let sub = ins.opcode & 0xFF;
    if sub == 3 {
        let _ = view_io(12,0,0,0);
        return false, step_err;
    }
    let mem_addr = store_inst_mem(s, inst_id, ins.b);
    let is64 = s.mems[mem_addr].ty.index_type == wtype::IndexType.I64;
    if sub == 0 {
        let count = wtype::val_as_u32(s.stack.pop());
        let bv = s.stack.pop();
        let base: u64 = if is64 { wtype::val_as_u64(bv) } else { wtype::val_as_u32(bv) };
        let ea, ok = mem_effective_addr(base, ins.u64_val, is64);
        let access = check_atomic_range(s, mem_addr, ea, ok, 4, sub);
        if !wtype::err_is_ok(access) { return false, access; }
        if s.mems[mem_addr].concurrent {
            let n = view_wait(s.mems[mem_addr].view_base,ea,0,count,0);
            if n < 0 { return false, wtype::err_new(wtype::ErrorKind.Host,"atomic notification failed"); }
            s.stack.push(wtype::val_u32(n as u32));
        } else {
            var woken: u32 = 0;
            for i in s.waiters.len {
                if woken == count { break; }
                let w = s.waiters[i];
                if w.blocked && w.memory == mem_addr && w.address == ea {
                    s.waiters[i].blocked = false;
                    if w.deadline >= 0 && clock_ns() >= w.deadline {
                        s.waiters[i].result = 2;
                    } else {
                        s.waiters[i].result = 0;
                        woken += 1;
                    }
                }
            }
            s.stack.push(wtype::val_u32(woken));
        }
    } else if sub == 1 || sub == 2 {
        let timeout = wtype::val_as_u64(s.stack.pop()) as! i64;
        let exp = s.stack.pop();
        let bv = s.stack.pop();
        let base: u64 = if is64 { wtype::val_as_u64(bv) } else { wtype::val_as_u32(bv) };
        let ea, ok = mem_effective_addr(base, ins.u64_val, is64);
        let width: u64 = if sub == 1 { 4 } else { 8 };
        let access = check_atomic_range(s, mem_addr, ea, ok, width, sub);
        if !wtype::err_is_ok(access) { return false, access; }
        if s.mems[mem_addr].concurrent {
            let value: u64 = if sub == 1 { wtype::val_as_u32(exp) } else { wtype::val_as_u64(exp) };
            var limit = timeout;
            var interrupt = false;
            if s.epoch_deadline >= 0 {
                let left = s.epoch_deadline-clock_ns();
                if timeout < 0 || timeout >= left {
                    limit = if left > 0 { left } else { 0 };
                    interrupt = true;
                }
            }
            let base = s.mems[mem_addr].view_base;
            let rc = if s.group_interrupt == 0 { view_wait(base,ea,width,value,limit) }
                else { view_group_wait(base,ea,width,value,limit,s.group_interrupt) };
            if rc == -125 {
                step_err = wtype::err_new(wtype::ErrorKind.ResourceLimit,"execution cancelled during atomic wait");
            } else if rc == 2 && interrupt {
                step_err = wtype::err_new(wtype::ErrorKind.ResourceLimit,"execution interrupted");
            } else if rc < 0 {
                step_err = wtype::err_new(wtype::ErrorKind.Host,"atomic wait failed");
            } else { s.stack.push(wtype::val_u32(rc as u32)); }
        } else {
            var equal = false;
            if sub == 1 {
                let cur, _ = mem_load_u32(s, mem_addr, ea);
                equal = cur == wtype::val_as_u32(exp);
            } else {
                let cur, _ = mem_load_u64(s, mem_addr, ea);
                equal = cur == wtype::val_as_u64(exp);
            }
            if !equal { s.stack.push(wtype::val_u32(1)); }
            else if timeout == 0 { s.stack.push(wtype::val_u32(2)); }
            else if s.quantum > 0 && !s.poll_interrupt {
                var deadline: i64 = -1;
                let now = clock_ns();
                if timeout > 0 && timeout <= 0x7fffffffffffffff - now { deadline = now + timeout; }
                s.waiters[s.scope] = AtomicWaiter { blocked: true, memory: mem_addr, address: ea, deadline: deadline, .. };
                return true, step_err;
            } else if s.epoch_deadline >= 0 && (timeout < 0 || timeout >= s.epoch_deadline-clock_ns()) {
                let left = s.epoch_deadline-clock_ns();
                if left > 0 { sleep_ms((left-1)/1000000+1); }
                step_err = wtype::err_new(wtype::ErrorKind.ResourceLimit,"execution interrupted");
            } else if timeout < 0 {
                step_err = wtype::err_new(wtype::ErrorKind.Host, "indefinite atomic wait requires a worker scheduler");
            } else {
                sleep_ms(timeout / 1000000 + (if timeout % 1000000 == 0 { 0 } else { 1 }));
                s.stack.push(wtype::val_u32(2));
            }
        }
    } else {
        var grp: u32 = 0;
        var kind: u32 = 0;
        if sub >= 16 && sub <= 22 { kind = 0; grp = sub - 16; }
        else if sub >= 23 && sub <= 29 { kind = 1; grp = sub - 23; }
        else if sub >= 30 && sub <= 71 { kind = 2 + (sub - 30) / 7; grp = (sub - 30) % 7; }
        else { kind = 8; grp = sub - 72; }
        let is_i64_res = grp == 1 || grp >= 4;
        var width: u64 = 4;
        if grp == 1 { width = 8; }
        else if grp == 2 || grp == 4 { width = 1; }
        else if grp == 3 || grp == 5 { width = 2; }
        var arg2: u64 = 0;
        var arg1: u64 = 0;
        if kind == 8 { arg2 = s.stack.pop().lo; arg1 = s.stack.pop().lo; }
        else if kind >= 1 { arg1 = s.stack.pop().lo; }
        let bv = s.stack.pop();
        let base: u64 = if is64 { wtype::val_as_u64(bv) } else { wtype::val_as_u32(bv) };
        let ea, ok = mem_effective_addr(base, ins.u64_val, is64);
        let access = check_atomic_range(s, mem_addr, ea, ok, width, sub);
        if !wtype::err_is_ok(access) { return false, access; }
        if s.mems[mem_addr].view_base != 0 {
            let old = view_atomic(s.mems[mem_addr].view_base,ea,width,kind,arg1,arg2);
            if kind != 1 {
                s.stack.push(if is_i64_res { wtype::val_u64(old) } else { wtype::val_u32(old as! u32) });
            }
        } else {
            var old: u64 = 0;
            if width == 1 { let v, _ = mem_load_u8(s, mem_addr, ea); old = v; }
            else if width == 2 { let v, _ = mem_load_u16(s, mem_addr, ea); old = v; }
            else if width == 4 { let v, _ = mem_load_u32(s, mem_addr, ea); old = v; }
            else { let v, _ = mem_load_u64(s, mem_addr, ea); old = v; }
            if kind == 0 {
                s.stack.push(if is_i64_res { wtype::val_u64(old) } else { wtype::val_u32(old as! u32) });
            } else {
                var nw: u64 = arg1;
                if kind == 2 { nw = old + arg1; }
                else if kind == 3 { nw = old - arg1; }
                else if kind == 4 { nw = old & arg1; }
                else if kind == 5 { nw = old | arg1; }
                else if kind == 6 { nw = old ^ arg1; }
                else if kind == 8 {
                    let mask: u64 = if width == 1 { 0xFF } else if width == 2 { 0xFFFF } else if width == 4 { 0xFFFFFFFF } else { 0xFFFFFFFFFFFFFFFF };
                    nw = if (old & mask) == (arg1 & mask) { arg2 } else { old };
                }
                if width == 1 { let _ = mem_store_u8(s, mem_addr, ea, nw as! u8); }
                else if width == 2 { let _ = mem_store_u16(s, mem_addr, ea, nw as! u16); }
                else if width == 4 { let _ = mem_store_u32(s, mem_addr, ea, nw as! u32); }
                else { let _ = mem_store_u64(s, mem_addr, ea, nw); }
                if kind >= 2 {
                    s.stack.push(if is_i64_res { wtype::val_u64(old) } else { wtype::val_u32(old as! u32) });
                }
            }
        }
    }
    return false, step_err;
}

fn exec_cont_ops(eng: Engine&, s: Store&, fi_idx: i64, ip: i64, mod_id: i64, inst_id: i64, ins: wdec::Instruction,
                 start_stack: i64, start_frames: i64, tail: LoweredOp, caps: CaptureCaps&, quantum: i64, remaining: i64,
                 yield: HostYield&) -> bool, RunOutcome, wtype::Error {
    let op = ins.opcode;
    var step_err = wtype::err_ok();
    if op == 0xE0 {
        let sig = eng_subtype(eng,mod_id,eng_subtype(eng,mod_id,ins.a).cont_func);
        let header = continuation_header(sig.len1+sig.len2);
        let fn_ref = s.stack.pop().ref_val;
        if fn_ref.kind == wtype::RefKind.Null {
            step_err = wtype::err_trap(wtype::TrapCode.NullReference, "null function reference");
        } else if !continuation_fits(s,header) {
            step_err = wtype::err_new(wtype::ErrorKind.ResourceLimit, "continuation byte budget");
        } else {
            let c = ContRec { header_bytes: header, func_addr: fn_ref.idx, mod_id: mod_id, type_idx: ins.a, .. };
            let empty: wtype::Value[>..] = [];
            let idx, err = reserve_continuation(s, c, empty, empty);
            step_err = err;
            if wtype::err_is_ok(err) { s.stack.push(continuation_ref(s, idx, ins.a)); }
        }
    } else if op == 0xE1 {
        let cref = s.stack.pop().ref_val;
        step_err = continuation_ready(s, cref);
        if wtype::err_is_ok(step_err) {
            let src = eng_subtype(eng, mod_id, eng_subtype(eng, mod_id, ins.a).cont_func);
            let dst = eng_subtype(eng, mod_id, eng_subtype(eng, mod_id, ins.b).cont_func);
            let n = src.len1 - dst.len1;
            let header = continuation_header(dst.len1+dst.len2);
            let additional = header + 32*(s.conts[cref.idx].bound_capacity + 2*n);
            if !continuation_fits(s,additional) {
                step_err = wtype::err_new(wtype::ErrorKind.ResourceLimit, "continuation byte budget");
            } else {
                prepare_continuation_storage(s,additional);
                var c = s.conts[cref.idx];
                c.header_bytes = header;
                c.bound_capacity = retained_capacity(c.bound_capacity,c.bound_len+n);
                let old = s.gc_objs[c.gc_slot];
                let previous = c.bound_start;
                let prior_len = c.bound_len;
                c.mod_id = mod_id;
                c.type_idx = ins.b;
                c.synthetic = false;
                c.bound_start = s.cont_vals.len;
                c.bound_len += n;
                let idx, err = reserve_continuation(s, c, s.gc_vals[old.fields_start..old.fields_start + old.fields_len],
                                                   s.stack[s.stack.len - n..]);
                step_err = err;
                if wtype::err_is_ok(err) {
                    for k in prior_len { s.cont_vals.push(s.cont_vals[previous + k]); }
                    for k in s.stack.len - n..s.stack.len { s.cont_vals.push(s.stack[k]); }
                    s.stack.resize(s.stack.len - n, wtype::Value {});
                    consume_continuation(s,cref.idx);
                    s.stack.push(continuation_ref(s, idx, ins.b));
                }
            }
        }
    } else if op == 0xE2 || op == 0xE6 {
        let switching = op == 0xE6;
        let tag = store_inst_tag(s, inst_id, if switching { ins.b } else { ins.a });
        let tg = s.tags[tag];
        let payload = if switching { 0 } else { tag_signature(eng, tg).len1 };
        let first, depth = find_prompt(eng, s, start_frames, tag, switching);
        if switching { step_err = continuation_ready(s, s.stack[s.stack.len - 1].ref_val); }
        if wtype::err_is_ok(step_err) && first < 0 {
            if switching { s.frames[fi_idx].ip = ip; }
            let idx, e = capture_unhandled(eng, s, start_frames, payload, tg, switching, caps);
            step_err = e;
            if wtype::err_is_ok(e) {
                let start = s.last_results.len;
                let token = continuation_ref(s, idx, 0);
                publish_value(s, token);
                for k in start_stack..s.stack.len { publish_value(s, s.stack[k]); s.last_results.push(s.stack[k]); }
                s.stack.resize(start_stack, wtype::Value {});
                return true, RunOutcome { kind: OutcomeKind.Suspended, results_start: start, results_len: payload,
                    tag: handle(s, wtype::ExternalKind.Tag, tag), continuation: token.ref_val, .. }, step_err;
            }
        } else if wtype::err_is_ok(step_err) && switching {
            let peer = s.stack.pop().ref_val;
            let ft = eng_subtype(eng, mod_id, eng_subtype(eng, mod_id, ins.a).cont_func);
            let ty = eng.pool.val_types[ft.start1 + ft.len1 - 1].ref_type.heap.idx;
            let resume_ip = s.frames[first].resume_ins_ip;
            let idx, e = capture_segment(eng,s,first,ft.len1-1,mod_id,ty,caps);
            step_err = e;
            if wtype::err_is_ok(e) {
                s.stack.push(continuation_ref(s, idx, ty));
                step_err = install_segment_step(eng, s, peer.idx, resume_ip, ft.len1, false, yield);
                if wtype::err_is_ok(step_err) && yield.kind == HostYieldKind.ContCall {
                    yield.tail = tail;
                    yield.fast_fi_idx = fi_idx;
                    yield.caps = caps;
                    yield.quantum = quantum;
                    yield.remaining = remaining;
                    return true, RunOutcome {}, step_err;
                }
                yield.kind = HostYieldKind.None;
            }
        } else if wtype::err_is_ok(step_err) {
            let ty = handler_type(eng, s, first, depth);
            let idx, e = capture_segment(eng,s,first,payload,s.frames[first-1].mod_id,ty,caps);
            step_err = e;
            if wtype::err_is_ok(e) {
                s.stack.push(continuation_ref(s, idx, ty));
                do_branch(s, first - 1, depth);
            }
        }
    } else {
        let cref = s.stack.pop().ref_val;
        step_err = continuation_ready(s, cref);
        if wtype::err_is_ok(step_err) {
            var n: i64 = 0;
            var exn: u32 = 0;
            if op == 0xE3 {
                n = eng_subtype(eng, mod_id, eng_subtype(eng, mod_id, ins.a).cont_func).len1;
            } else if op == 0xE4 {
                let idx, err = exception_from_stack(eng, s, mod_id, store_inst_tag(s, inst_id, ins.b));
                exn = idx;
                step_err = err;
            } else {
                let rv = s.stack.pop().ref_val;
                if rv.kind == wtype::RefKind.Null {
                    step_err = wtype::err_trap(wtype::TrapCode.NullReference, "null exception reference");
                }
                exn = rv.idx;
            }
            if wtype::err_is_ok(step_err) {
                var prompts: i64 = 1;
                for j in start_frames..s.frames.len { if s.frames[j].is_cont_root { prompts += 1; } }
                caps.prompts = retained_capacity(caps.prompts,prompts);
                step_err = install_segment_step(eng, s, cref.idx, ip, n, op != 0xE3, yield);
                if wtype::err_is_ok(step_err) && yield.kind == HostYieldKind.ContCall {
                    if op != 0xE3 {
                        yield.kind = HostYieldKind.ContThrow;
                        yield.exn = exn;
                    }
                    yield.tail = tail;
                    yield.fast_fi_idx = fi_idx;
                    yield.caps = caps;
                    yield.quantum = quantum;
                    yield.remaining = remaining;
                    return true, RunOutcome {}, step_err;
                }
                yield.kind = HostYieldKind.None;
                if wtype::err_is_ok(step_err) && op != 0xE3 && !unwind_exception(eng, s, exn, start_frames) {
                    return true, publish_exception(s, exn), step_err;
                }
            }
        }
    }
    return false, RunOutcome {}, step_err;
}

fn step_active_frames(eng: Engine&, s: Store&, start_stack: i64, start_frames: i64, start_locals: i64, start_labels: i64,
                      yield: HostYield&, event: RunOutcome&) -> RunOutcome {
    let resume_kind = yield.kind;
    yield.kind = HostYieldKind.None;
    var caps = CaptureCaps {};
    var quantum = execution_quantum(s);
    var remaining = quantum;
    var skip_quantum = false;
    if resume_kind == HostYieldKind.None {
        if s.frames.len > start_frames { caps = s.frames[start_frames].paused_caps; }
    } else {
        caps = yield.caps;
        quantum = yield.quantum;
        remaining = yield.remaining;
        if resume_kind == HostYieldKind.Interrupt {
            quantum = execution_quantum(s);
            remaining = quantum - 1;
            skip_quantum = true;
            event = RunOutcome {};
        } else if resume_kind == HostYieldKind.FastInterrupt {
            var cursor = FastCursor { ip: yield.fast_ip, fp: yield.fast_fp, csp: yield.fast_csp };
            let fo, lowered = fast_step_until_interrupt(eng, s, yield.fast_inst_id, yield.fast_bi, cursor, yield.fast_wide);
            if fo.kind == OutcomeKind.Paused {
                yield.kind = HostYieldKind.FastInterrupt;
                yield.fast_ip = cursor.ip;
                yield.fast_fp = cursor.fp;
                yield.fast_csp = cursor.csp;
                return fo;
            }
            let step_err = finish_fast_loop(eng, s, yield.fast_fi_idx, yield.fast_orig_ip, yield.fast_end_ip,
                                            yield.fast_mod_id, yield.fast_op, fo, lowered, true);
            if yield.tail.form != 0 && wtype::err_is_ok(step_err) { finish_group(s, yield.fast_fi_idx, yield.tail); }
            if !wtype::err_is_ok(step_err) {
                return fail_frames(s, step_err, start_stack, start_frames, start_locals, start_labels);
            }
            event = RunOutcome {};
        } else {
            var step_err = event.err;
            if resume_kind == HostYieldKind.Call && yield.check_pause && s.pause_after_host {
                s.pause_after_host = false;
                if event.kind == OutcomeKind.Returned && wtype::err_is_ok(step_err) {
                    return pause_invocation(s, start_frames, caps);
                }
            }
            if resume_kind == HostYieldKind.ContThrow && wtype::err_is_ok(step_err) && !unwind_exception(eng, s, yield.exn, start_frames) {
                return publish_exception(s, yield.exn);
            }
            if yield.tail.form != 0 && wtype::err_is_ok(step_err) { finish_group(s, yield.fast_fi_idx, yield.tail); }
            if event.kind == OutcomeKind.Exception {
                if !unwind_exception(eng, s, event.exception.idx, start_frames) { return publish_exception(s, event.exception.idx); }
                event.kind = OutcomeKind.Returned;
            } else if event.kind == OutcomeKind.Suspended {
                return fail_with_outcome(s, event, start_stack, start_frames, start_locals, start_labels);
            }
            if !wtype::err_is_ok(step_err) {
                return fail_frames(s, step_err, start_stack, start_frames, start_locals, start_labels);
            }
            event = RunOutcome {};
        }
    }
    while s.frames.len > start_frames {
        if skip_quantum {
            skip_quantum = false;
        } else {
            if s.stack.len-start_stack > caps.operands { caps.operands = retained_capacity(caps.operands,s.stack.len-start_stack); }
            if s.frames.len-start_frames > caps.frames { caps.frames = retained_capacity(caps.frames,s.frames.len-start_frames); }
            if quantum > 0 {
                if remaining == 0 {
                    if store_is_cancelled(s) { s.cancelled = true; }
                    else if s.quantum > 0 {
                        if !s.poll_interrupt { return pause_invocation(s,start_frames,caps); }
                        yield.kind = HostYieldKind.Interrupt;
                        yield.caps = caps;
                        yield.quantum = quantum;
                        yield.remaining = remaining;
                        return RunOutcome {};
                    }
                    remaining = quantum;
                }
                remaining -= 1;
            }
        }
        if s.wasi_exited || s.cancelled {
            s.frames.resize(start_frames, CallFrame {});
            s.locals.resize(start_locals, wtype::Value {});
            s.labels.resize(start_labels, LabelFrame {});
            s.stack.resize(start_stack, wtype::Value {});
            if s.cancelled {
                return RunOutcome { kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.ResourceLimit, "execution cancelled"), .. };
            }
            return RunOutcome { kind: OutcomeKind.Returned, results_start: s.last_results.len, results_len: 0, .. };
        }
        if s.fuel_active {
            if s.fuel_remaining == 0 {
                s.frames.resize(start_frames, CallFrame {});
                s.locals.resize(start_locals, wtype::Value {});
                s.labels.resize(start_labels, LabelFrame {});
                s.stack.resize(start_stack, wtype::Value {});
                return RunOutcome {
                    kind: OutcomeKind.Error,
                    err: wtype::err_new(wtype::ErrorKind.ResourceLimit, "fuel exhausted"),
                    ..
                };
            }
            s.fuel_remaining -= 1;
        }
        if s.stack.len > s.limits.max_stack_height {
            s.frames.resize(start_frames, CallFrame {});
            s.locals.resize(start_locals, wtype::Value {});
            s.labels.resize(start_labels, LabelFrame {});
            s.stack.resize(start_stack, wtype::Value {});
            return RunOutcome {
                kind: OutcomeKind.Error,
                err: wtype::err_new(wtype::ErrorKind.ResourceLimit, "operand stack limit"),
                ..
            };
        }

        if s.cursor_request.pending {
            let err = materialization_boundary(eng,s,start_stack,start_frames,start_locals,start_labels);
            if !wtype::err_is_ok(err) {
                s.frames.resize(start_frames,CallFrame {});
                s.locals.resize(start_locals,wtype::Value {});
                s.labels.resize(start_labels,LabelFrame {});
                s.stack.resize(start_stack,wtype::Value {});
                return RunOutcome { kind: OutcomeKind.Error, err: err, .. };
            }
        }
        let fi_idx = s.frames.len - 1;
        if s.frames[fi_idx].fast_return >= 0 {
            let frame = s.frames[fi_idx];
            s.frames[fi_idx].fast_return = -1;
            if quantum == 0 && !s.budget_active && !s.fuel_active && !s.cursor_request.pending && s.perf == null {
                let prev_frames = s.frames.len - 1;
                let resumed,err = resume_fast_caller(eng,s,frame);
                if !wtype::err_is_ok(err) { return fail_frames(s,err,start_stack,start_frames,start_locals,start_labels); }
                if resumed {
                    if s.frames.len > prev_frames {
                        caps.frames = grow_frame_cap(caps.frames,prev_frames-start_frames,s.frames.len-start_frames);
                    }
                    continue;
                }
            }
        }
        var tail = LoweredOp {};
        var step_err = wtype::err_ok();
        if quantum == 0 && !s.budget_active && !s.cursor_request.pending && s.perf == null && s.frames[fi_idx].entry_ip >= 0 {
            if s.frames[fi_idx].ip == s.frames[fi_idx].entry_ip &&
                eng.fast_fns[frame_body(eng,s,s.frames[fi_idx])].has_entry_tail {
                run_tail_blocks(eng,s,fi_idx,start_stack,caps.operands);
            }
            if !s.fuel_active {
                step_err = run_operands(eng,s,fi_idx,start_stack,caps.operands);
                if s.stack.len > s.limits.max_stack_height { continue; }
            } else {
                let group = warm_op(eng,s,fi_idx);
                if group.form != 0 {
                    if begin_group(s,fi_idx,group) { tail = group; }
                    caps.operands = retained_capacity(caps.operands,s.stack.len-start_stack);
                }
            }
        }
        let ip = s.frames[fi_idx].ip;
        let mod_id = s.frames[fi_idx].mod_id;
        let inst_id = s.frames[fi_idx].inst_id;
        let locs_base = s.frames[fi_idx].locals_base;
        let ins = eng.pool.insns[ip];
        let op = ins.opcode;
        s.frames[fi_idx].ip = ip + 1;
        let counters = s.perf;
        if counters {
            record_dispatch(counters, ins);
            record_opcode(s, op);
        }

        // All branches to a loop land immediately after its opener.
        // Test the destination, including initial fallthrough, once.
        if s.budget_active {
            let entry = ip == s.frames[fi_idx].entry_ip;
            if entry || (ip > 0 && eng.pool.insns[ip-1].opcode == 0x03) {
                step_err = charge_block(eng,s,mod_id,ip,s.frames[fi_idx].end_ip,entry,s.frames[fi_idx].arity);
            } else if s.budget.has_fuel && ip > 0 && eng.pool.insns[ip-1].opcode == 0x0d {
                // A rotated loop pays on fallthrough past its exit guard.
                let cost = eng.block_costs.get(ip as u64);
                if cost { step_err = charge(s,cost); }
            } else if s.epoch_deadline >= 0 && (ip & 255) == 0 { step_err = charge(s,0); }
        }
        if !wtype::err_is_ok(step_err) {
            // Budget errors and batched memory traps both unwind below.
        } else if ((op >= 0x02 && op <= 0x04) || op == 0x1F) && remaining_labels(s) < 1 {
            step_err = wtype::err_new(wtype::ErrorKind.ResourceLimit, "active control labels limit");
        } else if op == 0x20 {
            // local.get
            s.stack.push(s.locals[locs_base + (ins.a as i64)]);
        } else if op == 0x21 {
            // local.set
            s.locals[locs_base + (ins.a as i64)] = s.stack.pop();
        } else if op == 0x22 {
            // local.tee
            let v = s.stack[s.stack.len - 1];
            s.locals[locs_base + (ins.a as i64)] = v;
        } else if op == 0x41 {
            s.stack.push(wtype::val_u32(ins.a));
        } else if op == 0x42 {
            s.stack.push(wtype::val_u64(ins.u64_val));
        } else if op == 0x43 {
            s.stack.push(wtype::val_f32_bits(ins.a));
        } else if op == 0x44 {
            s.stack.push(wtype::val_f64_bits(ins.u64_val));
        } else if op == 0x01 {
            // nop
        } else if op == 0x00 {
            // unreachable
            step_err = wtype::err_trap(wtype::TrapCode.Unreachable, "unreachable");
        } else if op == 0x02 || op == 0x03 || op == 0x1F {
            let bi = frame_body(eng,s,s.frames[fi_idx]);
            ensure_controls(eng,bi);
            let end_ip = control_end(eng,bi,ip);
            // Call-free inner loops can run between host calls without
            // losing the enclosing interpreter's locals or control stack.
            var lowered = false;
            var ran_fast = false;
            var loop_out = RunOutcome {};
            let loop_header = op == 0x03 || (op == 0x02 && eng.pool.insns[ip+1].opcode == 0x03);
            if loop_header && !s.cursor_request.pending && s.perf == null {
                let frame = s.frames[fi_idx];
                let entry = fast_prepare_loop(eng,s,frame,bi,ip,end_ip);
                if entry.ip >= 0 {
                    ran_fast = true;
                    if execution_quantum(s) == 0 {
                        loop_out,lowered = fast_unpolled(eng,s,frame.inst_id,entry);
                    } else {
                        var cursor = FastCursor { ip: entry.ip, .. };
                        loop_out,lowered = fast_step_until_interrupt(eng,s,frame.inst_id,entry.bi,cursor,entry.wide);
                        if loop_out.kind == OutcomeKind.Paused {
                            yield.kind = HostYieldKind.FastInterrupt;
                            yield.caps = caps;
                            yield.quantum = quantum;
                            yield.remaining = remaining;
                            yield.tail = tail;
                            yield.fast_fi_idx = fi_idx;
                            yield.fast_inst_id = frame.inst_id;
                            yield.fast_bi = entry.bi;
                            yield.fast_ip = cursor.ip;
                            yield.fast_fp = cursor.fp;
                            yield.fast_csp = cursor.csp;
                            yield.fast_wide = entry.wide;
                            yield.fast_orig_ip = ip;
                            yield.fast_end_ip = end_ip;
                            yield.fast_mod_id = mod_id;
                            yield.fast_op = op;
                            return loop_out;
                        }
                    }
                }
            }
            step_err = finish_fast_loop(eng, s, fi_idx, ip, end_ip, mod_id, op, loop_out, lowered, ran_fast);
        } else if op == 0x04 {
            let bi = frame_body(eng,s,s.frames[fi_idx]);
            ensure_controls(eng,bi);
            let pn,rn = block_param_result_counts(eng,mod_id,ins);
            enter_if(s,fi_idx,ip,pn,rn,control_else(eng,bi,ip),control_end(eng,bi,ip));
        } else if op == 0x05 {
            s.frames[fi_idx].ip = s.labels[s.labels.len-1].target_ip;
        } else if op == 0x0B {
            // end
            let f = s.frames[fi_idx];
            if s.labels.len - 1 == f.labels_base {
                pop_active_frame(s);
            } else {
                let closed = s.labels.pop();
                if counters {
                    let _,results = block_param_result_counts(eng,mod_id,eng.pool.insns[closed.open_ip]);
                    if results > 0 { counter_add(counters.branch_result_allocations,1); }
                }
            }
        } else if op == 0x0C {
            // br
            do_branch(s, fi_idx, ins.a);
        } else if op == 0x0D {
            // br_if
            let cond = wtype::val_as_u32(s.stack.pop());
            if cond != 0 {
                do_branch(s, fi_idx, ins.a);
            }
        } else if op == 0x0E {
            // br_table
            let idx = wtype::val_as_u32(s.stack.pop()) as i64;
            do_branch(s,fi_idx,table_depth(eng,ins,idx));
        } else if op == 0x0F {
            // return
            pop_active_frame(s);
        } else if op == 0x08 {
            // throw
            let tag_addr = store_inst_tag(s, inst_id, ins.a);
            let exn_idx, err = exception_from_stack(eng, s, mod_id, tag_addr);
            step_err = err;
            if wtype::err_is_ok(err) && !unwind_exception(eng, s, exn_idx, start_frames) {
                return publish_exception(s, exn_idx);
            }
        } else if op == 0x0A {
            // throw_ref
            let rv = s.stack.pop().ref_val;
            if rv.kind == wtype::RefKind.Null {
                step_err = wtype::err_trap(wtype::TrapCode.NullReference, "null exception reference");
            } else if !unwind_exception(eng, s, rv.idx, start_frames) {
                return publish_exception(s, rv.idx);
            }
        } else if op == 0x10 || op == 0x12 || op == 0x11 || op == 0x13 || op == 0x14 || op == 0x15 {
            // call / return_call / call_indirect / return_call_indirect / call_ref / return_call_ref
            let is_tail = op == 0x12 || op == 0x13 || op == 0x15;
            var callee_addr: u32 = 0;
            var call_ok = true;
            if op == 0x10 || op == 0x12 {
                callee_addr = store_inst_func(s, inst_id, ins.a);
            } else if op == 0x11 || op == 0x13 {
                let tbl_addr = store_inst_table(s, inst_id, ins.b);
                let tidx_val = s.stack.pop();
                let elem_idx: u64 = if s.tables[tbl_addr].ty.index_type == wtype::IndexType.I64 {
                    wtype::val_as_u64(tidx_val)
                } else {
                    wtype::val_as_u32(tidx_val)
                };
                let rv, et = table_get(s, tbl_addr, elem_idx);
                if !wtype::err_is_ok(et) {
                    step_err = et;
                    call_ok = false;
                } else if rv.kind == wtype::RefKind.Null {
                    step_err = wtype::err_trap(wtype::TrapCode.NullReference, "null indirect call");
                    call_ok = false;
                } else {
                    callee_addr = rv.idx;
                    let cfi = s.funcs[callee_addr];
                    if !func_inst_matches(eng, cfi, mod_id, ins.a) {
                        step_err = wtype::err_trap(wtype::TrapCode.IndirectCallTypeMismatch, "indirect call type mismatch");
                        call_ok = false;
                    }
                }
            } else {
                let rv = s.stack.pop().ref_val;
                if rv.kind == wtype::RefKind.Null {
                    step_err = wtype::err_trap(wtype::TrapCode.NullReference, "null call_ref");
                    call_ok = false;
                } else {
                    callee_addr = rv.idx;
                }
            }
            if call_ok {
                let cfi = s.funcs[callee_addr];
                let n_params = if cfi.is_host { cfi.host_params_len } else { eng_subtype(eng, cfi.mod_id, cfi.type_idx).len1 };
                let arg_start = s.stack.len - n_params;
                if counters && n_params > 0 { counter_add(counters.argument_allocations,1); }
                if is_tail {
                    // Replace current frame in O(1) stack space
                    let cur = s.frames.pop();
                    for k in 0..n_params {
                        s.stack[cur.stack_base + k] = s.stack[arg_start + k];
                    }
                    s.stack.resize(cur.stack_base + n_params, wtype::Value {});
                    s.locals.resize(cur.locals_base, wtype::Value {});
                    s.labels.resize(cur.labels_base, LabelFrame {});
                    if cfi.is_host {
                        yield.kind = HostYieldKind.Call;
                        yield.fi = cfi;
                        yield.base = cur.stack_base;
                        yield.allow_suspend = false;
                        yield.check_pause = true;
                        yield.tail = tail;
                        yield.fast_fi_idx = fi_idx;
                        yield.caps = caps;
                        yield.quantum = quantum;
                        yield.remaining = remaining;
                        return RunOutcome {};
                    } else {
                        step_err = push_guest_frame(eng, s, callee_addr, cur.stack_base);
                        if cur.is_cont_root && wtype::err_is_ok(step_err) {
                            set_prompt(s, fi_idx, cur.cont_idx, cur.resume_ins_ip);
                        }
                    }
                } else if cfi.is_host {
                    yield.kind = HostYieldKind.Call;
                    yield.fi = cfi;
                    yield.base = arg_start;
                    yield.allow_suspend = false;
                    yield.check_pause = true;
                    yield.tail = tail;
                    yield.fast_fi_idx = fi_idx;
                    yield.caps = caps;
                    yield.quantum = quantum;
                    yield.remaining = remaining;
                    return RunOutcome {};
                } else {
                    // A decoded caller can enter a closed register-compiled
                    // subtree, even through call_indirect or call_ref. Leave
                    // scheduling and observable source events to the dispatcher.
                    let bi = eng.modules[cfi.mod_id].bodies_start + cfi.local_idx;
                    var handled = false;
                    if quantum == 0 && !s.budget_active && !s.fuel_active && !s.cursor_request.pending
                        && s.perf == null && eng.fast_fns[bi].entry != -2
                        && (eng.fast_fns[bi].register_candidate || eng.pool.bodies[bi].insns_len >= 8) {
                        let entry = fast_prepare_invoke(eng,s,cfi,[],arg_start);
                        if entry.ip >= 0 {
                            let prev_frames = s.frames.len;
                            let out,ran = fast_guest(eng,s,cfi.inst_id,entry,arg_start);
                            handled = ran || s.frames.len > fi_idx+1;
                            if ran {
                                step_err = finish_fast_call(s,out,arg_start);
                            } else if s.frames.len > prev_frames {
                                caps.frames = grow_frame_cap(caps.frames,prev_frames-start_frames,s.frames.len-start_frames);
                            }
                        }
                    }
                    if !handled { step_err = push_guest_frame(eng, s, callee_addr, arg_start); }
                }
                // A cooperative host may park a completed call. The result
                // is already checked and the caller points past the call.
                if cfi.is_host && s.pause_after_host {
                    s.pause_after_host = false;
                    if event.kind == OutcomeKind.Returned && wtype::err_is_ok(step_err) {
                        return pause_invocation(s,start_frames,caps);
                    }
                }
                // Preserve table lookup and signature checks. Suppress the
                // entry debit only for the exact local function we charged.
                if s.budget.has_fuel && !cfi.is_host && wtype::err_is_ok(step_err) {
                    var paid = false;
                    if op == 0x10 || op == 0x12 { paid = debit_in_caller(eng,mod_id,ins.a); }
                    if op == 0x11 && cfi.inst_id == inst_id {
                        let target = fixed_call_target(eng,mod_id,ip);
                        paid = target == cfi.local_idx+eng.modules[mod_id].imported_funcs;
                    }
                    if paid { s.frames[s.frames.len-1].entry_ip = -1; }
                }
            }
        } else if op == 0x1A {
            let _ = s.stack.pop();
        } else if op == 0x1B || op == 0x1C {
            let c = wtype::val_as_u32(s.stack.pop());
            let v2 = s.stack.pop();
            let v1 = s.stack.pop();
            s.stack.push(if c != 0 { v1 } else { v2 });
        } else if op == 0x23 {
            let gaddr = store_inst_global(s, inst_id, ins.a);
            s.stack.push(s.globals[gaddr].val);
        } else if op == 0x24 {
            let gaddr = store_inst_global(s, inst_id, ins.a);
            s.globals[gaddr].val = s.stack.pop();
        } else if op == 0x25 {
            // table.get
            let tbl_addr = store_inst_table(s, inst_id, ins.a);
            let idx_v = s.stack.pop();
            let idx: u64 = if s.tables[tbl_addr].ty.index_type == wtype::IndexType.I64 { wtype::val_as_u64(idx_v) } else { wtype::val_as_u32(idx_v) };
            let rv, e = table_get(s, tbl_addr, idx);
            if !wtype::err_is_ok(e) { step_err = e; }
            else { s.stack.push(wtype::val_ref(rv)); }
        } else if op == 0x26 {
            // table.set
            let tbl_addr = store_inst_table(s, inst_id, ins.a);
            let val = s.stack.pop().ref_val;
            let idx_v = s.stack.pop();
            let idx: u64 = if s.tables[tbl_addr].ty.index_type == wtype::IndexType.I64 { wtype::val_as_u64(idx_v) } else { wtype::val_as_u32(idx_v) };
            step_err = table_set(s, tbl_addr, idx, val);
        } else if op >= 0x28 && op <= 0x3E {
            step_err = exec_memory(s,inst_id,ins);
        } else if op == 0x3F {
            // memory.size
            let mem_addr = store_inst_mem(s, inst_id, ins.a);
            let pages = mem_byte_length(s,mem_addr) >> s.mems[mem_addr].ty.page_size_log2;
            if s.mems[mem_addr].ty.index_type == wtype::IndexType.I64 {
                s.stack.push(wtype::val_u64(pages));
            } else {
                s.stack.push(wtype::val_u32(pages as! u32));
            }
        } else if op == 0x40 {
            // memory.grow
            let mem_addr = store_inst_mem(s, inst_id, ins.a);
            let is64 = s.mems[mem_addr].ty.index_type == wtype::IndexType.I64;
            let dv = s.stack.pop();
            let delta: u64 = if is64 { wtype::val_as_u64(dv) } else { wtype::val_as_u32(dv) };
            let prev, ok = mem_grow(s, mem_addr, delta);
            if is64 {
                s.stack.push(wtype::val_u64(if ok { prev } else { 0xFFFFFFFFFFFFFFFF }));
            } else {
                s.stack.push(wtype::val_u32(if ok { prev as! u32 } else { 0xFFFFFFFF }));
            }
        } else if op >= 0x45 && op <= 0x5A {
            exec_compare(s,op);
        } else if (op >= 0x5B && op <= 0x66) || (op >= 0x8B && op <= 0xC4) {
            step_err = exec_float_conv(s, op);
        } else if op >= 0x67 && op <= 0x78 {
            // i32 arithmetic
            if op <= 0x69 {
                let a = wtype::val_as_u32(s.stack.pop());
                let res: u32 = if op == 0x67 { clz32(a) } else if op == 0x68 { ctz32(a) } else { popcnt32(a) };
                s.stack.push(wtype::val_u32(res));
            } else {
                let b = wtype::val_as_u32(s.stack.pop());
                let a = wtype::val_as_u32(s.stack.pop());
                if op == 0x6A { s.stack.push(wtype::val_u32(a + b)); }
                else if op == 0x6B { s.stack.push(wtype::val_u32(a - b)); }
                else if op == 0x6C { s.stack.push(wtype::val_u32(a * b)); }
                else if op == 0x6D {
                    let q, e = i32_div_s(a as! i32, b as! i32);
                    step_err = e;
                    if wtype::err_is_ok(e) { s.stack.push(wtype::val_i32(q)); }
                } else if op == 0x6E {
                    if b == 0 { step_err = wtype::err_trap(wtype::TrapCode.IntegerDivisionByZero, "integer divide by zero"); }
                    else { s.stack.push(wtype::val_u32(a / b)); }
                } else if op == 0x6F {
                    let r, e = i32_rem_s(a as! i32, b as! i32);
                    step_err = e;
                    if wtype::err_is_ok(e) { s.stack.push(wtype::val_i32(r)); }
                } else if op == 0x70 {
                    if b == 0 { step_err = wtype::err_trap(wtype::TrapCode.IntegerDivisionByZero, "integer divide by zero"); }
                    else { s.stack.push(wtype::val_u32(a % b)); }
                } else if op == 0x71 { s.stack.push(wtype::val_u32(a & b)); }
                else if op == 0x72 { s.stack.push(wtype::val_u32(a | b)); }
                else if op == 0x73 { s.stack.push(wtype::val_u32(a ^ b)); }
                else if op == 0x74 { s.stack.push(wtype::val_u32(a << (b & 31))); }
                else if op == 0x75 { s.stack.push(wtype::val_i32((a as! i32) >> (b & 31))); }
                else if op == 0x76 { s.stack.push(wtype::val_u32(a >> (b & 31))); }
                else if op == 0x77 { s.stack.push(wtype::val_u32(rotl32(a, b))); }
                else { s.stack.push(wtype::val_u32(rotr32(a, b))); }
            }
        } else if op >= 0x79 && op <= 0x8A {
            // i64 arithmetic
            if op <= 0x7B {
                let a = wtype::val_as_u64(s.stack.pop());
                let res: u64 = if op == 0x79 { clz64(a) } else if op == 0x7A { ctz64(a) } else { popcnt64(a) };
                s.stack.push(wtype::val_u64(res));
            } else {
                let b = wtype::val_as_u64(s.stack.pop());
                let a = wtype::val_as_u64(s.stack.pop());
                if op == 0x7C { s.stack.push(wtype::val_u64(a + b)); }
                else if op == 0x7D { s.stack.push(wtype::val_u64(a - b)); }
                else if op == 0x7E { s.stack.push(wtype::val_u64(a * b)); }
                else if op == 0x7F {
                    let q, e = i64_div_s(a as! i64, b as! i64);
                    step_err = e;
                    if wtype::err_is_ok(e) { s.stack.push(wtype::val_i64(q)); }
                } else if op == 0x80 {
                    if b == 0 { step_err = wtype::err_trap(wtype::TrapCode.IntegerDivisionByZero, "integer divide by zero"); }
                    else { s.stack.push(wtype::val_u64(a / b)); }
                } else if op == 0x81 {
                    let r, e = i64_rem_s(a as! i64, b as! i64);
                    step_err = e;
                    if wtype::err_is_ok(e) { s.stack.push(wtype::val_i64(r)); }
                } else if op == 0x82 {
                    if b == 0 { step_err = wtype::err_trap(wtype::TrapCode.IntegerDivisionByZero, "integer divide by zero"); }
                    else { s.stack.push(wtype::val_u64(a % b)); }
                } else if op == 0x83 { s.stack.push(wtype::val_u64(a & b)); }
                else if op == 0x84 { s.stack.push(wtype::val_u64(a | b)); }
                else if op == 0x85 { s.stack.push(wtype::val_u64(a ^ b)); }
                else if op == 0x86 { s.stack.push(wtype::val_u64(a << ((b & 63) as u32))); }
                else if op == 0x87 { s.stack.push(wtype::val_i64((a as! i64) >> ((b & 63) as u32))); }
                else if op == 0x88 { s.stack.push(wtype::val_u64(a >> ((b & 63) as u32))); }
                else if op == 0x89 { s.stack.push(wtype::val_u64(rotl64(a, b))); }
                else { s.stack.push(wtype::val_u64(rotr64(a, b))); }
            }
        } else if op == 0xD0 {
            s.stack.push(wtype::val_ref(wtype::ref_null(wdec::heap_immediate(ins))));
        } else if op == 0xD1 {
            let rv = s.stack.pop().ref_val;
            s.stack.push(wtype::val_u32(if rv.kind == wtype::RefKind.Null { 1 } else { 0 }));
        } else if op == 0xD2 {
            let faddr = store_inst_func(s, inst_id, ins.a);
            s.stack.push(wtype::val_ref(store_func_ref(s, faddr)));
        } else if op == 0xD3 {
            let r2 = s.stack.pop().ref_val;
            let r1 = s.stack.pop().ref_val;
            let eq = (r1.kind == wtype::RefKind.Null && r2.kind == wtype::RefKind.Null)
                || (r1.kind == r2.kind && r1.idx == r2.idx && r1.gen == r2.gen);
            s.stack.push(wtype::val_u32(if eq { 1 } else { 0 }));
        } else if op == 0xD4 {
            let v = s.stack[s.stack.len - 1];
            if v.ref_val.kind == wtype::RefKind.Null {
                step_err = wtype::err_trap(wtype::TrapCode.NullReference, "null reference");
            }
        } else if op == 0xD5 {
            let v = s.stack.pop();
            if v.ref_val.kind == wtype::RefKind.Null {
                do_branch(s, fi_idx, ins.a);
            } else {
                s.stack.push(v);
            }
        } else if op == 0xD6 {
            let v = s.stack.pop();
            if v.ref_val.kind != wtype::RefKind.Null {
                s.stack.push(v);
                do_branch(s, fi_idx, ins.a);
            }
        } else if op >= 0xFC00 && op <= 0xFC16 {
            step_err = exec_bulk(eng,s,inst_id,ins);
        } else if op >= 0xFB00 && op <= 0xFBFF {
            step_err = exec_gc(eng,s,fi_idx,ins);
        } else if (op >= 0xFD00 && op <= 0xFDFF) || (op >= 0xFA00 && op <= 0xFAFF) {
            step_err = exec_simd(s,inst_id,ins);
        } else if op >= 0xFE00 && op <= 0xFEFF {
            let paused, aerr = exec_atomics(s, inst_id, ins);
            if paused { return pause_invocation(s, start_frames, caps); }
            step_err = aerr;
        } else if op >= 0xE0 && op <= 0xE6 {
            let done, cout, cerr = exec_cont_ops(eng, s, fi_idx, ip, mod_id, inst_id, ins, start_stack, start_frames, tail, caps, quantum, remaining, yield);
            if done { return cout; }
            step_err = cerr;
        } else {
            step_err = wtype::err_trap(wtype::TrapCode.Other, "unimplemented opcode");
        }

        if tail.form != 0 && wtype::err_is_ok(step_err) { finish_group(s,fi_idx,tail); }
        if event.kind == OutcomeKind.Exception {
            if !unwind_exception(eng, s, event.exception.idx, start_frames) { return publish_exception(s, event.exception.idx); }
            event.kind = OutcomeKind.Returned;
        } else if event.kind == OutcomeKind.Suspended {
            // A continuation that starts in a host function can return a
            // suspension directly, without capturing its guest resumer.
            s.frames.resize(start_frames, CallFrame {});
            s.locals.resize(start_locals, wtype::Value {});
            s.labels.resize(start_labels, LabelFrame {});
            s.stack.resize(start_stack, wtype::Value {});
            return event;
        }
        if !wtype::err_is_ok(step_err) {
            return fail_frames(s,step_err,start_stack,start_frames,start_locals,start_labels);
        }
    }

    let rstart = s.last_results.len;
    let rlen = s.stack.len - start_stack;
    for i in 0..rlen { publish_value(s, s.stack[start_stack + i]); s.last_results.push(s.stack[start_stack + i]); }
    s.stack.resize(start_stack, wtype::Value {});
    return RunOutcome { kind: OutcomeKind.Returned, results_start: rstart, results_len: rlen, .. };
}

fn invoke_func(eng: Engine&, s: Store&, func_addr: u32, args: const wtype::Value[:]) -> RunOutcome {
    invoke_func_with_host(eng, s, func_addr, args) { hk, hid =>
        let _ = hk;
        let _ = hid;
        wtype::err_new(wtype::ErrorKind.Host, "unhandled host function")
    }
}

// ---- Module instantiation ----

// Component hosts report the position in the full import list, including
// memories, globals and tables that precede a function.
fn import_mismatch(kind: wdec::ImportKindTag, group: const u8[:], name: const u8[:],
    position: i64, component: bool = true) -> wtype::Error {
    let func = kind == wdec::ImportKindTag.Func || kind == wdec::ImportKindTag.ExactFunc;
    let label: const u8[:] = if kind == wdec::ImportKindTag.Memory { "memory" }
        else if kind == wdec::ImportKindTag.Table { "table" } else { "global" };
    var msg: u8[>..] = [];
    if !component {
        if func { return wtype::err_new(wtype::ErrorKind.Link,"function import type mismatch"); }
        format(msg,label," import mismatch");
    } else if func {
        format(msg,"incompatible function import #",position," (`",group,"::",name,"`)");
    } else {
        format(msg,"incompatible ",label," import `",group,"`::`",name,"`");
    }
    return wtype::err_new(wtype::ErrorKind.Link,msg);
}

fn instantiate_module_with_host<H>(eng: Engine&, s: Store&, m: ModuleHandle, component: bool = false) -> i64, wtype::Error {
    if !module_handle_valid(eng,m) { return -1,wtype::err_new(wtype::ErrorKind.Link,"engine mismatch"); }
    return instantiate_module_with_host(eng,s,m.index,component,H);
}

fn instantiate_module_with_host<H>(eng: Engine&, s: Store&, mod_id: i64, component: bool = false) -> i64, wtype::Error {
    // Scripts and components use the Store's scoped, rebindable namespace.
    var scoped = Linker {};
    return instantiate_resolved(eng,s,mod_id,scoped,component,H);
}

fn instantiate_resolved<H>(eng: Engine&, s: Store&, mod_id: i64, links: const Linker&, component: bool) -> i64,wtype::Error {
    if s.engine_id != eng.engine_id || mod_id < 0 || mod_id >= eng.modules.len {
        return -1, wtype::err_new(wtype::ErrorKind.Link, "engine mismatch");
    }
    let me = eng.modules[mod_id];
    if s.budget_active {
        let init = charge(s,1);
        if !wtype::err_is_ok(init) { return -1, init; }
    }
    let limit = reserve_objects(s, 1 + me.functions_len + me.memories_len + me.tables_len + me.globals_len + me.tags_len);
    if !wtype::err_is_ok(limit) { return -1, limit; }
    var cp = checkpoint(s);
    let inst, err = instantiate_inner(eng, s, mod_id, cp, links, component) { k, id => H(k, id) };
    if !wtype::err_is_ok(err) { rollback_instance(s, cp); }
    return inst, err;
}

fn instantiate_prepare(eng: Engine&, s: Store&, mod_id: i64, cp: InstantiationCheckpoint&, links: const Linker&, component: bool) -> i64, u32, bool, wtype::Error {
    let me = eng.modules[mod_id];
    let inst_id = s.instances.len;

    var f_addrs: u32[>..] = [];
    var t_addrs: u32[>..] = [];
    var m_addrs: u32[>..] = [];
    var g_addrs: u32[>..] = [];
    var tg_addrs: u32[>..] = [];

    // 1. Resolve imports
    var batch = LinkBatch { remaining: me.imports_len, .. };
    for i in me.imports_start..me.imports_start + me.imports_len {
        let imp = eng.pool.imports[i];
        let mname = eng_mod_slice(eng, mod_id, imp.module_span);
        let iname = eng_mod_slice(eng, mod_id, imp.name_span);
        let ext,ok = resolve_import(s,links,mname,iname,batch);
        if !ok {
            var msg: u8[>..] = [];
            format(msg, "missing import ", mname, ".", iname);
            return -1, 0, false, wtype::err_new(wtype::ErrorKind.Link, msg);
        }
        let expected = match imp.kind {
            Func, ExactFunc => wtype::ExternalKind.Func,
            Table => wtype::ExternalKind.Table,
            Memory => wtype::ExternalKind.Memory,
            Global => wtype::ExternalKind.Global,
            Tag => wtype::ExternalKind.Tag,
        };
        if ext.kind != expected { return -1, 0, false, wtype::err_new(wtype::ErrorKind.Link,"import kind mismatch"); }
        if !external_valid(s,ext) { return -1, 0, false, wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle"); }
        match imp.kind {
            Func, ExactFunc => {
                let exact = imp.kind == wdec::ImportKindTag.ExactFunc;
                if !func_inst_matches(eng, s.funcs[ext.addr], mod_id, imp.type_idx, exact) {
                    return -1, 0, false, import_mismatch(imp.kind,mname,iname,i-me.imports_start,component);
                }
                f_addrs.push(ext.addr);
            },
            Table => {
                let actual = s.tables[ext.addr];
                if actual.ty.index_type != imp.table_type.index_type
                    || !linked_ref_matches(eng, actual.mod_id, actual.ty.element, mod_id, imp.table_type.element)
                    || !linked_ref_matches(eng, mod_id, imp.table_type.element, actual.mod_id, actual.ty.element) {
                    return -1, 0, false, import_mismatch(imp.kind,mname,iname,i-me.imports_start,component);
                }
                if actual.ty.limits.min < imp.table_type.limits.min { return -1, 0, false, import_mismatch(imp.kind,mname,iname,i-me.imports_start,component); }
                if imp.table_type.limits.has_max && (!actual.ty.limits.has_max || actual.ty.limits.max > imp.table_type.limits.max) {
                    return -1, 0, false, import_mismatch(imp.kind,mname,iname,i-me.imports_start,component);
                }
                t_addrs.push(ext.addr);
            },
            Memory => {
                let actual = s.mems[ext.addr];
                if actual.ty.index_type != imp.mem_type.index_type { return -1, 0, false, import_mismatch(imp.kind,mname,iname,i-me.imports_start,component); }
                if (mem_byte_length(s,ext.addr) >> actual.ty.page_size_log2) < imp.mem_type.limits.min { return -1, 0, false, import_mismatch(imp.kind,mname,iname,i-me.imports_start,component); }
                if actual.ty.shared != imp.mem_type.shared { return -1, 0, false, import_mismatch(imp.kind,mname,iname,i-me.imports_start,component); }
                if actual.ty.page_size_log2 != imp.mem_type.page_size_log2 { return -1, 0, false, import_mismatch(imp.kind,mname,iname,i-me.imports_start,component); }
                if imp.mem_type.limits.has_max && (!actual.ty.limits.has_max || actual.ty.limits.max > imp.mem_type.limits.max) {
                    return -1, 0, false, import_mismatch(imp.kind,mname,iname,i-me.imports_start,component);
                }
                m_addrs.push(ext.addr);
            },
            Global => {
                let actual = s.globals[ext.addr];
                if actual.ty.mutable != imp.global_type.mutable || actual.ty.value.kind != imp.global_type.value.kind {
                    return -1, 0, false, import_mismatch(imp.kind,mname,iname,i-me.imports_start,component);
                }
                if actual.ty.value.kind == wtype::ValKind.Ref {
                    let a = actual.ty.value.ref_type;
                    let b = imp.global_type.value.ref_type;
                    if !linked_ref_matches(eng, actual.mod_id, a, mod_id, b)
                        || (actual.ty.mutable && !linked_ref_matches(eng, mod_id, b, actual.mod_id, a)) {
                        return -1, 0, false, import_mismatch(imp.kind,mname,iname,i-me.imports_start,component);
                    }
                }
                g_addrs.push(ext.addr);
            },
            Tag => {
                let tag = s.tags[ext.addr];
                if !tag_matches(eng, s, tag, mod_id, imp.tag_type.function) {
                    return -1, 0, false, wtype::err_new(wtype::ErrorKind.Link, "tag signature mismatch");
                }
                tg_addrs.push(ext.addr);
            },
        }
    }

    // 2. Allocate defined functions
    for i in 0..me.functions_len {
        let tidx = eng.pool.functions[me.functions_start + i];
        let faddr = s.funcs.len as u32;
        s.funcs.push(FuncInst {
            generation: s.slot_generation,
            is_host: false,
            mod_id: mod_id,
            inst_id: inst_id,
            local_idx: i,
            type_idx: tidx,
            ..
        });
        f_addrs.push(faddr);
    }

    // 3. Allocate memories
    for i in me.memories_start..me.memories_start + me.memories_len {
        let maddr, em = mem_alloc(s, eng.pool.memories[i]);
        if !wtype::err_is_ok(em) { return -1, 0, false, em; }
        m_addrs.push(maddr);
    }

    // 4. Allocate tags
    for i in me.tags_start..me.tags_start + me.tags_len {
        let taddr = s.tags.len as u32;
        s.tags.push(TagInst { generation: s.slot_generation, mod_id: mod_id, type_idx: eng.pool.tags[i].function, .. });
        tg_addrs.push(taddr);
    }

    // Push provisional InstanceRec so const exprs can read imported globals & funcs
    let fs_start = s.inst_u32s.len;
    for a in f_addrs { s.inst_u32s.push(a); }
    let ms_start = s.inst_u32s.len;
    for a in m_addrs { s.inst_u32s.push(a); }
    let tgs_start = s.inst_u32s.len;
    for a in tg_addrs { s.inst_u32s.push(a); }
    let gs_start = s.inst_u32s.len;
    for a in g_addrs { s.inst_u32s.push(a); }
    for _ in 0..me.globals_len { s.inst_u32s.push(0); }

    s.instances.push(InstanceRec {
        generation: s.slot_generation,
        mod_id: mod_id,
        funcs_start: fs_start,
        funcs_len: f_addrs.len,
        mems_start: ms_start,
        mems_len: m_addrs.len,
        globals_start: gs_start,
        globals_len: g_addrs.len + me.globals_len,
        tags_start: tgs_start,
        tags_len: tg_addrs.len,
        ..
    });

    // 5. Evaluate and allocate globals
    for i in 0..me.globals_len {
        let gd = eng.pool.globals[me.globals_start + i];
        let v, ev = eval_const_expr(eng, s, mod_id, inst_id, gd.init);
        if !wtype::err_is_ok(ev) { return -1, 0, false, ev; }
        let gaddr = s.globals.len as u32;
        s.globals.push(GlobalInst { generation: s.slot_generation, mod_id: mod_id, ty: gd.ty, val: v });
        s.inst_u32s[gs_start + g_addrs.len + i] = gaddr;
    }

    // 6. Allocate tables
    for i in 0..me.tables_len {
        let td = eng.pool.tables[me.tables_start + i];
        var init_rv = wtype::ref_null(td.ty.element.heap);
        if td.has_init {
            let v, ev = eval_const_expr(eng, s, mod_id, inst_id, td.init);
            if !wtype::err_is_ok(ev) { return -1, 0, false, ev; }
            init_rv = v.ref_val;
        }
        let taddr, et = table_alloc(s, td.ty, init_rv);
        if !wtype::err_is_ok(et) { return -1, 0, false, et; }
        s.tables[taddr].mod_id = mod_id;
        t_addrs.push(taddr);
    }
    let ts_start = s.inst_u32s.len;
    for a in t_addrs { s.inst_u32s.push(a); }
    s.instances[inst_id].tables_start = ts_start;
    s.instances[inst_id].tables_len = t_addrs.len;

    // 7. Allocate element & data instances
    let els_start = s.inst_u32s.len;
    for i in 0..me.elements_len {
        let el = eng.pool.elements[me.elements_start + i];
        let vstart = s.elem_vals.len;
        for j in el.items_start..el.items_start + el.items_len {
            let expr = eng.pool.elem_exprs[j];
            if expr.len == 2 && eng.pool.insns[expr.start].opcode == 0xd2 {
                record_opcode(s,0xd2);
                record_opcode(s,0x0b);
                let addr = store_inst_func(s,inst_id,eng.pool.insns[expr.start].a);
                s.elem_vals.push(store_func_ref(s,addr));
                continue;
            }
            let v, ev = eval_const_expr(eng,s,mod_id,inst_id,expr);
            if !wtype::err_is_ok(ev) { return -1, 0, false, ev; }
            s.elem_vals.push(v.ref_val);
        }
        let eaddr = s.elems.len as u32;
        s.elems.push(ElemInst {
            ref_type: el.ref_type,
            start: vstart,
            len: el.items_len,
            dropped: el.mode == wdec::SegmentModeKind.Declarative,
        });
        s.inst_u32s.push(eaddr);
    }
    s.instances[inst_id].elems_start = els_start;
    s.instances[inst_id].elems_len = me.elements_len;

    let ds_start = s.inst_u32s.len;
    for i in 0..me.data_len {
        let d = eng.pool.data[me.data_start + i];
        let daddr = s.datas.len as u32;
        s.datas.push(DataInst { mod_id: mod_id, span: d.bytes, dropped: false });
        s.inst_u32s.push(daddr);
    }
    s.instances[inst_id].datas_start = ds_start;
    s.instances[inst_id].datas_len = me.data_len;

    // 8. Build exports
    let ex_start = s.inst_exports.len;
    for i in me.exports_start..me.exports_start + me.exports_len {
        let exp = eng.pool.exports[i];
        let nm = eng_mod_slice(eng, mod_id, exp.name);
        let nstart = s.name_bytes.len;
        s.name_bytes.append(nm);
        var addr: u32 = 0;
        match exp.kind {
            Func => { addr = store_inst_func(s, inst_id, exp.index); },
            Table => { addr = store_inst_table(s, inst_id, exp.index); },
            Memory => { addr = store_inst_mem(s, inst_id, exp.index); },
            Global => { addr = store_inst_global(s, inst_id, exp.index); },
            Tag => { addr = store_inst_tag(s, inst_id, exp.index); },
        }
        s.inst_exports.push(InstExport {
            name_start: nstart,
            name_len: nm.len,
            val: ExternVal { kind: exp.kind, addr: addr },
        });
    }
    s.instances[inst_id].exports_start = ex_start;
    s.instances[inst_id].exports_len = me.exports_len;

    cp.end_funcs = s.funcs.len;
    cp.end_mems = s.mems.len;
    cp.end_tables = s.tables.len;
    cp.end_globals = s.globals.len;
    cp.end_tags = s.tags.len;

    // 9. Apply active element segments
    for i in 0..me.elements_len {
        let el = eng.pool.elements[me.elements_start + i];
        if el.mode == wdec::SegmentModeKind.Active {
            let taddr = store_inst_table(s, inst_id, el.table_idx);
            let off_v, eoff = eval_const_expr(eng, s, mod_id, inst_id, el.offset_expr);
            if !wtype::err_is_ok(eoff) { return -1, 0, false, eoff; }
            let off: u64 = if s.tables[taddr].ty.index_type == wtype::IndexType.I64 { wtype::val_as_u64(off_v) } else { wtype::val_as_u32(off_v) };
            let eaddr = store_inst_elem(s, inst_id, i as u32);
            let ei = s.elems[eaddr];
            let n: u64 = ei.len as u64;
            let tlen = s.tables[taddr].ty.limits.min;
            if off > tlen || n > tlen - off {
                return -1, 0, false, wtype::err_trap(wtype::TrapCode.TableOutOfBounds, "table out of bounds");
            }
            if taddr < cp.tables && n != 0 { cp.exposed = true; }
            table_init_range(s,taddr,off,ei.start,ei.len);
            s.elems[eaddr].dropped = true;
        }
    }

    // 10. Apply active data segments
    for i in 0..me.data_len {
        let d = eng.pool.data[me.data_start + i];
        if d.mode == wdec::SegmentModeKind.Active {
            let maddr = store_inst_mem(s, inst_id, d.mem_idx);
            let off_v, eoff = eval_const_expr(eng, s, mod_id, inst_id, d.offset_expr);
            if !wtype::err_is_ok(eoff) { return -1, 0, false, eoff; }
            let off: u64 = if s.mems[maddr].ty.index_type == wtype::IndexType.I64 { wtype::val_as_u64(off_v) } else { wtype::val_as_u32(off_v) };
            let bytes = eng_mod_slice(eng, mod_id, d.bytes);
            let ew = mem_write_slice(s, maddr, off, bytes);
            if !wtype::err_is_ok(ew) { return -1, 0, false, ew; }
            let daddr = store_inst_data(s, inst_id, i as u32);
            s.datas[daddr].dropped = true;
        }
    }

    // 11. Prepare start function if present
    if me.has_start {
        cp.exposed = true;
        return inst_id, store_inst_func(s, inst_id, me.start_func), true, wtype::err_ok();
    }

    return inst_id, 0, false, wtype::err_ok();
}

fn instantiate_inner<H>(eng: Engine&, s: Store&, mod_id: i64, cp: InstantiationCheckpoint&, links: const Linker&, component: bool) -> i64, wtype::Error {
    let inst_id, sf, has_start, err = instantiate_prepare(eng, s, mod_id, cp, links, component);
    if !wtype::err_is_ok(err) { return -1, err; }
    if has_start {
        var empty_args: wtype::Value[>..] = [];
        let outcome = invoke_func_with_host(eng, s, sf, empty_args) { k, id => H(k, id) };
        if outcome.kind == OutcomeKind.Error {
            return -1, outcome.err;
        }
        if outcome.kind == OutcomeKind.Suspended { return -1, wtype::err_new(wtype::ErrorKind.Host, "start function suspended"); }
        if outcome.kind == OutcomeKind.Exception {
            return -1, wtype::err_trap(wtype::TrapCode.Other, "uncaught exception in start function");
        }
    }
    return inst_id, wtype::err_ok();
}

fn instantiate_module(eng: Engine&, s: Store&, m: ModuleHandle) -> i64, wtype::Error {
    if !module_handle_valid(eng,m) { return -1,wtype::err_new(wtype::ErrorKind.Link,"engine mismatch"); }
    return instantiate_module(eng,s,m.index);
}

fn instantiate_module(eng: Engine&, s: Store&, mod_id: i64) -> i64, wtype::Error {
    instantiate_module_with_host(eng, s, mod_id) { hk, hid =>
        let _ = hk;
        let _ = hid;
        wtype::err_new(wtype::ErrorKind.Host, "unhandled host function")
    }
}
