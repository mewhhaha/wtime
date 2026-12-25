namespace wval;

import std;
import types.error;
import types.features;
import types.types;
import types.parallel;
import types.parallel_io;
import decode.module;
import decode.decoder;
import validate.subtype;

struct Operand {
    unknown: bool = false,
    vt: wtype::ValType = wtype::ValType {},
}

fn op_unknown() -> Operand { Operand { unknown: true, .. } }
fn op_val(vt: wtype::ValType) -> Operand { Operand { unknown: false, vt: vt } }

struct CtrlFrame {
    opcode: u16 = 0,
    params_start: i64 = 0,
    params_len: i64 = 0,
    results_start: i64 = 0,
    results_len: i64 = 0,
    height: i64 = 0,
    unreachable: bool = false,
    init_mark: i64 = 0,
}

struct FunctionBounds {
    stack_peak: i64 = 0,
    maximum_nesting: i64 = 1,
}

root struct ValState {
    collect_bounds: bool = false,
    record_codegen: bool = false,
    vector_ops: i64[>..] = [],
    needs_stack_restore: bool = false,
    restore_bodies: i64[>..] = [],
    has_deep_return: bool = false,
    deep_ret_bodies: i64[>..] = [],
    record_roots: bool = false,
    native_boxes: bool = false,
    fuel_points: bool = false,
    root_work: i64 = 0,
    root_maps: wdec::RootMap[>..] = [],
    root_words: u32[>..] = [],
    current: FunctionBounds = FunctionBounds {},
    bounds: FunctionBounds[>..] = [],
    type_work_left: i64 = 0,
    instruction: i64 = -1,
    stack: Operand[>..<] = [],
    ctrls: CtrlFrame[>..<] = [],
    block_types: wtype::ValType[>..] = [],
    locals: wtype::ValType[>..] = [],
    local_init: bool[>..] = [],
    init_undo: i64[>..<] = [],
    declared_funcs: bool[>..] = [],
}

fn push_op(st: ValState&, op: Operand, max_stack: i64) -> wtype::Error {
    if st.stack.len >= max_stack {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit, "validation stack limit exceeded");
    }
    st.stack.push(op);
    return wtype::err_ok();
}

fn pop_any(st: ValState&) -> Operand, wtype::Error {
    let cf = st.ctrls[st.ctrls.len - 1];
    if st.stack.len == cf.height {
        if cf.unreachable {
            return op_unknown(), wtype::err_ok();
        }
        return op_unknown(), wtype::err_new(wtype::ErrorKind.Validation, "operand stack underflow");
    }
    return st.stack.pop(), wtype::err_ok();
}

fn pop_expect(m: const wdec::Module&, st: ValState&, expected: wtype::ValType) -> Operand, wtype::Error {
    let actual, e = pop_any(st);
    if !wtype::err_is_ok(e) {
        // A typed pop with operands below the current block's height
        // fails the type check. An untyped pop reports underflow here.
        if st.stack.len != 0 { return actual, wtype::err_new(wtype::ErrorKind.Validation, "operand type mismatch"); }
        return actual, e;
    }
    if actual.unknown {
        return op_val(expected), wtype::err_ok();
    }
    st.type_work_left -= 1;
    var matches = actual.vt.kind == expected.kind;
    if matches && expected.kind == wtype::ValKind.Ref {
        let a = actual.vt.ref_type;
        let b = expected.ref_type;
        matches = (!a.nullable || b.nullable) && heap_matches_budgeted(m, a.heap, b.heap, st.type_work_left);
    }
    if st.type_work_left < 0 {
        return actual, wtype::err_new(wtype::ErrorKind.ResourceLimit, "type validation work budget exhausted");
    }
    if !matches {
        return actual, wtype::err_new(wtype::ErrorKind.Validation, "operand type mismatch");
    }
    return actual, wtype::err_ok();
}

fn pop_pool_types(m: const wdec::Module&, st: ValState&, start: i64, len: i64) -> wtype::Error {
    var i = len - 1;
    while i >= 0 {
        let _, e = pop_expect(m, st, m.val_types[start + i]);
        if !wtype::err_is_ok(e) { return e; }
        i -= 1;
    }
    return wtype::err_ok();
}

fn pool_subtype(m: const wdec::Module&, a: i64, an: i64, b: i64, bn: i64) -> bool {
    if an != bn { return false; }
    for i in an {
        if !val_matches(m, m.val_types[a + i], m.val_types[b + i]) { return false; }
    }
    return true;
}

fn continuation_signature(m: const wdec::Module&, ref: wtype::ValType, missing: const u8[:]) -> wtype::SubTypeRec, wtype::Error {
    let h = ref.ref_type.heap;
    if ref.kind != wtype::ValKind.Ref || (h.kind != wtype::HeapKind.Defined && h.kind != wtype::HeapKind.ExactDefined) {
        return wtype::SubTypeRec {}, wtype::err_new(wtype::ErrorKind.Validation, missing);
    }
    if h.idx >= m.subtypes.len || m.subtypes[h.idx].comp_kind != wtype::CompositeKind.Cont {
        return wtype::SubTypeRec {}, wtype::err_new(wtype::ErrorKind.Validation, "expected continuation type");
    }
    return m.subtypes[m.subtypes[h.idx].cont_func], wtype::err_ok();
}

fn validate_handlers(m: const wdec::Module&, st: const ValState&, ins: wdec::Instruction, ft: wtype::SubTypeRec) -> wtype::Error {
    for i in wdec::pool_start(ins)..wdec::pool_start(ins) + wdec::pool_len(ins) {
        let handler = m.resume_handlers[i];
        let tag, found = wdec::mod_tag_type(m, handler.tag);
        if !found { return wtype::err_new(wtype::ErrorKind.Validation, "handler tag index out of bounds"); }
        let t = m.subtypes[tag.function];
        if handler.is_switch {
            if t.len1 != 0 || !pool_subtype(m, t.start2, t.len2, ft.start2, ft.len2) {
                return wtype::err_new(wtype::ErrorKind.Validation, "switch handler tag mismatch");
            }
            continue;
        }
        if handler.label >= st.ctrls.len { return wtype::err_new(wtype::ErrorKind.Validation, "unknown handler label"); }
        let start, count = label_types_span(st.ctrls[st.ctrls.len - 1 - handler.label]);
        if count == 0 { return wtype::err_new(wtype::ErrorKind.Validation, "suspend handler needs continuation result"); }
        let ct, err = continuation_signature(m, st.block_types[start + count - 1], "suspend handler needs continuation result");
        if !wtype::err_is_ok(err) { return err; }
        if count != t.len1 + 1 { return wtype::err_new(wtype::ErrorKind.Validation, "handler payload types mismatch"); }
        for j in t.len1 {
            if !val_matches(m, m.val_types[t.start1 + j], st.block_types[start + j]) {
                return wtype::err_new(wtype::ErrorKind.Validation, "handler payload types mismatch");
            }
        }
        if !pool_subtype(m, ct.start1, ct.len1, t.start2, t.len2)
            || !pool_subtype(m, ft.start2, ft.len2, ct.start2, ct.len2) {
            return wtype::err_new(wtype::ErrorKind.Validation, "handler continuation type mismatch");
        }
    }
    return wtype::err_ok();
}

fn check_tail_results(m: const wdec::Module&, st: ValState&, callee: wtype::SubTypeRec) -> wtype::Error {
    let caller = st.ctrls[0];
    if callee.len2 != caller.results_len {
        return wtype::err_new(wtype::ErrorKind.Validation, "tail call result mismatch");
    }
    for i in callee.len2 {
        if !val_matches(m, m.val_types[callee.start2 + i], st.block_types[caller.results_start + i]) {
            return wtype::err_new(wtype::ErrorKind.Validation, "tail call result mismatch");
        }
    }
    return wtype::err_ok();
}

fn pop_block_types(m: const wdec::Module&, st: ValState&, start: i64, len: i64) -> wtype::Error {
    var i = len - 1;
    while i >= 0 {
        let expected = st.block_types[start + i];
        let _, e = pop_expect(m, st, expected);
        if !wtype::err_is_ok(e) { return e; }
        i -= 1;
    }
    return wtype::err_ok();
}

fn charge_slice(st: ValState&, len: i64, max_stack: i64) -> wtype::Error {
    if len > max_stack - st.stack.len {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit, "validation stack limit exceeded");
    }
    st.type_work_left -= len;
    if st.type_work_left < 0 {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit, "type validation work budget exhausted");
    }
    return wtype::err_ok();
}

fn push_pool_types(m: const wdec::Module&, st: ValState&, start: i64, len: i64, max_stack: i64) -> wtype::Error {
    let e = charge_slice(st, len, max_stack);
    if !wtype::err_is_ok(e) { return e; }
    for i in len { st.stack.push(op_val(m.val_types[start + i])); }
    return wtype::err_ok();
}

fn push_block_types(st: ValState&, start: i64, len: i64, max_stack: i64) -> wtype::Error {
    let e = charge_slice(st, len, max_stack);
    if !wtype::err_is_ok(e) { return e; }
    for i in len { st.stack.push(op_val(st.block_types[start + i])); }
    return wtype::err_ok();
}

fn set_unreachable(st: ValState&) {
    let idx = st.ctrls.len - 1;
    let h = st.ctrls[idx].height;
    st.stack.resize(h, op_unknown());
    st.ctrls[idx].unreachable = true;
}

fn label_types_span(cf: CtrlFrame) -> i64, i64 {
    if cf.opcode == 0x03 {
        return cf.params_start, cf.params_len;
    }
    return cf.results_start, cf.results_len;
}

fn decode_block_sig(
    m: const wdec::Module&,
    features: const wtype::FeatureSet&,
    st: ValState&,
    is_vt: bool,
    bt_i64: i64,
    bt_vt: wtype::ValType,
) -> i64, i64, i64, i64, wtype::Error {
    let ps = st.block_types.len;
    if is_vt {
        let etype = validate_value_type(m, features, bt_vt);
        if !wtype::err_is_ok(etype) { return 0, 0, 0, 0, etype; }
        st.block_types.push(bt_vt);
        return ps, 0, ps, 1, wtype::err_ok();
    }
    if bt_i64 == -64 {
        return ps, 0, ps, 0, wtype::err_ok();
    }
    if bt_i64 < 0 {
        var vt = wtype::vt_i32();
        if bt_i64 == -1 { vt = wtype::vt_i32(); }
        else if bt_i64 == -2 { vt = wtype::vt_i64(); }
        else if bt_i64 == -3 { vt = wtype::vt_f32(); }
        else if bt_i64 == -4 { vt = wtype::vt_f64(); }
        else if bt_i64 == -5 {
            if !features.simd128 { return 0, 0, 0, 0, disabled_feature(); }
            vt = wtype::vt_v128();
        } else if bt_i64 == -16 {
            if !features.reference_types { return 0, 0, 0, 0, disabled_feature(); }
            vt = wtype::vt_funcref();
        } else if bt_i64 == -17 {
            if !features.reference_types { return 0, 0, 0, 0, disabled_feature(); }
            vt = wtype::vt_externref();
        } else if bt_i64 == -18 { vt = wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.Any) }); }
        else if bt_i64 == -19 { vt = wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.Eq) }); }
        else if bt_i64 == -20 { vt = wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.I31) }); }
        else if bt_i64 == -21 { vt = wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.Struct) }); }
        else if bt_i64 == -22 { vt = wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.Array) }); }
        else if bt_i64 == -15 { vt = wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.None) }); }
        else if bt_i64 == -13 { vt = wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.NoFunc) }); }
        else if bt_i64 == -14 { vt = wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.NoExtern) }); }
        else if bt_i64 == -23 { vt = wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.Exn) }); }
        else if bt_i64 == -12 { vt = wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.NoExn) }); }
        else if bt_i64 == -24 { vt = wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.Cont) }); }
        else if bt_i64 == -11 { vt = wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.NoCont) }); }
        else {
            return 0, 0, 0, 0, wtype::err_new(wtype::ErrorKind.Validation, "invalid block type");
        }
        st.block_types.push(vt);
        return ps, 0, ps, 1, wtype::err_ok();
    }
    if !features.multi_value {
        return 0, 0, 0, 0, disabled_feature();
    }
    if bt_i64 >= m.subtypes.len {
        return 0, 0, 0, 0, wtype::err_new(wtype::ErrorKind.Validation, "block type index out of bounds");
    }
    let sub = m.subtypes[bt_i64];
    if sub.comp_kind != wtype::CompositeKind.Func {
        return 0, 0, 0, 0, wtype::err_new(wtype::ErrorKind.Validation, "block type must be function type");
    }
    for i in 0..sub.len1 {
        st.block_types.push(m.val_types[sub.start1 + i]);
    }
    let rs = st.block_types.len;
    for i in 0..sub.len2 {
        st.block_types.push(m.val_types[sub.start2 + i]);
    }
    return ps, sub.len1, rs, sub.len2, wtype::err_ok();
}

fn natural_align_log2(op: u16) -> u32 {
    // Standard loads/stores
    if op == 0x2C || op == 0x2D || op == 0x30 || op == 0x31 || op == 0x3A || op == 0x3C { return 0; }
    if op == 0x2E || op == 0x2F || op == 0x32 || op == 0x33 || op == 0x3B || op == 0x3D { return 1; }
    if op == 0x28 || op == 0x2A || op == 0x34 || op == 0x35 || op == 0x36 || op == 0x38 || op == 0x3E { return 2; }
    if op == 0x29 || op == 0x2B || op == 0x37 || op == 0x39 { return 3; }
    // SIMD loads/stores
    if op == 0xFD00 || op == 0xFD0B { return 4; }
    if op >= 0xFD01 && op <= 0xFD06 { return 3; }
    if op == 0xFD07 { return 0; }
    if op == 0xFD08 { return 1; }
    if op == 0xFD09 || op == 0xFD5C { return 2; }
    if op == 0xFD0A || op == 0xFD5D { return 3; }
    if op == 0xFD54 || op == 0xFD58 { return 0; }
    if op == 0xFD55 || op == 0xFD59 { return 1; }
    if op == 0xFD56 || op == 0xFD5A { return 2; }
    if op == 0xFD57 || op == 0xFD5B { return 3; }
    // Atomics
    if op >= 0xFE00 && op <= 0xFE4E {
        let sub = op & 0xFF;
        if sub == 0 || sub == 1 || sub == 16 || sub == 23 || sub == 30 || sub == 37 || sub == 44 || sub == 51 || sub == 58 || sub == 65 || sub == 72 { return 2; }
        if sub == 2 || sub == 17 || sub == 24 || sub == 31 || sub == 38 || sub == 45 || sub == 52 || sub == 59 || sub == 66 || sub == 73 { return 3; }
        if sub == 18 || sub == 20 || sub == 25 || sub == 27 || sub == 32 || sub == 34 || sub == 39 || sub == 41 || sub == 46 || sub == 48 || sub == 53 || sub == 55 || sub == 60 || sub == 62 || sub == 67 || sub == 69 || sub == 74 || sub == 76 { return 0; }
        if sub == 19 || sub == 21 || sub == 26 || sub == 28 || sub == 33 || sub == 35 || sub == 40 || sub == 42 || sub == 47 || sub == 49 || sub == 54 || sub == 56 || sub == 61 || sub == 63 || sub == 68 || sub == 70 || sub == 75 || sub == 77 { return 1; }
        return 2;
    }
    return 0;
}

fn validate_mem_access(
    m: const wdec::Module&,
    st: ValState&,
    ins: wdec::Instruction,
    nat_align: u32,
    is_atomic: bool,
) -> wtype::Error {
    let mt, ok = wdec::mod_memory_type(m, ins.b);
    if !ok {
        return wtype::err_new(wtype::ErrorKind.Validation,
            if is_atomic { "atomic memory index out of bounds" } else { "memory index out of bounds" });
    }
    if is_atomic {
        if ins.a != nat_align {
            return wtype::err_new(wtype::ErrorKind.Validation, "atomic alignment must equal natural alignment");
        }
    } else if ins.a > nat_align {
        return wtype::err_new(wtype::ErrorKind.Validation, "memory alignment too large");
    }
    if mt.index_type == wtype::IndexType.I32 && ins.u64_val > 0xFFFFFFFF {
        return wtype::err_new(wtype::ErrorKind.Validation,
            if is_atomic { "atomic memory offset overflow" } else { "memory offset overflow" });
    }
    let _, e = pop_expect(m, st, wtype::index_val_type(mt.index_type));
    return e;
}

fn function_reference_heap(m: const wdec::Module&, features: const wtype::FeatureSet&, func: u32, type_idx: u32) -> wtype::HeapType {
    if !features.function_references { return wtype::heap_abstract(wtype::HeapKind.Func); }
    if features.custom_descriptors {
        if func >= m.imported_funcs || m.imports[wdec::func_import(m, func)].kind == wdec::ImportKindTag.ExactFunc {
            return wtype::heap_exact(type_idx);
        }
    }
    return wtype::heap_defined(type_idx);
}

fn validate_const_expr(
    m: const wdec::Module&,
    features: const wtype::FeatureSet&,
    expr: wdec::ExprSpan,
    expected: wtype::ValType,
    max_global_idx: u32,
    declared_funcs: const bool[:],
) -> wtype::Error {
    var stack: wtype::ValType[>..<] = [];
    for i in expr.start..expr.start + expr.len {
        let ins = m.insns[i];
        let op = ins.opcode;
        if op == 0x0B {
            if i != expr.start + expr.len - 1 {
                return wtype::err_new(wtype::ErrorKind.Validation, "unexpected end in constant expression");
            }
            break;
        } else if op == 0x41 {
            stack.push(wtype::vt_i32());
        } else if op == 0x42 {
            stack.push(wtype::vt_i64());
        } else if op == 0x43 {
            stack.push(wtype::vt_f32());
        } else if op == 0x44 {
            stack.push(wtype::vt_f64());
        } else if op == 0xFD0C {
            if !features.simd128 { return disabled_feature(); }
            stack.push(wtype::vt_v128());
        } else if op == 0x23 {
            if ins.a >= max_global_idx {
                return wtype::err_new(wtype::ErrorKind.Validation, "constant global must be immutable import");
            }
            let gt, ok = wdec::mod_global_type(m, ins.a);
            if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "global index out of bounds"); }
            if gt.mutable {
                return wtype::err_new(wtype::ErrorKind.Validation, "constant global must be immutable import");
            }
            stack.push(gt.value);
        } else if op == 0xD0 {
            let etype = validate_value_type(m, features, wtype::vt_ref(wtype::RefType { nullable: true, heap: wdec::heap_immediate(ins) }));
            if !wtype::err_is_ok(etype) { return etype; }
            stack.push(wtype::vt_ref(wtype::RefType { nullable: true, heap: wdec::heap_immediate(ins) }));
        } else if op == 0xD2 {
            if !features.reference_types { return disabled_feature(); }
            let tidx, ok = wdec::mod_func_type_idx(m, ins.a);
            if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "ref.func index out of bounds"); }
            let h = function_reference_heap(m, features, ins.a, tidx);
            stack.push(wtype::vt_ref(wtype::RefType { nullable: !features.function_references, heap: h }));
        } else if op == 0x6A || op == 0x6B || op == 0x6C {
            if !features.extended_const { return disabled_feature(); }
            if stack.len < 2 { return wtype::err_new(wtype::ErrorKind.Validation, "type mismatch in constant expression"); }
            let b = stack.pop();
            let a = stack.pop();
            if a.kind != wtype::ValKind.I32 || b.kind != wtype::ValKind.I32 {
                return wtype::err_new(wtype::ErrorKind.Validation, "type mismatch in i32 extended const");
            }
            stack.push(wtype::vt_i32());
        } else if op == 0x7C || op == 0x7D || op == 0x7E {
            if !features.extended_const { return disabled_feature(); }
            if stack.len < 2 { return wtype::err_new(wtype::ErrorKind.Validation, "type mismatch in constant expression"); }
            let b = stack.pop();
            let a = stack.pop();
            if a.kind != wtype::ValKind.I64 || b.kind != wtype::ValKind.I64 {
                return wtype::err_new(wtype::ErrorKind.Validation, "type mismatch in i64 extended const");
            }
            stack.push(wtype::vt_i64());
        } else if op == 0xFB1C {
            // ref.i31
            if !features.gc { return disabled_feature(); }
            if stack.len < 1 || stack.pop().kind != wtype::ValKind.I32 {
                return wtype::err_new(wtype::ErrorKind.Validation, "ref.i31 expects i32");
            }
            stack.push(wtype::vt_ref(wtype::RefType { nullable: false, heap: wtype::heap_abstract(wtype::HeapKind.I31) }));
        } else if op == 0xFB00 || op == 0xFB01 || op == 0xFB20 || op == 0xFB21 {
            // struct.new / struct.new_default / struct.new_desc / struct.new_default_desc
            if !features.gc { return disabled_feature(); }
            if (ins.a as i64) >= m.subtypes.len {
                return wtype::err_new(wtype::ErrorKind.Validation, "type index out of bounds");
            }
            if m.subtypes[ins.a].comp_kind != wtype::CompositeKind.Struct {
                return wtype::err_new(wtype::ErrorKind.Validation, "invalid struct type in const expr");
            }
            let st_rec = m.subtypes[ins.a];
            if st_rec.has_descriptor && (op == 0xFB00 || op == 0xFB01) {
                return wtype::err_new(wtype::ErrorKind.Validation, "described struct requires descriptor constructor");
            }
            if op == 0xFB20 || op == 0xFB21 {
                if !features.custom_descriptors || !st_rec.has_descriptor {
                    return wtype::err_new(wtype::ErrorKind.Validation, "struct has no descriptor");
                }
                if stack.len < 1 { return wtype::err_new(wtype::ErrorKind.Validation, "missing descriptor operand"); }
                let dv = stack.pop();
                if !val_matches(m, dv, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_exact(st_rec.descriptor) })) {
                    return wtype::err_new(wtype::ErrorKind.Validation, "descriptor type mismatch");
                }
            }
            if op == 0xFB00 || op == 0xFB20 {
                if stack.len < st_rec.len1 { return wtype::err_new(wtype::ErrorKind.Validation, "struct.new operand underflow"); }
                var fi = st_rec.len1 - 1;
                while fi >= 0 {
                    let fv = stack.pop();
                    let ft = m.fields[st_rec.start1 + fi];
                    if !val_matches(m, fv, wtype::storage_unpacked(ft.storage)) {
                        return wtype::err_new(wtype::ErrorKind.Validation, "struct.new field type mismatch");
                    }
                    fi -= 1;
                }
            } else {
                for fi in 0..st_rec.len1 {
                    let ft = m.fields[st_rec.start1 + fi];
                    if ft.storage.kind == wtype::StorageKind.Val && !wtype::vt_is_defaultable(ft.storage.val_type) {
                        return wtype::err_new(wtype::ErrorKind.Validation, "struct.new_default on non-defaultable field");
                    }
                }
            }
            let h = if features.custom_descriptors { wtype::heap_exact(ins.a) } else { wtype::heap_defined(ins.a) };
            stack.push(wtype::vt_ref(wtype::RefType { nullable: false, heap: h }));
        } else if op == 0xFB06 || op == 0xFB07 || op == 0xFB08 {
            // array.new / array.new_default / array.new_fixed
            if !features.gc { return disabled_feature(); }
            if (ins.a as i64) >= m.subtypes.len || m.subtypes[ins.a].comp_kind != wtype::CompositeKind.Array {
                return wtype::err_new(wtype::ErrorKind.Validation, "invalid array type in const expr");
            }
            let ft = m.fields[m.subtypes[ins.a].start1];
            if op == 0xFB06 {
                if stack.len < 2 { return wtype::err_new(wtype::ErrorKind.Validation, "array.new underflow"); }
                if stack.pop().kind != wtype::ValKind.I32 { return wtype::err_new(wtype::ErrorKind.Validation, "array.new len must be i32"); }
                if !val_matches(m, stack.pop(), wtype::storage_unpacked(ft.storage)) {
                    return wtype::err_new(wtype::ErrorKind.Validation, "array.new element type mismatch");
                }
            } else if op == 0xFB07 {
                if stack.len < 1 || stack.pop().kind != wtype::ValKind.I32 {
                    return wtype::err_new(wtype::ErrorKind.Validation, "array.new_default len must be i32");
                }
                if ft.storage.kind == wtype::StorageKind.Val && !wtype::vt_is_defaultable(ft.storage.val_type) {
                    return wtype::err_new(wtype::ErrorKind.Validation, "array.new_default non-defaultable");
                }
            } else {
                let n: i64 = ins.b;
                if stack.len < n { return wtype::err_new(wtype::ErrorKind.Validation, "array.new_fixed underflow"); }
                for _ in 0..n {
                    if !val_matches(m, stack.pop(), wtype::storage_unpacked(ft.storage)) {
                        return wtype::err_new(wtype::ErrorKind.Validation, "array.new_fixed element type mismatch");
                    }
                }
            }
            let h = if features.custom_descriptors { wtype::heap_exact(ins.a) } else { wtype::heap_defined(ins.a) };
            stack.push(wtype::vt_ref(wtype::RefType { nullable: false, heap: h }));
        } else if op == 0xFB1A {
            // any.convert_extern
            if !features.gc { return disabled_feature(); }
            if stack.len < 1 { return wtype::err_new(wtype::ErrorKind.Validation, "any.convert_extern underflow"); }
            let v = stack.pop();
            if !val_matches(m, v, wtype::vt_externref()) {
                return wtype::err_new(wtype::ErrorKind.Validation, "any.convert_extern expects externref");
            }
            stack.push(wtype::vt_ref(wtype::RefType { nullable: v.ref_type.nullable, heap: wtype::heap_abstract(wtype::HeapKind.Any) }));
        } else if op == 0xFB1B {
            // extern.convert_any
            if !features.gc { return disabled_feature(); }
            if stack.len < 1 { return wtype::err_new(wtype::ErrorKind.Validation, "extern.convert_any underflow"); }
            let v = stack.pop();
            if !val_matches(m, v, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.Any) })) {
                return wtype::err_new(wtype::ErrorKind.Validation, "extern.convert_any expects anyref");
            }
            stack.push(wtype::vt_ref(wtype::RefType { nullable: v.ref_type.nullable, heap: wtype::heap_abstract(wtype::HeapKind.Extern) }));
        } else {
            return wtype::err_new(wtype::ErrorKind.Validation, "invalid constant expression instruction");
        }
    }
    if stack.len == 0 { return wtype::err_new(wtype::ErrorKind.Validation, "operand stack underflow"); }
    if !val_matches(m, stack[stack.len - 1], expected) {
        return wtype::err_new(wtype::ErrorKind.Validation, "operand type mismatch");
    }
    if stack.len != 1 { return wtype::err_new(wtype::ErrorKind.Validation, "extra operands at end"); }
    return wtype::err_ok();
}

fn validate_simd_insn(
    m: const wdec::Module&,
    features: const wtype::FeatureSet&,
    st: ValState&,
    ins: wdec::Instruction,
    max_stack: i64,
) -> wtype::Error {
    if !features.simd128 {
        return disabled_feature();
    }
    let op = ins.opcode;
    if op >= 0xFA00 && op <= 0xFA13 && !features.relaxed_simd {
        return disabled_feature();
    }
    if wdec::simd_unary(op) || wdec::simd_ternary(op) || op < 0xFD00 {
        let inputs: i64 = if wdec::simd_unary(op) { 1 } else if wdec::simd_ternary(op) { 3 } else { 2 };
        for i in inputs {
            let _, e = pop_expect(m, st, wtype::vt_v128());
            if !wtype::err_is_ok(e) { return e; }
        }
        return push_op(st, op_val(wtype::vt_v128()), max_stack);
    }
    let sub = op & 0xFF;
    // SIMD memory instructions check the complete immediate before
    // touching the stack. Error order is observable for invalid modules.
    let lane_access = sub >= 84 && sub <= 91;
    if sub <= 11 || lane_access || sub == 92 || sub == 93 {
        let align = natural_align_log2(op);
        if ins.a > align {
            return wtype::err_new(wtype::ErrorKind.Validation, "SIMD memory alignment too large");
        }
        if lane_access && ins.aux >= ((16 as u32) >> align) {
            return wtype::err_new(wtype::ErrorKind.Validation, "SIMD lane out of bounds");
        }
        let mt, ok = wdec::mod_memory_type(m, ins.b);
        if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "SIMD memory index out of bounds"); }
        if mt.index_type == wtype::IndexType.I32 && ins.u64_val > 0xFFFFFFFF {
            return wtype::err_new(wtype::ErrorKind.Validation, "SIMD memory offset overflow");
        }
        if sub == 11 || lane_access {
            let _, ev = pop_expect(m, st, wtype::vt_v128());
            if !wtype::err_is_ok(ev) { return ev; }
        }
        let _, ea = pop_expect(m, st, wtype::index_val_type(mt.index_type));
        if !wtype::err_is_ok(ea) { return ea; }
        if sub == 11 || (lane_access && sub >= 88) { return wtype::err_ok(); }
        return push_op(st, op_val(wtype::vt_v128()), max_stack);
    }
    // v128.const: 12
    if sub == 12 {
        return push_op(st, op_val(wtype::vt_v128()), max_stack);
    }
    // i8x16.shuffle: 13
    if sub == 13 {
        // A lane index uses five bits. Reject any high bits in either half.
        if ((ins.u64_val | ins.u64_val2) & 0xE0E0E0E0E0E0E0E0) != 0 {
            return wtype::err_new(wtype::ErrorKind.Validation, "SIMD shuffle lane out of bounds");
        }
        let _, e1 = pop_expect(m, st, wtype::vt_v128());
        if !wtype::err_is_ok(e1) { return e1; }
        let _, e2 = pop_expect(m, st, wtype::vt_v128());
        if !wtype::err_is_ok(e2) { return e2; }
        return push_op(st, op_val(wtype::vt_v128()), max_stack);
    }
    // Splats: 15..20
    if sub >= 15 && sub <= 20 {
        var elt = wtype::vt_i32();
        if sub == 18 { elt = wtype::vt_i64(); }
        else if sub == 19 { elt = wtype::vt_f32(); }
        else if sub == 20 { elt = wtype::vt_f64(); }
        let _, e = pop_expect(m, st, elt);
        if !wtype::err_is_ok(e) { return e; }
        return push_op(st, op_val(wtype::vt_v128()), max_stack);
    }
    // Extract/replace lane: 21..34
    if sub >= 21 && sub <= 34 {
        var max_lanes: u32 = 16;
        var is_replace = false;
        var elt = wtype::vt_i32();
        if sub == 21 || sub == 22 { max_lanes = 16; elt = wtype::vt_i32(); }
        else if sub == 23 { max_lanes = 16; is_replace = true; elt = wtype::vt_i32(); }
        else if sub == 24 || sub == 25 { max_lanes = 8; elt = wtype::vt_i32(); }
        else if sub == 26 { max_lanes = 8; is_replace = true; elt = wtype::vt_i32(); }
        else if sub == 27 { max_lanes = 4; elt = wtype::vt_i32(); }
        else if sub == 28 { max_lanes = 4; is_replace = true; elt = wtype::vt_i32(); }
        else if sub == 29 { max_lanes = 2; elt = wtype::vt_i64(); }
        else if sub == 30 { max_lanes = 2; is_replace = true; elt = wtype::vt_i64(); }
        else if sub == 31 { max_lanes = 4; elt = wtype::vt_f32(); }
        else if sub == 32 { max_lanes = 4; is_replace = true; elt = wtype::vt_f32(); }
        else if sub == 33 { max_lanes = 2; elt = wtype::vt_f64(); }
        else { max_lanes = 2; is_replace = true; elt = wtype::vt_f64(); }
        if ins.a >= max_lanes {
            return wtype::err_new(wtype::ErrorKind.Validation, "SIMD lane out of bounds");
        }
        if is_replace {
            let _, e1 = pop_expect(m, st, elt);
            if !wtype::err_is_ok(e1) { return e1; }
            let _, e2 = pop_expect(m, st, wtype::vt_v128());
            if !wtype::err_is_ok(e2) { return e2; }
            return push_op(st, op_val(wtype::vt_v128()), max_stack);
        }
        let _, e1 = pop_expect(m, st, wtype::vt_v128());
        if !wtype::err_is_ok(e1) { return e1; }
        return push_op(st, op_val(elt), max_stack);
    }
    // v128 -> i32 (any_true, all_true, bitmask): 83, 99, 100, 131, 132, 163, 164, 195, 196
    if sub == 83 || sub == 99 || sub == 100 || sub == 131 || sub == 132 || sub == 163 || sub == 164 || sub == 195 || sub == 196 {
        let _, e1 = pop_expect(m, st, wtype::vt_v128());
        if !wtype::err_is_ok(e1) { return e1; }
        return push_op(st, op_val(wtype::vt_i32()), max_stack);
    }
    // Shifts (v128, i32) -> v128: 107..109, 139..141, 171..173, 203..205
    if (sub >= 107 && sub <= 109) || (sub >= 139 && sub <= 141) || (sub >= 171 && sub <= 173) || (sub >= 203 && sub <= 205) {
        let _, e1 = pop_expect(m, st, wtype::vt_i32());
        if !wtype::err_is_ok(e1) { return e1; }
        let _, e2 = pop_expect(m, st, wtype::vt_v128());
        if !wtype::err_is_ok(e2) { return e2; }
        return push_op(st, op_val(wtype::vt_v128()), max_stack);
    }
    // All remaining fixed SIMD instructions are binary (v128, v128) -> v128
    let _, e1 = pop_expect(m, st, wtype::vt_v128());
    if !wtype::err_is_ok(e1) { return e1; }
    let _, e2 = pop_expect(m, st, wtype::vt_v128());
    if !wtype::err_is_ok(e2) { return e2; }
    return push_op(st, op_val(wtype::vt_v128()), max_stack);
}

fn validate_array_segment(m: const wdec::Module&, storage: wtype::StorageType, segment: u32, data: bool) -> wtype::Error {
    if data {
        if segment >= m.data.len { return wtype::err_new(wtype::ErrorKind.Validation, "data segment index out of bounds"); }
        if storage.kind == wtype::StorageKind.Val && storage.val_type.kind == wtype::ValKind.Ref {
            return wtype::err_new(wtype::ErrorKind.Validation, "array data needs numeric storage");
        }
    } else {
        if segment >= m.elements.len { return wtype::err_new(wtype::ErrorKind.Validation, "element segment index out of bounds"); }
        if storage.kind != wtype::StorageKind.Val || storage.val_type.kind != wtype::ValKind.Ref
            || !ref_matches(m, m.elements[segment].ref_type, storage.val_type.ref_type) {
            return wtype::err_new(wtype::ErrorKind.Validation, "array element segment type mismatch");
        }
    }
    return wtype::err_ok();
}

fn pop_cast_descriptor(m: const wdec::Module&, st: ValState&, target: wtype::HeapType) -> wtype::Error {
    let exact = target.kind == wtype::HeapKind.ExactDefined;
    if !exact && target.kind != wtype::HeapKind.Defined {
        return wtype::err_new(wtype::ErrorKind.Validation, "descriptor cast needs defined struct");
    }
    if target.idx >= m.subtypes.len { return wtype::err_new(wtype::ErrorKind.Validation, "type index out of bounds"); }
    if !m.subtypes[target.idx].has_descriptor {
        return wtype::err_new(wtype::ErrorKind.Validation, "cast type has no descriptor");
    }
    let d = m.subtypes[target.idx].descriptor;
    let heap = if exact { wtype::heap_exact(d) } else { wtype::heap_defined(d) };
    let _, err = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: heap }));
    return err;
}

fn validate_gc_insn(
    m: const wdec::Module&,
    features: const wtype::FeatureSet&,
    st: ValState&,
    ins: wdec::Instruction,
    max_stack: i64,
) -> wtype::Error {
    if !features.gc {
        return disabled_feature();
    }
    let sub = ins.opcode & 0xFF;
    if sub == 0 || sub == 1 || sub == 32 || sub == 33 {
        // struct.new / struct.new_default / struct.new_desc / struct.new_default_desc
        if (ins.a as i64) >= m.subtypes.len || m.subtypes[ins.a].comp_kind != wtype::CompositeKind.Struct {
            return wtype::err_new(wtype::ErrorKind.Validation, "invalid struct type index");
        }
        let sr = m.subtypes[ins.a];
        if sr.has_descriptor && (sub == 0 || sub == 1) {
            return wtype::err_new(wtype::ErrorKind.Validation, "described struct requires descriptor constructor");
        }
        if sub == 32 || sub == 33 {
            if !features.custom_descriptors || !sr.has_descriptor {
                return wtype::err_new(wtype::ErrorKind.Validation, "struct has no descriptor");
            }
            let _, ed = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_exact(sr.descriptor) }));
            if !wtype::err_is_ok(ed) { return ed; }
        }
        if sub == 0 || sub == 32 {
            var fi = sr.len1 - 1;
            while fi >= 0 {
                let ft = m.fields[sr.start1 + fi];
                let _, ef = pop_expect(m, st, wtype::storage_unpacked(ft.storage));
                if !wtype::err_is_ok(ef) { return ef; }
                fi -= 1;
            }
        } else {
            for fi in 0..sr.len1 {
                let ft = m.fields[sr.start1 + fi];
                if ft.storage.kind == wtype::StorageKind.Val && !wtype::vt_is_defaultable(ft.storage.val_type) {
                    return wtype::err_new(wtype::ErrorKind.Validation, "nondefaultable struct field");
                }
            }
        }
        let h = if features.custom_descriptors { wtype::heap_exact(ins.a) } else { wtype::heap_defined(ins.a) };
        return push_op(st, op_val(wtype::vt_ref(wtype::RefType { nullable: false, heap: h })), max_stack);
    }
    if sub >= 2 && sub <= 5 {
        // struct.get / get_s / get_u / set
        if (ins.a as i64) >= m.subtypes.len || m.subtypes[ins.a].comp_kind != wtype::CompositeKind.Struct {
            return wtype::err_new(wtype::ErrorKind.Validation, "invalid struct type index");
        }
        let sr = m.subtypes[ins.a];
        if (ins.b as i64) >= sr.len1 {
            return wtype::err_new(wtype::ErrorKind.Validation, "struct field index out of bounds");
        }
        let ft = m.fields[sr.start1 + ins.b];
        if sub == 5 {
            if !ft.mutable { return wtype::err_new(wtype::ErrorKind.Validation, "immutable struct field"); }
            let _, ev = pop_expect(m, st, wtype::storage_unpacked(ft.storage));
            if !wtype::err_is_ok(ev) { return ev; }
            let _, er = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_defined(ins.a) }));
            return er;
        }
        if sub == 2 && ft.storage.kind != wtype::StorageKind.Val {
            return wtype::err_new(wtype::ErrorKind.Validation, "packed struct read signedness");
        }
        if (sub == 3 || sub == 4) && ft.storage.kind == wtype::StorageKind.Val {
            return wtype::err_new(wtype::ErrorKind.Validation, "struct.get_s/u on unpacked field");
        }
        let _, er = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_defined(ins.a) }));
        if !wtype::err_is_ok(er) { return er; }
        return push_op(st, op_val(wtype::storage_unpacked(ft.storage)), max_stack);
    }
    if sub == 6 || sub == 7 || sub == 8 || sub == 9 || sub == 10 {
        // array.new / array.new_default / array.new_fixed / array.new_data / array.new_elem
        if (ins.a as i64) >= m.subtypes.len || m.subtypes[ins.a].comp_kind != wtype::CompositeKind.Array {
            return wtype::err_new(wtype::ErrorKind.Validation, "invalid array type index");
        }
        let ft = m.fields[m.subtypes[ins.a].start1];
        if sub == 6 {
            let _, e1 = pop_expect(m, st, wtype::vt_i32());
            if !wtype::err_is_ok(e1) { return e1; }
            let _, e2 = pop_expect(m, st, wtype::storage_unpacked(ft.storage));
            if !wtype::err_is_ok(e2) { return e2; }
        } else if sub == 7 {
            if ft.storage.kind == wtype::StorageKind.Val && !wtype::vt_is_defaultable(ft.storage.val_type) {
                return wtype::err_new(wtype::ErrorKind.Validation, "non-defaultable array element");
            }
            let _, e1 = pop_expect(m, st, wtype::vt_i32());
            if !wtype::err_is_ok(e1) { return e1; }
        } else if sub == 8 {
            // At the height of an unreachable block all further operands
            // are polymorphic. Only actual stack entries need checking.
            let frame = st.ctrls[st.ctrls.len - 1];
            for _ in 0..ins.b {
                if frame.unreachable && st.stack.len == frame.height { break; }
                let _, ev = pop_expect(m, st, wtype::storage_unpacked(ft.storage));
                if !wtype::err_is_ok(ev) { return ev; }
            }
        } else {
            let seg = validate_array_segment(m, ft.storage, ins.b, sub == 9);
            if !wtype::err_is_ok(seg) { return seg; }
            let _, e1 = pop_expect(m, st, wtype::vt_i32());
            if !wtype::err_is_ok(e1) { return e1; }
            let _, e2 = pop_expect(m, st, wtype::vt_i32());
            if !wtype::err_is_ok(e2) { return e2; }
        }
        let h = if features.custom_descriptors { wtype::heap_exact(ins.a) } else { wtype::heap_defined(ins.a) };
        return push_op(st, op_val(wtype::vt_ref(wtype::RefType { nullable: false, heap: h })), max_stack);
    }
    if sub >= 11 && sub <= 14 {
        // array.get / get_s / get_u / set
        if (ins.a as i64) >= m.subtypes.len || m.subtypes[ins.a].comp_kind != wtype::CompositeKind.Array {
            return wtype::err_new(wtype::ErrorKind.Validation, "invalid array type index");
        }
        let ft = m.fields[m.subtypes[ins.a].start1];
        if sub == 14 {
            if !ft.mutable { return wtype::err_new(wtype::ErrorKind.Validation, "immutable array element"); }
            let _, e1 = pop_expect(m, st, wtype::storage_unpacked(ft.storage));
            if !wtype::err_is_ok(e1) { return e1; }
            let _, e2 = pop_expect(m, st, wtype::vt_i32());
            if !wtype::err_is_ok(e2) { return e2; }
            let _, e3 = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_defined(ins.a) }));
            return e3;
        }
        if (sub == 11) != (ft.storage.kind == wtype::StorageKind.Val) {
            return wtype::err_new(wtype::ErrorKind.Validation, "array.get packing mismatch");
        }
        let _, e1 = pop_expect(m, st, wtype::vt_i32());
        if !wtype::err_is_ok(e1) { return e1; }
        let _, e2 = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_defined(ins.a) }));
        if !wtype::err_is_ok(e2) { return e2; }
        return push_op(st, op_val(wtype::storage_unpacked(ft.storage)), max_stack);
    }
    if sub == 15 {
        // array.len
        let _, e1 = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.Array) }));
        if !wtype::err_is_ok(e1) { return e1; }
        return push_op(st, op_val(wtype::vt_i32()), max_stack);
    }
    if sub == 16 {
        // array.fill
        if (ins.a as i64) >= m.subtypes.len || m.subtypes[ins.a].comp_kind != wtype::CompositeKind.Array {
            return wtype::err_new(wtype::ErrorKind.Validation, "invalid array type index");
        }
        let ft = m.fields[m.subtypes[ins.a].start1];
        if !ft.mutable { return wtype::err_new(wtype::ErrorKind.Validation, "immutable array fill"); }
        let _, e1 = pop_expect(m, st, wtype::vt_i32());
        if !wtype::err_is_ok(e1) { return e1; }
        let _, e2 = pop_expect(m, st, wtype::storage_unpacked(ft.storage));
        if !wtype::err_is_ok(e2) { return e2; }
        let _, e3 = pop_expect(m, st, wtype::vt_i32());
        if !wtype::err_is_ok(e3) { return e3; }
        let _, e4 = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_defined(ins.a) }));
        return e4;
    }
    if sub == 17 {
        // array.copy
        if (ins.a as i64) >= m.subtypes.len || m.subtypes[ins.a].comp_kind != wtype::CompositeKind.Array
            || (ins.b as i64) >= m.subtypes.len || m.subtypes[ins.b].comp_kind != wtype::CompositeKind.Array {
            return wtype::err_new(wtype::ErrorKind.Validation, "invalid array type index");
        }
        let dst = m.fields[m.subtypes[ins.a].start1];
        let src = m.fields[m.subtypes[ins.b].start1];
        if !dst.mutable { return wtype::err_new(wtype::ErrorKind.Validation, "immutable array copy destination"); }
        if !val_matches(m, wtype::storage_unpacked(src.storage), wtype::storage_unpacked(dst.storage)) {
            return wtype::err_new(wtype::ErrorKind.Validation, "array copy element mismatch");
        }
        if src.storage.kind != dst.storage.kind {
            return wtype::err_new(wtype::ErrorKind.Validation, "array copy packed mismatch");
        }
        let _, e1 = pop_expect(m, st, wtype::vt_i32());
        if !wtype::err_is_ok(e1) { return e1; }
        let _, e2 = pop_expect(m, st, wtype::vt_i32());
        if !wtype::err_is_ok(e2) { return e2; }
        let _, e3 = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_defined(ins.b) }));
        if !wtype::err_is_ok(e3) { return e3; }
        let _, e4 = pop_expect(m, st, wtype::vt_i32());
        if !wtype::err_is_ok(e4) { return e4; }
        let _, e5 = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_defined(ins.a) }));
        return e5;
    }
    if sub == 18 || sub == 19 {
        // array.init_data / array.init_elem
        if (ins.a as i64) >= m.subtypes.len || m.subtypes[ins.a].comp_kind != wtype::CompositeKind.Array {
            return wtype::err_new(wtype::ErrorKind.Validation, "invalid array type index");
        }
        let dst = m.fields[m.subtypes[ins.a].start1];
        if !dst.mutable { return wtype::err_new(wtype::ErrorKind.Validation, "immutable array initialization"); }
        let seg = validate_array_segment(m, dst.storage, ins.b, sub == 18);
        if !wtype::err_is_ok(seg) { return seg; }
        let _, e1 = pop_expect(m, st, wtype::vt_i32());
        if !wtype::err_is_ok(e1) { return e1; }
        let _, e2 = pop_expect(m, st, wtype::vt_i32());
        if !wtype::err_is_ok(e2) { return e2; }
        let _, e3 = pop_expect(m, st, wtype::vt_i32());
        if !wtype::err_is_ok(e3) { return e3; }
        let _, e4 = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_defined(ins.a) }));
        return e4;
    }
    if sub >= 20 && sub <= 23 {
        // ref.test / ref.test_null / ref.cast / ref.cast_null
        let target = wdec::heap_immediate(ins);
        if !heap_valid(m, target) { return wtype::err_new(wtype::ErrorKind.Validation, "invalid heap type"); }
        let top = heap_top_kind(m, target);
        if top == wtype::HeapKind.Cont { return wtype::err_new(wtype::ErrorKind.Validation, "continuations cannot be cast"); }
        let _, e1 = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(top) }));
        if !wtype::err_is_ok(e1) { return e1; }
        if sub == 20 || sub == 21 {
            return push_op(st, op_val(wtype::vt_i32()), max_stack);
        }
        return push_op(st, op_val(wtype::vt_ref(wtype::RefType { nullable: sub == 23, heap: target })), max_stack);
    }
    if sub == 24 || sub == 25 || sub == 37 || sub == 38 {
        // br_on_cast / br_on_cast_fail / br_on_cast_desc_eq / br_on_cast_desc_eq_fail
        let source = wdec::heap_immediate(ins);
        let target = wdec::cast_target(ins);
        let lbl: i64 = ins.a;
        if lbl >= st.ctrls.len { return wtype::err_new(wtype::ErrorKind.Validation, "invalid branch depth"); }
        if sub == 37 || sub == 38 {
            if !features.custom_descriptors { return disabled_feature(); }
            let ed = pop_cast_descriptor(m, st, target);
            if !wtype::err_is_ok(ed) { return ed; }
        }
        let from_rt = wtype::RefType { nullable: (ins.aux & 1) != 0, heap: source };
        let to_rt = wtype::RefType { nullable: (ins.aux & 2) != 0, heap: target };
        let ef = validate_value_type(m, features, wtype::vt_ref(from_rt));
        if !wtype::err_is_ok(ef) { return ef; }
        let et = validate_value_type(m, features, wtype::vt_ref(to_rt));
        if !wtype::err_is_ok(et) { return et; }
        if heap_top_kind(m, target) == wtype::HeapKind.Cont {
            return wtype::err_new(wtype::ErrorKind.Validation, "continuations cannot be cast");
        }
        if sub <= 25 && !ref_matches(m, to_rt, from_rt) {
            return wtype::err_new(wtype::ErrorKind.Validation, "cast target is not a subtype");
        }
        if sub >= 37 && heap_top_kind(m, source) != wtype::HeapKind.Any {
            return wtype::err_new(wtype::ErrorKind.Validation, "cast source must have same heap hierarchy");
        }
        let _, e1 = pop_expect(m, st, wtype::vt_ref(from_rt));
        if !wtype::err_is_ok(e1) { return e1; }
        let is_fail = sub == 25 || sub == 38;
        let difference = wtype::RefType { nullable: from_rt.nullable && !to_rt.nullable, heap: from_rt.heap };
        let branch = if is_fail { difference } else { to_rt };
        let remain = if is_fail { to_rt } else { difference };
        let start, count = label_types_span(st.ctrls[st.ctrls.len - 1 - lbl]);
        if count == 0 {
            return wtype::err_new(wtype::ErrorKind.Validation,
                if sub <= 25 { "cast branch label has no reference" } else { "cast label missing result" });
        }
        if !val_matches(m, wtype::vt_ref(branch), st.block_types[start + count - 1]) {
            return wtype::err_new(wtype::ErrorKind.Validation,
                if sub <= 25 { "cast branch result mismatch" } else { "cast branch type mismatch" });
        }
        let ep = pop_block_types(m, st, start, count - 1);
        if !wtype::err_is_ok(ep) { return ep; }
        let er = push_block_types(st, start, count - 1, max_stack);
        if !wtype::err_is_ok(er) { return er; }
        return push_op(st, op_val(wtype::vt_ref(remain)), max_stack);
    }
    if sub == 26 {
        // any.convert_extern
        let v, e = pop_expect(m, st, wtype::vt_externref());
        if !wtype::err_is_ok(e) { return e; }
        return push_op(st, op_val(wtype::vt_ref(wtype::RefType { nullable: v.vt.ref_type.nullable, heap: wtype::heap_abstract(wtype::HeapKind.Any) })), max_stack);
    }
    if sub == 27 {
        // extern.convert_any
        let v, e = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.Any) }));
        if !wtype::err_is_ok(e) { return e; }
        return push_op(st, op_val(wtype::vt_ref(wtype::RefType { nullable: v.vt.ref_type.nullable, heap: wtype::heap_abstract(wtype::HeapKind.Extern) })), max_stack);
    }
    if sub == 28 {
        // ref.i31
        let _, e = pop_expect(m, st, wtype::vt_i32());
        if !wtype::err_is_ok(e) { return e; }
        return push_op(st, op_val(wtype::vt_ref(wtype::RefType { nullable: false, heap: wtype::heap_abstract(wtype::HeapKind.I31) })), max_stack);
    }
    if sub == 29 || sub == 30 {
        // i31.get_s / i31.get_u
        let _, e = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.I31) }));
        if !wtype::err_is_ok(e) { return e; }
        return push_op(st, op_val(wtype::vt_i32()), max_stack);
    }
    if sub == 34 {
        // ref.get_desc
        if !features.custom_descriptors { return disabled_feature(); }
        if ins.a >= m.subtypes.len { return wtype::err_new(wtype::ErrorKind.Validation, "type index out of bounds"); }
        if !m.subtypes[ins.a].has_descriptor {
            return wtype::err_new(wtype::ErrorKind.Validation, "struct has no descriptor");
        }
        let actual, e = pop_any(st);
        if !wtype::err_is_ok(e) { return e; }
        if !actual.unknown && !val_matches(m, actual.vt, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_defined(ins.a) })) {
            return wtype::err_new(wtype::ErrorKind.Validation, "descriptor operand type mismatch");
        }
        let exact = actual.unknown || val_matches(m, actual.vt, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_exact(ins.a) }));
        let d = m.subtypes[ins.a].descriptor;
        let h = if exact { wtype::heap_exact(d) } else { wtype::heap_defined(d) };
        return push_op(st, op_val(wtype::vt_ref(wtype::RefType { nullable: false, heap: h })), max_stack);
    }
    if sub == 35 || sub == 36 {
        // ref.cast_desc_eq / ref.cast_desc_eq_null
        if !features.custom_descriptors { return disabled_feature(); }
        let e1 = pop_cast_descriptor(m, st, wdec::heap_immediate(ins));
        if !wtype::err_is_ok(e1) { return e1; }
        let _, e2 = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.Any) }));
        if !wtype::err_is_ok(e2) { return e2; }
        return push_op(st, op_val(wtype::vt_ref(wtype::RefType { nullable: sub == 36, heap: wdec::heap_immediate(ins) })), max_stack);
    }
    return wtype::err_new(wtype::ErrorKind.Validation, "unsupported GC instruction");
}

fn validate_atomic_insn(
    m: const wdec::Module&,
    features: const wtype::FeatureSet&,
    st: ValState&,
    ins: wdec::Instruction,
    max_stack: i64,
) -> wtype::Error {
    if !features.threads {
        return disabled_feature();
    }
    let op = ins.opcode;
    let sub = op & 0xFF;
    if sub == 3 {
        return wtype::err_ok(); // atomic.fence
    }
    let align = natural_align_log2(op);
    if sub == 0 {
        // memory.atomic.notify
        let _, e1 = pop_expect(m, st, wtype::vt_i32());
        if !wtype::err_is_ok(e1) { return e1; }
        let e2 = validate_mem_access(m, st, ins, 2, true);
        if !wtype::err_is_ok(e2) { return e2; }
        return push_op(st, op_val(wtype::vt_i32()), max_stack);
    }
    if sub == 1 || sub == 2 {
        // memory.atomic.wait32 / wait64
        let _, e1 = pop_expect(m, st, wtype::vt_i64());
        if !wtype::err_is_ok(e1) { return e1; }
        let exp_t = if sub == 1 { wtype::vt_i32() } else { wtype::vt_i64() };
        let _, e2 = pop_expect(m, st, exp_t);
        if !wtype::err_is_ok(e2) { return e2; }
        let e3 = validate_mem_access(m, st, ins, align, true);
        if !wtype::err_is_ok(e3) { return e3; }
        return push_op(st, op_val(wtype::vt_i32()), max_stack);
    }
    if sub >= 16 && sub <= 22 {
        // atomic loads
        let e = validate_mem_access(m, st, ins, align, true);
        if !wtype::err_is_ok(e) { return e; }
        let res = if sub == 17 || sub == 20 || sub == 21 || sub == 22 { wtype::vt_i64() } else { wtype::vt_i32() };
        return push_op(st, op_val(res), max_stack);
    }
    if sub >= 23 && sub <= 29 {
        // atomic stores
        let val_t = if sub == 24 || sub == 27 || sub == 28 || sub == 29 { wtype::vt_i64() } else { wtype::vt_i32() };
        let _, ev = pop_expect(m, st, val_t);
        if !wtype::err_is_ok(ev) { return ev; }
        return validate_mem_access(m, st, ins, align, true);
    }
    if sub >= 30 && sub <= 71 {
        // atomic rmw
        let idx_in_grp = (sub - 30) % 7;
        let val_t = if idx_in_grp == 1 || idx_in_grp >= 4 { wtype::vt_i64() } else { wtype::vt_i32() };
        let _, ev = pop_expect(m, st, val_t);
        if !wtype::err_is_ok(ev) { return ev; }
        let em = validate_mem_access(m, st, ins, align, true);
        if !wtype::err_is_ok(em) { return em; }
        return push_op(st, op_val(val_t), max_stack);
    }
    if sub >= 72 && sub <= 78 {
        // atomic cmpxchg
        let idx_in_grp = sub - 72;
        let val_t = if idx_in_grp == 1 || idx_in_grp >= 4 { wtype::vt_i64() } else { wtype::vt_i32() };
        let _, e1 = pop_expect(m, st, val_t);
        if !wtype::err_is_ok(e1) { return e1; }
        let _, e2 = pop_expect(m, st, val_t);
        if !wtype::err_is_ok(e2) { return e2; }
        let em = validate_mem_access(m, st, ins, align, true);
        if !wtype::err_is_ok(em) { return em; }
        return push_op(st, op_val(val_t), max_stack);
    }
    return wtype::err_new(wtype::ErrorKind.Validation, "unknown atomic instruction");
}

fn validate_function_body(
    m: const wdec::Module&,
    features: const wtype::FeatureSet&,
    limits: const wtype::ResourceLimits&,
    body_idx: i64,
    st: ValState&,
) -> wtype::Error {
    st.instruction = -1;
    var err = validate_body_inner(m, features, limits, body_idx, st);
    if err.kind != wtype::ErrorKind.ResourceLimit && !wtype::err_is_ok(err) && !err.has_offset && st.instruction >= 0 && st.instruction < m.insn_offsets.len {
        err.has_offset = true;
        err.offset = m.insn_offsets[st.instruction];
    }
    return err;
}

fn begin_body(
    m: const wdec::Module&,
    features: const wtype::FeatureSet&,
    body_idx: i64,
    st: ValState&,
) -> wtype::Error {
    let tidx = m.functions[body_idx];
    let fn_ty = m.subtypes[tidx];
    let body = m.bodies[body_idx];

    st.current = FunctionBounds {};
    st.needs_stack_restore = false;
    st.has_deep_return = false;
    st.stack.clear();
    st.ctrls.clear();
    st.block_types.clear();
    st.locals.clear();
    st.local_init.clear();
    st.init_undo.clear();

    // Parameters (always initialized)
    for i in 0..fn_ty.len1 {
        st.locals.push(m.val_types[fn_ty.start1 + i]);
        st.local_init.push(true);
    }
    // Declared locals
    for i in 0..body.locals_len {
        let lt = m.local_types[body.locals_start + i];
        let etype = validate_value_type(m, features, lt);
        if !wtype::err_is_ok(etype) { return etype; }
        st.locals.push(lt);
        st.local_init.push(wtype::vt_is_defaultable(lt));
    }

    // Push function control frame
    let rs = st.block_types.len;
    for i in 0..fn_ty.len2 {
        st.block_types.push(m.val_types[fn_ty.start2 + i]);
    }
    st.ctrls.push(CtrlFrame {
        opcode: 0x00,
        params_start: rs,
        params_len: 0,
        results_start: rs,
        results_len: fn_ty.len2,
        height: 0,
        unreachable: false,
        init_mark: 0,
    });

    return wtype::err_ok();
}

fn validate_body_inner(
    m: const wdec::Module&,
    features: const wtype::FeatureSet&,
    limits: const wtype::ResourceLimits&,
    body_idx: i64,
    st: ValState&,
) -> wtype::Error {
    let init = begin_body(m, features, body_idx, st);
    if !wtype::err_is_ok(init) { return init; }
    let body = m.bodies[body_idx];
    let e = validate_body_ops(m, features, limits.max_stack_height, st, body.insns_start, body.insns_len);
    if !wtype::err_is_ok(e) { return e; }
    if st.ctrls.len != 0 {
        return wtype::err_new(wtype::ErrorKind.Validation, "unclosed control block");
    }
    return wtype::err_ok();
}

fn traced_value(m: const wdec::Module&, vt: wtype::ValType) -> bool {
    if vt.kind != wtype::ValKind.Ref { return false; }
    let top = heap_top_kind(m,vt.ref_type.heap);
    return top == wtype::HeapKind.Any || top == wtype::HeapKind.Extern;
}

fn record_operands(m: const wdec::Module&, st: ValState&, ip: i64) {
    // Bound the extra work independently of validation. If the projection
    // gets too large, omit all maps and retain checked allocation failure.
    st.root_work -= 1+st.stack.len;
    if st.root_work < 0 {
        st.record_roots = false;
        st.root_maps.clear();
        st.root_words.clear();
        return;
    }
    let start = st.root_words.len;
    var words: u32 = 0;
    for i in st.stack.len {
        let value = st.stack[st.stack.len-1-i];
        if !value.unknown && traced_value(m,value.vt) { st.root_words.push(words); }
        words += if value.vt.kind == wtype::ValKind.V128 { 2 } else { 1 };
    }
    st.root_maps.push(wdec::RootMap { ip,words,start,st.root_words.len });
}

// Batch common operations with known, concrete stack types. Stop before
// changing the stack on a mismatch so the full validator reports the exact
// instruction, including polymorphic operands and budget failures.
fn validate_plain(m: const wdec::Module&, st: ValState&, ip0: i64, end: i64, max_stack: i64, sign_ext: bool) -> i64 {
    var ip = ip0;
    let floor = st.ctrls[st.ctrls.len-1].height;
    var peak = st.current.stack_peak;
    var work = st.type_work_left;
    let mt0, has_mem0 = wdec::mod_memory_type(m, 0);
    let mem0_idx_kind = if has_mem0 && mt0.index_type == wtype::IndexType.I64 { wtype::ValKind.I64 } else { wtype::ValKind.I32 };
    let insns: const wdec::Instruction[:] = m.insns;
    let n_locals = st.locals.len;
    while ip < end {
        let ins = insns[ip];
        let op = ins.opcode;
        let top = st.stack.len;
        if op == 0x01 {
            // nop
        } else if op == 0x41 || op == 0x42 || op == 0x43 || op == 0x44 {
            if top >= max_stack { break; }
            let k = if op == 0x41 { wtype::ValKind.I32 } else if op == 0x42 { wtype::ValKind.I64 } else if op == 0x43 { wtype::ValKind.F32 } else { wtype::ValKind.F64 };
            st.stack.push(op_val(wtype::ValType { kind: k, .. }));
        } else if op == 0x1A && !st.record_codegen {
            if top <= floor { break; }
            let _ = st.stack.pop();
        } else if op >= 0x20 && op <= 0x22 {
            let idx = ins.a as i64;
            if idx >= n_locals || !st.local_init[idx] { break; }
            let vt = st.locals[idx];
            if op == 0x20 {
                if top >= max_stack { break; }
                st.stack.push(op_val(vt));
            } else {
                if top <= floor || work < 1 || vt.kind == wtype::ValKind.Ref ||
                    st.stack[top-1].unknown || st.stack[top-1].vt.kind != vt.kind { break; }
                work -= 1;
                if op == 0x21 { let _ = st.stack.pop(); }
            }
        } else if op == 0x23 || op == 0x24 {
            let gt, ok = wdec::mod_global_type(m, ins.a);
            if !ok || gt.value.kind == wtype::ValKind.Ref { break; }
            if op == 0x23 {
                if top >= max_stack { break; }
                st.stack.push(op_val(gt.value));
            } else {
                if !gt.mutable || top <= floor || work < 1 ||
                    st.stack[top-1].unknown || st.stack[top-1].vt.kind != gt.value.kind { break; }
                work -= 1;
                let _ = st.stack.pop();
            }
        } else if op >= 0x28 && op <= 0x3E {
            var idx_kind = mem0_idx_kind;
            if ins.b == 0 {
                if !has_mem0 { break; }
            } else {
                let mt, ok = wdec::mod_memory_type(m, ins.b);
                if !ok { break; }
                idx_kind = if mt.index_type == wtype::IndexType.I64 { wtype::ValKind.I64 } else { wtype::ValKind.I32 };
            }
            let nat: u32 = if op == 0x2C || op == 0x2D || op == 0x30 || op == 0x31 || op == 0x3A || op == 0x3C { 0 }
                else if op == 0x2E || op == 0x2F || op == 0x32 || op == 0x33 || op == 0x3B || op == 0x3D { 1 }
                else if op == 0x29 || op == 0x2B || op == 0x37 || op == 0x39 { 3 }
                else { 2 };
            if ins.a > nat { break; }
            if idx_kind == wtype::ValKind.I32 && ins.u64_val > 0xFFFFFFFF { break; }
            if op <= 0x35 {
                if top <= floor || work < 1 || st.stack[top-1].unknown || st.stack[top-1].vt.kind != idx_kind { break; }
                let rk = if op == 0x29 || op >= 0x30 { wtype::ValKind.I64 } else if op == 0x2A { wtype::ValKind.F32 } else if op == 0x2B { wtype::ValKind.F64 } else { wtype::ValKind.I32 };
                st.stack[top-1].vt.kind = rk;
                work -= 1;
            } else {
                if top - floor < 2 || work < 2 { break; }
                let vk = if op == 0x37 || op >= 0x3C { wtype::ValKind.I64 } else if op == 0x38 { wtype::ValKind.F32 } else if op == 0x39 { wtype::ValKind.F64 } else { wtype::ValKind.I32 };
                if st.stack[top-1].unknown || st.stack[top-1].vt.kind != vk ||
                    st.stack[top-2].unknown || st.stack[top-2].vt.kind != idx_kind { break; }
                let _ = st.stack.pop();
                let _ = st.stack.pop();
                work -= 2;
            }
        } else if op == 0x10 && !st.record_roots {
            let idx = ins.a;
            if idx < m.imported_funcs || idx-m.imported_funcs >= m.functions.len { break; }
            let t = m.functions[idx-m.imported_funcs];
            let n = m.subtypes[t].len1;
            let r = m.subtypes[t].len2;
            if top-floor < n || work < n+r || r > max_stack-(top-n) { break; }
            let start = m.subtypes[t].start1;
            var i: i64 = 0;
            while i < n {
                let kind = m.val_types[start+i].kind;
                if kind == wtype::ValKind.Ref || st.stack[top-n+i].unknown || st.stack[top-n+i].vt.kind != kind { break; }
                i += 1;
            }
            if i != n { break; }
            work -= n+r;
            st.stack.resize(top-n,op_unknown());
            for j in r { st.stack.push(op_val(m.val_types[m.subtypes[t].start2+j])); }
        } else if (op >= 0x45 && op <= 0x5a) || (op >= 0x67 && op <= 0x8a) {
            let unary = op == 0x45 || op == 0x50 || (op >= 0x67 && op <= 0x69) || (op >= 0x79 && op <= 0x7b);
            let n: i64 = if unary { 1 } else { 2 };
            let kind = if (op >= 0x50 && op <= 0x5a) || op >= 0x79 { wtype::ValKind.I64 } else { wtype::ValKind.I32 };
            if top-floor < n || work < n || st.stack[top-1].unknown || st.stack[top-1].vt.kind != kind { break; }
            if !unary {
                if st.stack[top-2].unknown || st.stack[top-2].vt.kind != kind { break; }
                let _ = st.stack.pop();
            }
            if op <= 0x5a { st.stack[top-n].vt.kind = wtype::ValKind.I32; }
            work -= n;
        } else if op == 0xA7 || op == 0xAC || op == 0xAD || (sign_ext && op >= 0xC0 && op <= 0xC4) {
            let sk = if op == 0xA7 || op >= 0xC2 { wtype::ValKind.I64 } else { wtype::ValKind.I32 };
            let dk = if op == 0xAC || op == 0xAD || op >= 0xC2 { wtype::ValKind.I64 } else { wtype::ValKind.I32 };
            if top <= floor || work < 1 || st.stack[top-1].unknown || st.stack[top-1].vt.kind != sk { break; }
            st.stack[top-1].vt.kind = dk;
            work -= 1;
        } else { break; }
        if st.stack.len > peak { peak = st.stack.len; }
        ip += 1;
    }
    if ip != ip0 {
        st.instruction = ip-1;
        st.type_work_left = work;
        if st.collect_bounds {
            st.current.stack_peak = peak;
            if st.current.maximum_nesting < st.ctrls.len { st.current.maximum_nesting = st.ctrls.len; }
        }
    }
    return ip;
}

fn validate_try_table(m: const wdec::Module&, features: const wtype::FeatureSet&, st: ValState&, ins: wdec::Instruction, max_stack: i64) -> wtype::Error {
    if !features.exception_handling {
        return disabled_feature();
    }
    let ps, pl, rs2, rl, eb = decode_block_sig(
        m,
        features,
        st,
        ins.aux == 1,
        ins.u64_val as! i64,
        wdec::block_ref_type(ins),
    );
    if !wtype::err_is_ok(eb) { return eb; }
    for ci in wdec::pool_start(ins)..wdec::pool_start(ins) + wdec::pool_len(ins) {
        let c = m.catches[ci];
        if (c.label as i64) >= st.ctrls.len {
            return wtype::err_new(wtype::ErrorKind.Validation, "invalid branch depth");
        }
        let target_cf = st.ctrls[st.ctrls.len - 1 - (c.label as i64)];
        let lstart, llen = label_types_span(target_cf);
        var expected_cnt: i64 = 0;
        if c.has_tag {
            let tg, ok = wdec::mod_tag_type(m, c.tag);
            if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "catch tag index out of bounds"); }
            let tft = m.subtypes[tg.function];
            expected_cnt = tft.len1;
            if c.kind == 1 { expected_cnt += 1; }
            if llen != expected_cnt {
                return wtype::err_new(wtype::ErrorKind.Validation, "catch target type mismatch");
            }
            for k in 0..tft.len1 {
                if !val_matches(m, m.val_types[tft.start1 + k], st.block_types[lstart + k]) {
                    return wtype::err_new(wtype::ErrorKind.Validation, "catch target type mismatch");
                }
            }
            if c.kind == 1 {
                let exn_vt = wtype::vt_ref(wtype::RefType { nullable: false, heap: wtype::heap_abstract(wtype::HeapKind.Exn) });
                if !val_matches(m, exn_vt, st.block_types[lstart + tft.len1]) {
                    return wtype::err_new(wtype::ErrorKind.Validation, "catch target type mismatch");
                }
            }
        } else {
            expected_cnt = if c.kind == 3 { 1 } else { 0 };
            if llen != expected_cnt {
                return wtype::err_new(wtype::ErrorKind.Validation, "catch target type mismatch");
            }
            if c.kind == 3 {
                let exn_vt = wtype::vt_ref(wtype::RefType { nullable: false, heap: wtype::heap_abstract(wtype::HeapKind.Exn) });
                if !val_matches(m, exn_vt, st.block_types[lstart]) {
                    return wtype::err_new(wtype::ErrorKind.Validation, "catch target type mismatch");
                }
            }
        }
    }
    let ep = pop_block_types(m, st, ps, pl);
    if !wtype::err_is_ok(ep) { return ep; }
    let h = st.stack.len;
    st.ctrls.push(CtrlFrame {
        opcode: 0x1F,
        params_start: ps,
        params_len: pl,
        results_start: rs2,
        results_len: rl,
        height: h,
        unreachable: false,
        init_mark: st.init_undo.len,
    });
    return push_block_types(st, ps, pl, max_stack);
}

fn validate_cont_insn(m: const wdec::Module&, features: const wtype::FeatureSet&, st: ValState&, ins: wdec::Instruction, max_stack: i64) -> wtype::Error {
    let op = ins.opcode;
    if !features.stack_switching {
        return disabled_feature();
    }
    if op == 0xE0 {
        if (ins.a as i64) >= m.subtypes.len || m.subtypes[ins.a].comp_kind != wtype::CompositeKind.Cont {
            return wtype::err_new(wtype::ErrorKind.Validation, "expected continuation type");
        }
        let fn_t = m.subtypes[ins.a].cont_func;
        let _, e = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_defined(fn_t) }));
        if !wtype::err_is_ok(e) { return e; }
        return push_op(st, op_val(wtype::vt_ref(wtype::RefType { nullable: false, heap: wtype::heap_defined(ins.a) })), max_stack);
    } else if op == 0xE1 {
        if ins.a >= m.subtypes.len || ins.b >= m.subtypes.len
            || m.subtypes[ins.a].comp_kind != wtype::CompositeKind.Cont || m.subtypes[ins.b].comp_kind != wtype::CompositeKind.Cont {
            return wtype::err_new(wtype::ErrorKind.Validation, "expected continuation type");
        }
        let src_ft = m.subtypes[m.subtypes[ins.a].cont_func];
        let dst_ft = m.subtypes[m.subtypes[ins.b].cont_func];
        if src_ft.len1 < dst_ft.len1 { return wtype::err_new(wtype::ErrorKind.Validation, "continuation binding arity"); }
        let bound = src_ft.len1 - dst_ft.len1;
        if !pool_subtype(m, dst_ft.start1, dst_ft.len1, src_ft.start1 + bound, src_ft.len1 - bound)
            || !pool_subtype(m, src_ft.start2, src_ft.len2, dst_ft.start2, dst_ft.len2) {
            return wtype::err_new(wtype::ErrorKind.Validation, "continuation binding variance");
        }
        let _, ec = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_defined(ins.a) }));
        if !wtype::err_is_ok(ec) { return ec; }
        let ep = pop_pool_types(m, st, src_ft.start1, bound);
        if !wtype::err_is_ok(ep) { return ep; }
        return push_op(st, op_val(wtype::vt_ref(wtype::RefType { nullable: false, heap: wtype::heap_defined(ins.b) })), max_stack);
    } else if op == 0xE2 {
        let tg, ok = wdec::mod_tag_type(m, ins.a);
        if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "suspend tag index out of bounds"); }
        let tft = m.subtypes[tg.function];
        let ep = pop_pool_types(m, st, tft.start1, tft.len1);
        if !wtype::err_is_ok(ep) { return ep; }
        return push_pool_types(m, st, tft.start2, tft.len2, max_stack);
    } else if op >= 0xE3 && op <= 0xE5 {
        if (ins.a as i64) >= m.subtypes.len || m.subtypes[ins.a].comp_kind != wtype::CompositeKind.Cont {
            return wtype::err_new(wtype::ErrorKind.Validation, "expected continuation type");
        }
        let cft = m.subtypes[m.subtypes[ins.a].cont_func];
        let handlers = validate_handlers(m, st, ins, cft);
        if !wtype::err_is_ok(handlers) { return handlers; }
        let _, ec = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_defined(ins.a) }));
        if !wtype::err_is_ok(ec) { return ec; }
        if op == 0xE3 {
            let ep = pop_pool_types(m, st, cft.start1, cft.len1);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op == 0xE4 {
            let tg, ok = wdec::mod_tag_type(m, ins.b);
            if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "resume_throw tag out of bounds"); }
            let tft = m.subtypes[tg.function];
            if tft.len2 != 0 { return wtype::err_new(wtype::ErrorKind.Validation, "resume_throw requires exception tag"); }
            let ep = pop_pool_types(m, st, tft.start1, tft.len1);
            if !wtype::err_is_ok(ep) { return ep; }
        } else {
            let _, er = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.Exn) }));
            if !wtype::err_is_ok(er) { return er; }
        }
        return push_pool_types(m, st, cft.start2, cft.len2, max_stack);
    } else {
        let tag, found = wdec::mod_tag_type(m, ins.b);
        if !found { return wtype::err_new(wtype::ErrorKind.Validation, "switch tag out of bounds"); }
        let tt = m.subtypes[tag.function];
        if tt.len1 != 0 { return wtype::err_new(wtype::ErrorKind.Validation, "switch tag must have no parameters"); }
        if ins.a >= m.subtypes.len || m.subtypes[ins.a].comp_kind != wtype::CompositeKind.Cont {
            return wtype::err_new(wtype::ErrorKind.Validation, "expected continuation type");
        }
        let cft = m.subtypes[m.subtypes[ins.a].cont_func];
        if cft.len1 == 0 { return wtype::err_new(wtype::ErrorKind.Validation, "switch continuation requires peer parameter"); }
        let peer, err = continuation_signature(m, m.val_types[cft.start1 + cft.len1 - 1], "switch peer must be continuation");
        if !wtype::err_is_ok(err) { return err; }
        if !pool_subtype(m, cft.start2, cft.len2, tt.start2, tt.len2)
            || !pool_subtype(m, tt.start2, tt.len2, peer.start2, peer.len2) {
            return wtype::err_new(wtype::ErrorKind.Validation, "switch result types mismatch");
        }
        let _, ec = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_defined(ins.a) }));
        if !wtype::err_is_ok(ec) { return ec; }
        let ep = pop_pool_types(m, st, cft.start1, cft.len1 - 1);
        if !wtype::err_is_ok(ep) { return ep; }
        return push_pool_types(m, st, peer.start1, peer.len1, max_stack);
    }
}

fn validate_bulk_insn(m: const wdec::Module&, features: const wtype::FeatureSet&, st: ValState&, ins: wdec::Instruction, max_stack: i64) -> wtype::Error {
    let sub = ins.opcode & 0xFF;
    if sub <= 7 {
        if !features.saturating_float_to_int { return disabled_feature(); }
        let src = if sub == 0 || sub == 1 || sub == 4 || sub == 5 { wtype::vt_f32() } else { wtype::vt_f64() };
        let dst = if sub <= 3 { wtype::vt_i32() } else { wtype::vt_i64() };
        let _, e = pop_expect(m, st, src);
        if !wtype::err_is_ok(e) { return e; }
        return push_op(st, op_val(dst), max_stack);
    } else if sub == 8 {
        if !features.bulk_memory { return disabled_feature(); }
        if (ins.a as i64) >= m.data.len { return wtype::err_new(wtype::ErrorKind.Validation, "data index out of bounds"); }
        let mt, ok = wdec::mod_memory_type(m, ins.b);
        if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "memory index out of bounds"); }
        let _, e1 = pop_expect(m, st, wtype::vt_i32());
        if !wtype::err_is_ok(e1) { return e1; }
        let _, e2 = pop_expect(m, st, wtype::vt_i32());
        if !wtype::err_is_ok(e2) { return e2; }
        let _, e3 = pop_expect(m, st, wtype::index_val_type(mt.index_type));
        return e3;
    } else if sub == 9 {
        if !features.bulk_memory { return disabled_feature(); }
        if (ins.a as i64) >= m.data.len { return wtype::err_new(wtype::ErrorKind.Validation, "invalid data.drop index"); }
    } else if sub == 10 {
        if !features.bulk_memory { return disabled_feature(); }
        let dst_mt, ok1 = wdec::mod_memory_type(m, ins.a);
        let src_mt, ok2 = wdec::mod_memory_type(m, ins.b);
        if !ok1 || !ok2 { return wtype::err_new(wtype::ErrorKind.Validation, "memory index out of bounds"); }
        let len_t = if dst_mt.index_type == wtype::IndexType.I64 && src_mt.index_type == wtype::IndexType.I64 { wtype::vt_i64() } else { wtype::vt_i32() };
        let _, e1 = pop_expect(m, st, len_t);
        if !wtype::err_is_ok(e1) { return e1; }
        let _, e2 = pop_expect(m, st, wtype::index_val_type(src_mt.index_type));
        if !wtype::err_is_ok(e2) { return e2; }
        let _, e3 = pop_expect(m, st, wtype::index_val_type(dst_mt.index_type));
        return e3;
    } else if sub == 11 {
        if !features.bulk_memory { return disabled_feature(); }
        let mt, ok = wdec::mod_memory_type(m, ins.a);
        if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "memory index out of bounds"); }
        let it = wtype::index_val_type(mt.index_type);
        let _, e1 = pop_expect(m, st, it);
        if !wtype::err_is_ok(e1) { return e1; }
        let _, e2 = pop_expect(m, st, wtype::vt_i32());
        if !wtype::err_is_ok(e2) { return e2; }
        let _, e3 = pop_expect(m, st, it);
        return e3;
    } else if sub == 12 {
        if !features.bulk_memory { return disabled_feature(); }
        if (ins.a as i64) >= m.elements.len { return wtype::err_new(wtype::ErrorKind.Validation, "element index out of bounds"); }
        let tt, ok = wdec::mod_table_type(m, ins.b);
        if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "table index out of bounds"); }
        if !ref_matches(m, m.elements[ins.a].ref_type, tt.element) {
            return wtype::err_new(wtype::ErrorKind.Validation, "table.init type mismatch");
        }
        let _, e1 = pop_expect(m, st, wtype::vt_i32());
        if !wtype::err_is_ok(e1) { return e1; }
        let _, e2 = pop_expect(m, st, wtype::vt_i32());
        if !wtype::err_is_ok(e2) { return e2; }
        let _, e3 = pop_expect(m, st, wtype::index_val_type(tt.index_type));
        return e3;
    } else if sub == 13 {
        if !features.bulk_memory { return disabled_feature(); }
        if (ins.a as i64) >= m.elements.len { return wtype::err_new(wtype::ErrorKind.Validation, "element index out of bounds"); }
    } else if sub == 14 {
        if !features.bulk_memory { return disabled_feature(); }
        let dst_tt, ok1 = wdec::mod_table_type(m, ins.a);
        let src_tt, ok2 = wdec::mod_table_type(m, ins.b);
        if !ok1 || !ok2 { return wtype::err_new(wtype::ErrorKind.Validation, "table index out of bounds"); }
        if !ref_matches(m, src_tt.element, dst_tt.element) {
            return wtype::err_new(wtype::ErrorKind.Validation, "table.copy type mismatch");
        }
        let len_t = if dst_tt.index_type == wtype::IndexType.I64 && src_tt.index_type == wtype::IndexType.I64 { wtype::vt_i64() } else { wtype::vt_i32() };
        let _, e1 = pop_expect(m, st, len_t);
        if !wtype::err_is_ok(e1) { return e1; }
        let _, e2 = pop_expect(m, st, wtype::index_val_type(src_tt.index_type));
        if !wtype::err_is_ok(e2) { return e2; }
        let _, e3 = pop_expect(m, st, wtype::index_val_type(dst_tt.index_type));
        return e3;
    } else if sub == 15 {
        if !features.reference_types { return disabled_feature(); }
        let tt, ok = wdec::mod_table_type(m, ins.a);
        if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "table index out of bounds"); }
        let it = wtype::index_val_type(tt.index_type);
        let _, e1 = pop_expect(m, st, it);
        if !wtype::err_is_ok(e1) { return e1; }
        let _, e2 = pop_expect(m, st, wtype::vt_ref(tt.element));
        if !wtype::err_is_ok(e2) { return e2; }
        return push_op(st, op_val(it), max_stack);
    } else if sub == 16 {
        if !features.reference_types { return disabled_feature(); }
        let tt, ok = wdec::mod_table_type(m, ins.a);
        if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "table index out of bounds"); }
        return push_op(st, op_val(wtype::index_val_type(tt.index_type)), max_stack);
    } else if sub == 17 {
        if !features.reference_types { return disabled_feature(); }
        let tt, ok = wdec::mod_table_type(m, ins.a);
        if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "table index out of bounds"); }
        let it = wtype::index_val_type(tt.index_type);
        let _, e1 = pop_expect(m, st, it);
        if !wtype::err_is_ok(e1) { return e1; }
        let _, e2 = pop_expect(m, st, wtype::vt_ref(tt.element));
        if !wtype::err_is_ok(e2) { return e2; }
        let _, e3 = pop_expect(m, st, it);
        return e3;
    } else if sub >= 19 && sub <= 22 {
        if !features.wide_arithmetic { return disabled_feature(); }
        let n_pops = if sub == 19 || sub == 20 { 4 } else { 2 };
        for _ in 0..n_pops {
            let _, e = pop_expect(m, st, wtype::vt_i64());
            if !wtype::err_is_ok(e) { return e; }
        }
        let ep1 = push_op(st, op_val(wtype::vt_i64()), max_stack);
        if !wtype::err_is_ok(ep1) { return ep1; }
        return push_op(st, op_val(wtype::vt_i64()), max_stack);
    }
    return wtype::err_ok();
}

// A streamed projection feeds this same validator one instruction at a time.
fn validate_body_ops(m: const wdec::Module&, features: const wtype::FeatureSet&, max_stack: i64,
                     st: ValState&, start_ip: i64, count_ops: i64) -> wtype::Error {
    var cursor = start_ip;
    let end = start_ip+count_ops;
    while cursor < end {
        if st.ctrls.len != 0 && st.ctrls.len <= max_stack && count_ops > 1 {
            cursor = validate_plain(m,st,cursor,end,max_stack,features.sign_extension);
            if cursor == end { break; }
        }
        let ip = cursor;
        cursor += 1;
        st.instruction = ip;
        let ins = m.insns[ip];
        let op = ins.opcode;
        if st.record_roots && (op == 0x10 || op == 0x11 || (op >= 0x13 && op <= 0x15) || op == 0xfb00 || op == 0xfb01 ||
            op == 0xfb20 || op == 0xfb21 || (op >= 0xfb06 && op <= 0xfb0a) || (op >= 0xe0 && op <= 0xe6) ||
            (st.native_boxes && op == 0xfb1a) || (st.fuel_points && op == 3)) {
            record_operands(m,st,ip);
        }

        if op == 0x00 {
            set_unreachable(st);
        } else if op == 0x01 {
            // nop
        } else if op == 0x02 || op == 0x03 || op == 0x04 {
            if op == 0x04 {
                let _, ec = pop_expect(m, st, wtype::vt_i32());
                if !wtype::err_is_ok(ec) { return ec; }
            }
            let ps, pl, rs2, rl, eb = decode_block_sig(
                m,
                features,
                st,
                ins.imm_kind == wdec::IMM_BLOCK_TYPE,
                ins.u64_val as! i64,
                wdec::block_ref_type(ins),
            );
            if !wtype::err_is_ok(eb) { return eb; }
            let ep = pop_block_types(m, st, ps, pl);
            if !wtype::err_is_ok(ep) { return ep; }
            let h = st.stack.len;
            st.ctrls.push(CtrlFrame {
                opcode: op,
                params_start: ps,
                params_len: pl,
                results_start: rs2,
                results_len: rl,
                height: h,
                unreachable: false,
                init_mark: st.init_undo.len,
            });
            let epu = push_block_types(st, ps, pl, max_stack);
            if !wtype::err_is_ok(epu) { return epu; }
        } else if op == 0x1F {
            let e = validate_try_table(m, features, st, ins, max_stack);
            if !wtype::err_is_ok(e) { return e; }
        } else if op == 0x05 {
            // else
            let idx = st.ctrls.len - 1;
            if st.ctrls[idx].opcode != 0x04 {
                return wtype::err_new(wtype::ErrorKind.Validation, "unexpected else");
            }
            let cf = st.ctrls[idx];
            let er = pop_block_types(m, st, cf.results_start, cf.results_len);
            if !wtype::err_is_ok(er) { return er; }
            if st.stack.len != cf.height {
                return wtype::err_new(wtype::ErrorKind.Validation, "extra stack operands at else");
            }
            while st.init_undo.len > cf.init_mark {
                let loc = st.init_undo.pop();
                st.local_init[loc] = false;
            }
            st.ctrls[idx].opcode = 0x05;
            st.ctrls[idx].unreachable = false;
            let epu = push_block_types(st, cf.params_start, cf.params_len, max_stack);
            if !wtype::err_is_ok(epu) { return epu; }
        } else if op == 0x0B {
            // end
            let cf = st.ctrls[st.ctrls.len - 1];
            if cf.opcode == 0x04 {
                // if without else: params must match results
                if cf.params_len != cf.results_len {
                    return wtype::err_new(wtype::ErrorKind.Validation, "if without else type mismatch");
                }
                for k in 0..cf.params_len {
                    if !val_matches(m, st.block_types[cf.params_start + k], st.block_types[cf.results_start + k]) {
                        return wtype::err_new(wtype::ErrorKind.Validation, "if without else type mismatch");
                    }
                }
            }
            let er = pop_block_types(m, st, cf.results_start, cf.results_len);
            if !wtype::err_is_ok(er) { return er; }
            if st.stack.len != cf.height {
                return wtype::err_new(wtype::ErrorKind.Validation, "extra operands at end");
            }
            while st.init_undo.len > cf.init_mark {
                let loc = st.init_undo.pop();
                st.local_init[loc] = false;
            }
            let _ = st.ctrls.pop();
            let epu = push_block_types(st, cf.results_start, cf.results_len, max_stack);
            if !wtype::err_is_ok(epu) { return epu; }
        } else if op == 0x0C || op == 0x0D {
            // br / br_if
            if (ins.a as i64) >= st.ctrls.len {
                return wtype::err_new(wtype::ErrorKind.Validation, "invalid branch depth");
            }
            if op == 0x0D {
                let _, ec = pop_expect(m, st, wtype::vt_i32());
                if !wtype::err_is_ok(ec) { return ec; }
            }
            let target = st.ctrls[st.ctrls.len - 1 - (ins.a as i64)];
            let ls, ll = label_types_span(target);
            let ep = pop_block_types(m, st, ls, ll);
            if !wtype::err_is_ok(ep) { return ep; }
            // The label arguments are already popped. Anything above the
            // destination height is discarded on the taken path only.
            if st.stack.len > target.height { st.needs_stack_restore = true; }
            if op == 0x0C {
                set_unreachable(st);
            } else {
                let epu = push_block_types(st, ls, ll, max_stack);
                if !wtype::err_is_ok(epu) { return epu; }
            }
        } else if op == 0x0E {
            // br_table
            let _, ec = pop_expect(m, st, wtype::vt_i32());
            if !wtype::err_is_ok(ec) { return ec; }
            if (ins.b as i64) >= st.ctrls.len {
                return wtype::err_new(wtype::ErrorKind.Validation, "invalid branch depth");
            }
            let def_target = st.ctrls[st.ctrls.len - 1 - (ins.b as i64)];
            let dls, dll = label_types_span(def_target);
            for ti in wdec::pool_start(ins)..wdec::pool_start(ins) + wdec::pool_len(ins) {
                let lbl: i64 = m.u32_pool[ti];
                if lbl >= st.ctrls.len {
                    return wtype::err_new(wtype::ErrorKind.Validation, "invalid branch depth");
                }
                let t = st.ctrls[st.ctrls.len - 1 - lbl];
                let tls, tll = label_types_span(t);
                if tll != dll {
                    return wtype::err_new(wtype::ErrorKind.Validation, "branch table arity mismatch");
                }
                if st.stack.len > t.height + tll { st.needs_stack_restore = true; }
                // Check the actual branch arguments against every target.
                // The default label may have a broader reference type, or
                // the stack may be polymorphic after unreachable.
                let current = st.ctrls[st.ctrls.len - 1];
                var pos = st.stack.len;
                var k = tll;
                while k > 0 {
                    if pos == current.height {
                        if current.unreachable { break; }
                        return wtype::err_new(wtype::ErrorKind.Validation, "operand stack underflow");
                    }
                    pos -= 1;
                    k -= 1;
                    let arg = st.stack[pos];
                    if !arg.unknown && !val_matches(m, arg.vt, st.block_types[tls + k]) {
                        return wtype::err_new(wtype::ErrorKind.Validation, "operand type mismatch");
                    }
                }
            }
            if st.stack.len > def_target.height + dll { st.needs_stack_restore = true; }
            let ep = pop_block_types(m, st, dls, dll);
            if !wtype::err_is_ok(ep) { return ep; }
            set_unreachable(st);
        } else if op == 0x0F {
            // return
            let root_cf = st.ctrls[0];
            let ep = pop_block_types(m, st, root_cf.results_start, root_cf.results_len);
            if !wtype::err_is_ok(ep) { return ep; }
            if st.stack.len > 0 { st.has_deep_return = true; }
            set_unreachable(st);
        } else if op == 0x08 {
            // throw
            if !features.exception_handling { return disabled_feature(); }
            let tg, ok = wdec::mod_tag_type(m, ins.a);
            if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "tag index out of bounds"); }
            let tft = m.subtypes[tg.function];
            let ep = pop_pool_types(m, st, tft.start1, tft.len1);
            if !wtype::err_is_ok(ep) { return ep; }
            set_unreachable(st);
        } else if op == 0x0A {
            // throw_ref
            if !features.exception_handling { return disabled_feature(); }
            let _, er = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.Exn) }));
            if !wtype::err_is_ok(er) { return er; }
            set_unreachable(st);
        } else if op == 0x10 || op == 0x12 {
            // call / return_call
            if op == 0x12 && !features.tail_call {
                return disabled_feature();
            }
            let callee_ty_idx, ok = wdec::mod_func_type_idx(m, ins.a);
            if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "function index out of bounds"); }
            let cft = m.subtypes[callee_ty_idx];
            let ep = pop_pool_types(m, st, cft.start1, cft.len1);
            if !wtype::err_is_ok(ep) { return ep; }
            if op == 0x12 {
                let er = check_tail_results(m, st, cft);
                if !wtype::err_is_ok(er) { return er; }
                if st.stack.len > 0 { st.has_deep_return = true; }
                set_unreachable(st);
            } else {
                let er = push_pool_types(m, st, cft.start2, cft.len2, max_stack);
                if !wtype::err_is_ok(er) { return er; }
            }
        } else if op == 0x11 || op == 0x13 {
            // call_indirect / return_call_indirect
            if op == 0x13 && !features.tail_call {
                return disabled_feature();
            }
            let tt, tok = wdec::mod_table_type(m, ins.b);
            if !tok { return wtype::err_new(wtype::ErrorKind.Validation, "table index out of bounds"); }
            if heap_top_kind(m, tt.element.heap) != wtype::HeapKind.Func {
                return wtype::err_new(wtype::ErrorKind.Validation, "call_indirect requires funcref table");
            }
            if (ins.a as i64) >= m.subtypes.len || m.subtypes[ins.a].comp_kind != wtype::CompositeKind.Func {
                return wtype::err_new(wtype::ErrorKind.Validation, "expected function type");
            }
            let _, eidx = pop_expect(m, st, wtype::index_val_type(tt.index_type));
            if !wtype::err_is_ok(eidx) { return eidx; }
            let cft = m.subtypes[ins.a];
            let ep = pop_pool_types(m, st, cft.start1, cft.len1);
            if !wtype::err_is_ok(ep) { return ep; }
            if op == 0x13 {
                let er = check_tail_results(m, st, cft);
                if !wtype::err_is_ok(er) { return er; }
                if st.stack.len > 0 { st.has_deep_return = true; }
                set_unreachable(st);
            } else {
                let er = push_pool_types(m, st, cft.start2, cft.len2, max_stack);
                if !wtype::err_is_ok(er) { return er; }
            }
        } else if op == 0x14 || op == 0x15 {
            // call_ref / return_call_ref
            if !features.function_references {
                return disabled_feature();
            }
            if op == 0x15 && !features.tail_call {
                return disabled_feature();
            }
            if (ins.a as i64) >= m.subtypes.len || m.subtypes[ins.a].comp_kind != wtype::CompositeKind.Func {
                return wtype::err_new(wtype::ErrorKind.Validation, "call_ref requires function type");
            }
            let _, erf = pop_expect(m, st, wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_defined(ins.a) }));
            if !wtype::err_is_ok(erf) { return erf; }
            let cft = m.subtypes[ins.a];
            let ep = pop_pool_types(m, st, cft.start1, cft.len1);
            if !wtype::err_is_ok(ep) { return ep; }
            if op == 0x15 {
                let er = check_tail_results(m, st, cft);
                if !wtype::err_is_ok(er) { return er; }
                set_unreachable(st);
            } else {
                let er = push_pool_types(m, st, cft.start2, cft.len2, max_stack);
                if !wtype::err_is_ok(er) { return er; }
            }
        } else if op == 0x1A {
            // drop
            let operand, e = pop_any(st);
            if st.record_codegen && operand.vt.kind == wtype::ValKind.V128 { st.vector_ops.push(ip); }
            if !wtype::err_is_ok(e) { return e; }
        } else if op == 0x1B {
            // select (untyped)
            let _, ec = pop_expect(m, st, wtype::vt_i32());
            if !wtype::err_is_ok(ec) { return ec; }
            let v2, e2 = pop_any(st);
            if !wtype::err_is_ok(e2) { return e2; }
            let v1, e1 = pop_any(st);
            if !wtype::err_is_ok(e1) { return e1; }
            if st.record_codegen && (v1.vt.kind == wtype::ValKind.V128 || v2.vt.kind == wtype::ValKind.V128) {
                st.vector_ops.push(ip);
            }
            if !v1.unknown && !v2.unknown {
                if v1.vt != v2.vt || v1.vt.kind == wtype::ValKind.Ref {
                    return wtype::err_new(wtype::ErrorKind.Validation, "invalid select types");
                }
                let ep = push_op(st, v1, max_stack);
                if !wtype::err_is_ok(ep) { return ep; }
            } else if !v1.unknown {
                if v1.vt.kind == wtype::ValKind.Ref {
                    return wtype::err_new(wtype::ErrorKind.Validation, "invalid select types");
                }
                let ep = push_op(st, v1, max_stack);
                if !wtype::err_is_ok(ep) { return ep; }
            } else if !v2.unknown {
                if v2.vt.kind == wtype::ValKind.Ref {
                    return wtype::err_new(wtype::ErrorKind.Validation, "invalid select types");
                }
                let ep = push_op(st, v2, max_stack);
                if !wtype::err_is_ok(ep) { return ep; }
            } else {
                let ep = push_op(st, op_unknown(), max_stack);
                if !wtype::err_is_ok(ep) { return ep; }
            }
        } else if op == 0x1C {
            // typed select
            if !features.reference_types { return disabled_feature(); }
            let _, ec = pop_expect(m, st, wtype::vt_i32());
            if !wtype::err_is_ok(ec) { return ec; }
            if wdec::pool_len(ins) != 1 { return wtype::err_new(wtype::ErrorKind.Validation, "select requires one type"); }
            let vt = m.val_types[wdec::pool_start(ins)];
            let etype = validate_value_type(m, features, vt);
            if !wtype::err_is_ok(etype) { return etype; }
            let _, e2 = pop_expect(m, st, vt);
            if !wtype::err_is_ok(e2) { return e2; }
            let _, e1 = pop_expect(m, st, vt);
            if !wtype::err_is_ok(e1) { return e1; }
            let ep = push_op(st, op_val(vt), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op == 0x20 || op == 0x21 || op == 0x22 {
            // local.get / set / tee
            let lidx: i64 = ins.a;
            if lidx >= st.locals.len { return wtype::err_new(wtype::ErrorKind.Validation, "local index out of bounds"); }
            let lt = st.locals[lidx];
            if op == 0x20 {
                if !st.local_init[lidx] {
                    return wtype::err_new(wtype::ErrorKind.Validation, "uninitialized nonnullable local");
                }
                let ep = push_op(st, op_val(lt), max_stack);
                if !wtype::err_is_ok(ep) { return ep; }
            } else if op == 0x21 {
                let _, e = pop_expect(m, st, lt);
                if !wtype::err_is_ok(e) { return e; }
                if !st.local_init[lidx] {
                    st.local_init[lidx] = true;
                    st.init_undo.push(lidx);
                }
            } else {
                let _, e = pop_expect(m, st, lt);
                if !wtype::err_is_ok(e) { return e; }
                if !st.local_init[lidx] {
                    st.local_init[lidx] = true;
                    st.init_undo.push(lidx);
                }
                let ep = push_op(st, op_val(lt), max_stack);
                if !wtype::err_is_ok(ep) { return ep; }
            }
        } else if op == 0x23 || op == 0x24 {
            // global.get / set
            let gt, ok = wdec::mod_global_type(m, ins.a);
            if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "global index out of bounds"); }
            if op == 0x23 {
                let ep = push_op(st, op_val(gt.value), max_stack);
                if !wtype::err_is_ok(ep) { return ep; }
            } else {
                if !gt.mutable { return wtype::err_new(wtype::ErrorKind.Validation, "immutable global write"); }
                let _, e = pop_expect(m, st, gt.value);
                if !wtype::err_is_ok(e) { return e; }
            }
        } else if op == 0x25 || op == 0x26 {
            // table.get / table.set
            if !features.reference_types { return disabled_feature(); }
            let tt, ok = wdec::mod_table_type(m, ins.a);
            if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "table index out of bounds"); }
            if op == 0x25 {
                let _, e = pop_expect(m, st, wtype::index_val_type(tt.index_type));
                if !wtype::err_is_ok(e) { return e; }
                let ep = push_op(st, op_val(wtype::vt_ref(tt.element)), max_stack);
                if !wtype::err_is_ok(ep) { return ep; }
            } else {
                let _, e1 = pop_expect(m, st, wtype::vt_ref(tt.element));
                if !wtype::err_is_ok(e1) { return e1; }
                let _, e2 = pop_expect(m, st, wtype::index_val_type(tt.index_type));
                if !wtype::err_is_ok(e2) { return e2; }
            }
        } else if op >= 0x28 && op <= 0x35 {
            // Loads
            let e = validate_mem_access(m, st, ins, natural_align_log2(op), false);
            if !wtype::err_is_ok(e) { return e; }
            var res = wtype::vt_i32();
            if op == 0x29 || (op >= 0x30 && op <= 0x35) { res = wtype::vt_i64(); }
            else if op == 0x2A { res = wtype::vt_f32(); }
            else if op == 0x2B { res = wtype::vt_f64(); }
            let ep = push_op(st, op_val(res), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op >= 0x36 && op <= 0x3E {
            // Stores
            var vt = wtype::vt_i32();
            if op == 0x37 || op == 0x3C || op == 0x3D || op == 0x3E { vt = wtype::vt_i64(); }
            else if op == 0x38 { vt = wtype::vt_f32(); }
            else if op == 0x39 { vt = wtype::vt_f64(); }
            let _, ev = pop_expect(m, st, vt);
            if !wtype::err_is_ok(ev) { return ev; }
            let em = validate_mem_access(m, st, ins, natural_align_log2(op), false);
            if !wtype::err_is_ok(em) { return em; }
        } else if op == 0x3F || op == 0x40 {
            // memory.size / memory.grow
            // The module-wide memory count already enforces multi-memory.
            // A nonexistent index is a validation error in every profile.
            let mt, ok = wdec::mod_memory_type(m, ins.a);
            if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "memory index out of bounds"); }
            let it = wtype::index_val_type(mt.index_type);
            if op == 0x40 {
                let _, e = pop_expect(m, st, it);
                if !wtype::err_is_ok(e) { return e; }
            }
            let ep = push_op(st, op_val(it), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op == 0x41 {
            let ep = push_op(st, op_val(wtype::vt_i32()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op == 0x42 {
            let ep = push_op(st, op_val(wtype::vt_i64()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op == 0x43 {
            let ep = push_op(st, op_val(wtype::vt_f32()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op == 0x44 {
            let ep = push_op(st, op_val(wtype::vt_f64()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op == 0x45 {
            // i32.eqz
            let _, e = pop_expect(m, st, wtype::vt_i32());
            if !wtype::err_is_ok(e) { return e; }
            let ep = push_op(st, op_val(wtype::vt_i32()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op >= 0x46 && op <= 0x4F {
            // i32 relops
            let _, e1 = pop_expect(m, st, wtype::vt_i32());
            if !wtype::err_is_ok(e1) { return e1; }
            let _, e2 = pop_expect(m, st, wtype::vt_i32());
            if !wtype::err_is_ok(e2) { return e2; }
            let ep = push_op(st, op_val(wtype::vt_i32()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op == 0x50 {
            // i64.eqz
            let _, e = pop_expect(m, st, wtype::vt_i64());
            if !wtype::err_is_ok(e) { return e; }
            let ep = push_op(st, op_val(wtype::vt_i32()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op >= 0x51 && op <= 0x5A {
            // i64 relops
            let _, e1 = pop_expect(m, st, wtype::vt_i64());
            if !wtype::err_is_ok(e1) { return e1; }
            let _, e2 = pop_expect(m, st, wtype::vt_i64());
            if !wtype::err_is_ok(e2) { return e2; }
            let ep = push_op(st, op_val(wtype::vt_i32()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op >= 0x5B && op <= 0x60 {
            // f32 relops
            let _, e1 = pop_expect(m, st, wtype::vt_f32());
            if !wtype::err_is_ok(e1) { return e1; }
            let _, e2 = pop_expect(m, st, wtype::vt_f32());
            if !wtype::err_is_ok(e2) { return e2; }
            let ep = push_op(st, op_val(wtype::vt_i32()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op >= 0x61 && op <= 0x66 {
            // f64 relops
            let _, e1 = pop_expect(m, st, wtype::vt_f64());
            if !wtype::err_is_ok(e1) { return e1; }
            let _, e2 = pop_expect(m, st, wtype::vt_f64());
            if !wtype::err_is_ok(e2) { return e2; }
            let ep = push_op(st, op_val(wtype::vt_i32()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op >= 0x67 && op <= 0x69 {
            // i32 unops
            let _, e = pop_expect(m, st, wtype::vt_i32());
            if !wtype::err_is_ok(e) { return e; }
            let ep = push_op(st, op_val(wtype::vt_i32()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op >= 0x6A && op <= 0x78 {
            // i32 binops
            let _, e1 = pop_expect(m, st, wtype::vt_i32());
            if !wtype::err_is_ok(e1) { return e1; }
            let _, e2 = pop_expect(m, st, wtype::vt_i32());
            if !wtype::err_is_ok(e2) { return e2; }
            let ep = push_op(st, op_val(wtype::vt_i32()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op >= 0x79 && op <= 0x7B {
            // i64 unops
            let _, e = pop_expect(m, st, wtype::vt_i64());
            if !wtype::err_is_ok(e) { return e; }
            let ep = push_op(st, op_val(wtype::vt_i64()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op >= 0x7C && op <= 0x8A {
            // i64 binops
            let _, e1 = pop_expect(m, st, wtype::vt_i64());
            if !wtype::err_is_ok(e1) { return e1; }
            let _, e2 = pop_expect(m, st, wtype::vt_i64());
            if !wtype::err_is_ok(e2) { return e2; }
            let ep = push_op(st, op_val(wtype::vt_i64()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op >= 0x8B && op <= 0x91 {
            // f32 unops
            let _, e = pop_expect(m, st, wtype::vt_f32());
            if !wtype::err_is_ok(e) { return e; }
            let ep = push_op(st, op_val(wtype::vt_f32()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op >= 0x92 && op <= 0x98 {
            // f32 binops
            let _, e1 = pop_expect(m, st, wtype::vt_f32());
            if !wtype::err_is_ok(e1) { return e1; }
            let _, e2 = pop_expect(m, st, wtype::vt_f32());
            if !wtype::err_is_ok(e2) { return e2; }
            let ep = push_op(st, op_val(wtype::vt_f32()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op >= 0x99 && op <= 0x9F {
            // f64 unops
            let _, e = pop_expect(m, st, wtype::vt_f64());
            if !wtype::err_is_ok(e) { return e; }
            let ep = push_op(st, op_val(wtype::vt_f64()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op >= 0xA0 && op <= 0xA6 {
            // f64 binops
            let _, e1 = pop_expect(m, st, wtype::vt_f64());
            if !wtype::err_is_ok(e1) { return e1; }
            let _, e2 = pop_expect(m, st, wtype::vt_f64());
            if !wtype::err_is_ok(e2) { return e2; }
            let ep = push_op(st, op_val(wtype::vt_f64()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op >= 0xA7 && op <= 0xC4 {
            // Conversions & sign extensions
            if op >= 0xC0 && !features.sign_extension {
                return disabled_feature();
            }
            var src = wtype::vt_i32();
            var dst = wtype::vt_i32();
            if op == 0xA7 { src = wtype::vt_i64(); dst = wtype::vt_i32(); }
            else if op == 0xA8 || op == 0xA9 || op == 0xBC { src = wtype::vt_f32(); dst = wtype::vt_i32(); }
            else if op == 0xAA || op == 0xAB { src = wtype::vt_f64(); dst = wtype::vt_i32(); }
            else if op == 0xAC || op == 0xAD { src = wtype::vt_i32(); dst = wtype::vt_i64(); }
            else if op == 0xAE || op == 0xAF { src = wtype::vt_f32(); dst = wtype::vt_i64(); }
            else if op == 0xB0 || op == 0xB1 || op == 0xBD { src = wtype::vt_f64(); dst = wtype::vt_i64(); }
            else if op == 0xB2 || op == 0xB3 || op == 0xBE { src = wtype::vt_i32(); dst = wtype::vt_f32(); }
            else if op == 0xB4 || op == 0xB5 { src = wtype::vt_i64(); dst = wtype::vt_f32(); }
            else if op == 0xB6 { src = wtype::vt_f64(); dst = wtype::vt_f32(); }
            else if op == 0xB7 || op == 0xB8 { src = wtype::vt_i32(); dst = wtype::vt_f64(); }
            else if op == 0xB9 || op == 0xBA || op == 0xBF { src = wtype::vt_i64(); dst = wtype::vt_f64(); }
            else if op == 0xBB { src = wtype::vt_f32(); dst = wtype::vt_f64(); }
            else if op == 0xC0 || op == 0xC1 { src = wtype::vt_i32(); dst = wtype::vt_i32(); }
            else { src = wtype::vt_i64(); dst = wtype::vt_i64(); }
            let _, e = pop_expect(m, st, src);
            if !wtype::err_is_ok(e) { return e; }
            let ep = push_op(st, op_val(dst), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op == 0xD0 {
            let etype = validate_value_type(m, features, wtype::vt_ref(wtype::RefType { nullable: true, heap: wdec::heap_immediate(ins) }));
            if !wtype::err_is_ok(etype) { return etype; }
            let ep = push_op(st, op_val(wtype::vt_ref(wtype::RefType { nullable: true, heap: wdec::heap_immediate(ins) })), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op == 0xD1 {
            if !features.reference_types { return disabled_feature(); }
            let v, e = pop_any(st);
            if !wtype::err_is_ok(e) { return e; }
            if !v.unknown && v.vt.kind != wtype::ValKind.Ref {
                return wtype::err_new(wtype::ErrorKind.Validation, "ref.is_null requires reference");
            }
            let ep = push_op(st, op_val(wtype::vt_i32()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op == 0xD2 {
            if !features.reference_types { return disabled_feature(); }
            let tidx, ok = wdec::mod_func_type_idx(m, ins.a);
            if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "ref.func index out of bounds"); }
            if (ins.a as i64) >= st.declared_funcs.len || !st.declared_funcs[ins.a] {
                return wtype::err_new(wtype::ErrorKind.Validation, "undeclared function reference");
            }
            let h = function_reference_heap(m, features, ins.a, tidx);
            let ep = push_op(st, op_val(wtype::vt_ref(wtype::RefType { nullable: !features.function_references, heap: h })), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op == 0xD3 {
            // ref.eq
            if !features.gc { return disabled_feature(); }
            let eq_vt = wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_abstract(wtype::HeapKind.Eq) });
            let _, e1 = pop_expect(m, st, eq_vt);
            if !wtype::err_is_ok(e1) { return e1; }
            let _, e2 = pop_expect(m, st, eq_vt);
            if !wtype::err_is_ok(e2) { return e2; }
            let ep = push_op(st, op_val(wtype::vt_i32()), max_stack);
            if !wtype::err_is_ok(ep) { return ep; }
        } else if op == 0xD4 {
            // ref.as_non_null
            if !features.function_references { return disabled_feature(); }
            let v, e = pop_any(st);
            if !wtype::err_is_ok(e) { return e; }
            if !v.unknown {
                if v.vt.kind != wtype::ValKind.Ref {
                    return wtype::err_new(wtype::ErrorKind.Validation, "ref.as_non_null expects reference");
                }
                let ep = push_op(st, op_val(wtype::vt_ref(wtype::RefType { nullable: false, heap: v.vt.ref_type.heap })), max_stack);
                if !wtype::err_is_ok(ep) { return ep; }
            } else {
                let ep = push_op(st, op_unknown(), max_stack);
                if !wtype::err_is_ok(ep) { return ep; }
            }
        } else if op == 0xD5 || op == 0xD6 {
            // br_on_null / br_on_non_null
            if !features.function_references { return disabled_feature(); }
            if (ins.a as i64) >= st.ctrls.len { return wtype::err_new(wtype::ErrorKind.Validation, "invalid branch depth"); }
            let v, e = pop_any(st);
            if !wtype::err_is_ok(e) { return e; }
            if !v.unknown && v.vt.kind != wtype::ValKind.Ref {
                return wtype::err_new(wtype::ErrorKind.Validation, "br_on_null/non_null expects reference");
            }
            let target = st.ctrls[st.ctrls.len - 1 - (ins.a as i64)];
            let ls, ll = label_types_span(target);
            if op == 0xD5 {
                let ep = pop_block_types(m, st, ls, ll);
                if !wtype::err_is_ok(ep) { return ep; }
                if st.stack.len > target.height { st.needs_stack_restore = true; }
                let epu = push_block_types(st, ls, ll, max_stack);
                if !wtype::err_is_ok(epu) { return epu; }
                if !v.unknown {
                    let ep2 = push_op(st, op_val(wtype::vt_ref(wtype::RefType { nullable: false, heap: v.vt.ref_type.heap })), max_stack);
                    if !wtype::err_is_ok(ep2) { return ep2; }
                } else {
                    let ep2 = push_op(st, op_unknown(), max_stack);
                    if !wtype::err_is_ok(ep2) { return ep2; }
                }
            } else {
                if ll < 1 { return wtype::err_new(wtype::ErrorKind.Validation, "br_on_non_null target must expect reference"); }
                let ep = pop_block_types(m, st, ls, ll - 1);
                if !wtype::err_is_ok(ep) { return ep; }
                if st.stack.len > target.height { st.needs_stack_restore = true; }
                let epu = push_block_types(st, ls, ll - 1, max_stack);
                if !wtype::err_is_ok(epu) { return epu; }
            }
        } else if op >= 0xE0 && op <= 0xE6 {
            let e = validate_cont_insn(m, features, st, ins, max_stack);
            if !wtype::err_is_ok(e) { return e; }
        } else if op >= 0xFC00 && op <= 0xFC16 {
            let e = validate_bulk_insn(m, features, st, ins, max_stack);
            if !wtype::err_is_ok(e) { return e; }
        } else if op >= 0xFB00 && op <= 0xFBFF {
            let e = validate_gc_insn(m, features, st, ins, max_stack);
            if !wtype::err_is_ok(e) { return e; }
        } else if (op >= 0xFD00 && op <= 0xFDFF) || (op >= 0xFA00 && op <= 0xFAFF) {
            let e = validate_simd_insn(m, features, st, ins, max_stack);
            if !wtype::err_is_ok(e) { return e; }
        } else if op >= 0xFE00 && op <= 0xFEFF {
            let e = validate_atomic_insn(m, features, st, ins, max_stack);
            if !wtype::err_is_ok(e) { return e; }
        } else {
            return wtype::err_new(wtype::ErrorKind.Validation, "unknown instruction during validation");
        }
        if st.collect_bounds {
            if st.current.stack_peak < st.stack.len { st.current.stack_peak = st.stack.len; }
            if st.current.maximum_nesting < st.ctrls.len { st.current.maximum_nesting = st.ctrls.len; }
        }
        if st.ctrls.len > max_stack || st.stack.len > max_stack {
            return wtype::err_new(wtype::ErrorKind.ResourceLimit, "validation stack limit exceeded");
        }
    }

    return wtype::err_ok();
}

fn validate_memory_type(mt: wtype::MemoryType, features: const wtype::FeatureSet&) -> wtype::Error {
    if !wtype::limits_is_valid(mt.limits) {
        return wtype::err_new(wtype::ErrorKind.Validation, "invalid memory limits");
    }
    if mt.shared {
        if !features.threads { return disabled_feature(); }
        if !mt.limits.has_max { return wtype::err_new(wtype::ErrorKind.Validation, "shared memory must declare maximum"); }
    }
    if mt.page_size_log2 != 16 {
        if !features.custom_page_sizes { return disabled_feature(); }
        if mt.page_size_log2 != 0 {
            return wtype::err_new(wtype::ErrorKind.Validation, "invalid page size");
        }
    }
    if mt.index_type == wtype::IndexType.I32
        && (mt.limits.min > 0xFFFFFFFF || (mt.limits.has_max && mt.limits.max > 0xFFFFFFFF)) {
        return wtype::err_new(wtype::ErrorKind.Validation, "memory exceeds address space");
    }
    let max_pages = wtype::memory_addressable_pages(mt);
    if mt.limits.min > max_pages {
        return wtype::err_new(wtype::ErrorKind.Validation, "memory exceeds address space");
    }
    if mt.limits.has_max && mt.limits.max > max_pages {
        return wtype::err_new(wtype::ErrorKind.Validation, "memory exceeds address space");
    }
    return wtype::err_ok();
}

fn validate_table_type(m: const wdec::Module&, tt: wtype::TableType, features: const wtype::FeatureSet&) -> wtype::Error {
    if !wtype::limits_is_valid(tt.limits) {
        return wtype::err_new(wtype::ErrorKind.Validation, "invalid table limits");
    }
    if tt.index_type == wtype::IndexType.I32 {
        if tt.limits.min > 0xFFFFFFFF || (tt.limits.has_max && tt.limits.max > 0xFFFFFFFF) {
            return wtype::err_new(wtype::ErrorKind.Validation, "table limits overflow");
        }
    }
    if tt.element != wtype::ref_funcref() {
        return validate_value_type(m, features, wtype::vt_ref(tt.element));
    }
    return wtype::err_ok();
}

fn mark_const_expr_refs(m: const wdec::Module&, expr: wdec::ExprSpan, declared: bool[>..]&) {
    for i in expr.start..expr.start + expr.len {
        let ins = m.insns[i];
        if ins.opcode == 0xD2 && (ins.a as i64) < declared.len {
            declared[ins.a] = true;
        }
    }
}

// Keep the module in declaration order. Breaking ties by source position
// puts each repeated name after its first declaration.
fn order_exports(m: const wdec::Module&, bytes: const u8[:], order: u32[>..]&) {
    for i in m.exports.len { order.push(i as u32); }
    sort(order) { a,b =>
        let x = m.exports[a].name;
        let y = m.exports[b].name;
        let cmp = compare(bytes[x.start..x.end], bytes[y.start..y.end]);
        cmp < 0 || (cmp == 0 && a < b)
    };
}

// Keep diagnostics in declaration order, even when an invalid export
// index precedes the first repeated name. Small lists need no scratch.
fn first_duplicate_export(m: const wdec::Module&, bytes: const u8[:]) -> i64 {
    fn name(i: i64) -> const u8[:] {
        let span = m.exports[i].name;
        return bytes[span.start..span.end];
    }
    let count = m.exports.len;
    if count <= 16 {
        for i in count {
            let current = name(i);
            for j in i { if name(j) == current { return i; } }
        }
        return count;
    }

    // Already ordered exports need neither the index nor a second pass.
    var next: i64 = 1;
    while next < count {
        let cmp = compare(name(next-1),name(next));
        if cmp == 0 { return next; }
        if cmp > 0 { break; }
        next += 1;
    }
    if next == count { return count; }

    var order: u32[>..] = [];
    order_exports(m, bytes, order);
    var first = count;
    for i in 1..count {
        if name(order[i-1]) == name(order[i]) { first = min(first,order[i] as i64); }
    }
    return first;
}

fn validate_module_sections(
    m: const wdec::Module&,
    features: const wtype::FeatureSet&,
    bytes: const u8[:],
    st: ValState&,
    limits: const wtype::ResourceLimits&,
) -> wtype::Error {
    let ef = wtype::features_validate(features);
    if !wtype::err_is_ok(ef) { return ef; }

    st.type_work_left = limits.max_type_work;
    let et = validate_types(m, features, limits.max_type_work);
    if !wtype::err_is_ok(et) { return et; }

    let total_funcs = wdec::mod_total_funcs(m);
    let total_tables = wdec::mod_total_tables(m);
    let total_memories = wdec::mod_total_memories(m);
    let total_globals = wdec::mod_total_globals(m);
    let total_tags = wdec::mod_total_tags(m);

    if total_memories > 1 && !features.multi_memory {
        return disabled_feature();
    }
    if total_tables > 1 && !features.reference_types {
        return disabled_feature();
    }

    // Validate imports
    for imp in m.imports {
        match imp.kind {
            Func => {
                if (imp.type_idx as i64) >= m.subtypes.len || m.subtypes[imp.type_idx].comp_kind != wtype::CompositeKind.Func {
                    return wtype::err_new(wtype::ErrorKind.Validation, "expected function type");
                }
            },
            ExactFunc => {
                if !features.custom_descriptors {
                    return disabled_feature();
                }
                if (imp.type_idx as i64) >= m.subtypes.len || m.subtypes[imp.type_idx].comp_kind != wtype::CompositeKind.Func {
                    return wtype::err_new(wtype::ErrorKind.Validation, "invalid exact imported function type");
                }
            },
            Table => {
                let ett = validate_table_type(m, imp.table_type, features);
                if !wtype::err_is_ok(ett) { return ett; }
            },
            Memory => {
                let emt = validate_memory_type(imp.mem_type, features);
                if !wtype::err_is_ok(emt) { return emt; }
            },
            Global => {
                let etype = validate_value_type(m, features, imp.global_type.value);
                if !wtype::err_is_ok(etype) { return etype; }
                if imp.global_type.mutable && !features.mutable_globals {
                    return disabled_feature();
                }
            },
            Tag => {
                if !features.exception_handling {
                    return disabled_feature();
                }
                if (imp.tag_type.function as i64) >= m.subtypes.len || m.subtypes[imp.tag_type.function].comp_kind != wtype::CompositeKind.Func {
                    return wtype::err_new(wtype::ErrorKind.Validation, "invalid imported tag function type");
                }
                if !features.stack_switching && m.subtypes[imp.tag_type.function].len2 != 0 {
                    return wtype::err_new(wtype::ErrorKind.Validation, "exception tag must have empty results");
                }
            },
        }
    }

    // Validate defined functions
    for tidx in m.functions {
        if (tidx as i64) >= m.subtypes.len || m.subtypes[tidx].comp_kind != wtype::CompositeKind.Func {
            return wtype::err_new(wtype::ErrorKind.Validation, "expected function type");
        }
    }

    // Collect declared functions (for ref.func validation)
    st.declared_funcs.clear();
    for _ in 0..total_funcs {
        st.declared_funcs.push(false);
    }
    for exp in m.exports {
        if exp.kind == wtype::ExternalKind.Func && (exp.index as i64) < st.declared_funcs.len {
            st.declared_funcs[exp.index] = true;
        }
    }
    for g in m.globals {
        mark_const_expr_refs(m, g.init, st.declared_funcs);
    }
    for tb in m.tables {
        if tb.has_init { mark_const_expr_refs(m, tb.init, st.declared_funcs); }
    }
    for el in m.elements {
        for j in el.items_start..el.items_start + el.items_len {
            mark_const_expr_refs(m, m.elem_exprs[j], st.declared_funcs);
        }
    }

    // Validate tables
    for tb in m.tables {
        let ett = validate_table_type(m, tb.ty, features);
        if !wtype::err_is_ok(ett) { return ett; }
        if tb.has_init {
            let ei = validate_const_expr(m, features, tb.init, wtype::vt_ref(tb.ty.element), m.imported_globals, st.declared_funcs);
            if !wtype::err_is_ok(ei) { return ei; }
        } else if !tb.ty.element.nullable {
            return wtype::err_new(wtype::ErrorKind.Validation, "nonnullable table requires initializer");
        }
    }

    // Validate memories
    for mem in m.memories {
        let emt = validate_memory_type(mem, features);
        if !wtype::err_is_ok(emt) { return emt; }
    }

    // Validate tags
    if m.tags.len > 0 && !features.exception_handling { return disabled_feature(); }
    for tg in m.tags {
        if (tg.function as i64) >= m.subtypes.len || m.subtypes[tg.function].comp_kind != wtype::CompositeKind.Func {
            return wtype::err_new(wtype::ErrorKind.Validation, "expected function type");
        }
        if !features.stack_switching && m.subtypes[tg.function].len2 != 0 {
            return wtype::err_new(wtype::ErrorKind.Validation, "exception tag must have empty results");
        }
    }

    // Validate globals
    for gi in m.globals.len {
        let g = m.globals[gi];
        let etype = validate_value_type(m, features, g.ty.value);
        if !wtype::err_is_ok(etype) { return etype; }
        let max_g = if features.gc { m.imported_globals + (gi as u32) } else { m.imported_globals };
        let eg = validate_const_expr(m, features, g.init, g.ty.value, max_g, st.declared_funcs);
        if !wtype::err_is_ok(eg) { return eg; }
    }

    // Validate exports (unique names + valid indices)
    let duplicate = first_duplicate_export(m, bytes);
    for exp,i in m.exports {
        if i == duplicate {
            return wtype::err_new(wtype::ErrorKind.Validation, "duplicate export");
        }
        match exp.kind {
            Func => { if exp.index >= total_funcs { return wtype::err_new(wtype::ErrorKind.Validation, "export index out of bounds"); } },
            Table => { if exp.index >= total_tables { return wtype::err_new(wtype::ErrorKind.Validation, "export index out of bounds"); } },
            Memory => { if exp.index >= total_memories { return wtype::err_new(wtype::ErrorKind.Validation, "export index out of bounds"); } },
            Global => {
                if exp.index >= total_globals { return wtype::err_new(wtype::ErrorKind.Validation, "export index out of bounds"); }
                let gt, _ = wdec::mod_global_type(m, exp.index);
                if gt.mutable && !features.mutable_globals {
                    return disabled_feature();
                }
            },
            Tag => {
                if !features.exception_handling { return disabled_feature(); }
                if exp.index >= total_tags { return wtype::err_new(wtype::ErrorKind.Validation, "export index out of bounds"); }
            },
        }
    }

    // Validate start function
    if m.has_start {
        let st_tidx, ok = wdec::mod_func_type_idx(m, m.start_func);
        if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "start index out of bounds"); }
        let sft = m.subtypes[st_tidx];
        if sft.len1 != 0 || sft.len2 != 0 {
            return wtype::err_new(wtype::ErrorKind.Validation, "start function must have empty signature");
        }
    }

    // Validate element segments
    for el in m.elements {
        if features.reference_types {
            let etype = validate_value_type(m, features, wtype::vt_ref(el.ref_type));
            if !wtype::err_is_ok(etype) { return etype; }
        }
        if el.mode == wdec::SegmentModeKind.Active {
            let tt, ok = wdec::mod_table_type(m, el.table_idx);
            if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "element table index out of bounds"); }
            if !ref_matches(m, el.ref_type, tt.element) {
                return wtype::err_new(wtype::ErrorKind.Validation, "element table type mismatch");
            }
            let eoff = validate_const_expr(m, features, el.offset_expr, wtype::index_val_type(tt.index_type), total_globals, st.declared_funcs);
            if !wtype::err_is_ok(eoff) { return eoff; }
        }
        for j in el.items_start..el.items_start + el.items_len {
            // Index-form segments predate reference types. The decoder
            // synthesizes ref.func for execution, but MVP checks only the index.
            let item = m.elem_exprs[j];
            let plain_func = el.ref_type.heap.kind == wtype::HeapKind.Func
                && (el.ref_type.nullable || features.function_references) && limits.max_stack_height >= 1;
            if el.function_indices || (plain_func && item.len == 2 && m.insns[item.start].opcode == 0xD2) {
                let idx = m.insns[item.start].a;
                let _, known = wdec::mod_func_type_idx(m, idx);
                if !known { return wtype::err_new(wtype::ErrorKind.Validation, "element function index out of bounds"); }
                if !features.reference_types { continue; }
            }
            let eitem = validate_const_expr(m, features, item, wtype::vt_ref(el.ref_type), total_globals, st.declared_funcs);
            if !wtype::err_is_ok(eitem) { return eitem; }
        }
    }

    // Validate data segments
    for d in m.data {
        if d.mode == wdec::SegmentModeKind.Active {
            let mt, ok = wdec::mod_memory_type(m, d.mem_idx);
            if !ok { return wtype::err_new(wtype::ErrorKind.Validation, "data memory index out of bounds"); }
            let eoff = validate_const_expr(m, features, d.offset_expr, wtype::index_val_type(mt.index_type), total_globals, st.declared_funcs);
            if !wtype::err_is_ok(eoff) { return eoff; }
        }
    }

    return wtype::err_ok();
}

fn retain_bounds(m: wdec::Module&, bounds: const FunctionBounds[:]) {
    for b,i in bounds {
        m.bodies[i].stack_peak = b.stack_peak;
        m.bodies[i].maximum_nesting = b.maximum_nesting;
    }
}

fn validate_for_runtime(m: wdec::Module&, features: const wtype::FeatureSet&, limits: const wtype::ResourceLimits&) -> wtype::Error {
    var st = ValState { collect_bounds: true, .. };
    let err = validate_active(m,features,limits,st,wdec::NO_BODY_CACHE,true);
    if wtype::err_is_ok(err) { retain_bounds(m,st.bounds); }
    return err;
}

// Native code from a module that only went through validate_module would
// take a dropped or selected v128 for half its width.
fn require_widths(m: const wdec::Module&) -> wtype::Error {
    if m.widths_known { return wtype::err_ok(); }
    return wtype::err_new(wtype::ErrorKind.Validation, "native code needs validate_for_codegen");
}

// drop and untyped select have no immediate carrying the operand's
// width. Preserve that information for the native stack emitter.
fn validate_for_codegen(m: wdec::Module&, features: const wtype::FeatureSet&, limits: const wtype::ResourceLimits&,
    fuel: bool = false, native_boxes: bool = false) -> wtype::Error {
    var st = ValState { record_codegen: true, collect_bounds: true, native_boxes: native_boxes, fuel_points: fuel, record_roots: fuel, .. };
    for ty in m.subtypes {
        // Non-final function hierarchies also require the native type
        // display, including modules that only re-export a subtype.
        if ty.comp_kind != wtype::CompositeKind.Func ||
            ty.has_super || !ty.final_ {
            st.record_roots = true;
            break;
        }
    }
    // A module can call a peer with a moving heap without defining
    // any heap objects itself. Its suspended frames still need maps.
    for v in m.val_types {
        if v.kind == wtype::ValKind.Ref { st.record_roots = true; break; }
    }
    // A module may suspend at a tag without declaring a continuation type.
    if !st.record_roots && wdec::mod_total_tags(m) != 0 {
        for ins in m.insns {
            if ins.opcode == 0xe2 { st.record_roots = true; break; }
        }
    }
    if st.record_roots { st.root_work = 16777216; }
    let err = validate_active(m,features,limits,st,wdec::NO_BODY_CACHE);
    if wtype::err_is_ok(err) {
        // A body containing only direct tail jumps has no suspended
        // operands, even when the target's signature has references.
        m.root_maps_complete = st.record_roots;
        m.root_maps.append(st.root_maps);
        m.root_words.append(st.root_words);
        for bi in st.restore_bodies { m.bodies[bi].needs_stack_restore = true; }
        for bi in st.deep_ret_bodies { m.bodies[bi].has_deep_return = true; }
        for ip in st.vector_ops { m.insns[ip].aux = 1; }
        m.widths_known = true;
        retain_bounds(m,st.bounds);
    }
    return err;
}

fn validate_module(m: const wdec::Module&, features: const wtype::FeatureSet&, limits: const wtype::ResourceLimits&) -> wtype::Error {
    var st = ValState {};
    return validate_active(m, features, limits, st, wdec::NO_BODY_CACHE);
}

// The worker must reconstruct exactly the caller's validation policy.
// Fuel is an execution limit. Custom decoding limits and nonstandard
// feature combinations stay on the caller.
fn body_plan(m: const wdec::Module&, size: i64, features: const wtype::FeatureSet&,
    limits: const wtype::ResourceLimits&) -> i64,i64 {
    if m.bodies.len < 2 || limits.compile_threads == 1 || (limits.compile_threads == 0 && size < 524288) {
        return 1,0;
    }
    var active: i64 = 0;
    for b in m.bodies { active += b.body_span.end-b.body_span.start; }
    if limits.compile_threads == 0 && active < 524288 { return 1,0; }
    let available = wtype::map_available();
    if available < 1 { return 1,0; }
    let threads = wtype::body_threads(limits,active,available);
    if threads < 2 { return 1,0; }
    let defaults = wtype::limits_default();
    var policy = limits;
    policy.compile_threads = 0;
    policy.has_fuel = false;
    policy.fuel = 0;
    policy.max_type_work = defaults.max_type_work;
    if policy != defaults || limits.max_type_work < 0 || limits.max_type_work > 0xffffff { return 1,0; }
    if features == wtype::features_stable_core() { return threads,0; }
    if features == wtype::features_mvp() { return threads,1; }
    if features == wtype::features_all_phase3_core() { return threads,2; }
    return 1,0;
}

// A successful body fits 24 bits of charged type work and two 20-bit
// bounds. Successful nesting is always at least one. Zero requests
// replay with the exact prefix budget and original instruction offsets.
fn body_result(m: const wdec::Module&, features: const wtype::FeatureSet&,
    limits: const wtype::ResourceLimits&, bi: i64, st: ValState&) -> u64 {
    let before = st.type_work_left;
    if before < 0 { return 0; }
    let err = validate_function_body(m,features,limits,bi,st);
    if !wtype::err_is_ok(err) { return 0; }
    let work = before-st.type_work_left;
    return ((work as u64)<<40) | ((st.current.maximum_nesting as u64)<<20) | (st.current.stack_peak as u64);
}

// Workers decode only their assigned bodies. The parent holds the
// complete validated section directory and owns the executable code.
fn validate_decoded_worker(work: wtype::OrderedWork, bytes: const u8[:], features: const wtype::FeatureSet&,
    limits: const wtype::ResourceLimits&, m: wdec::Module&) -> bool {
    var st = ValState { collect_bounds: true, .. };
    let e = validate_module_sections(m,features,bytes,st,limits);
    if !wtype::err_is_ok(e) { return false; }
    var locals: i64 = 0;
    fn visit(bi: i64) -> u64 {
        let ed = wdec::decode_single_body_into(bytes,features,limits,m,bi,locals);
        if !wtype::err_is_ok(ed) { return 0; }
        return body_result(m,features,limits,bi,st);
    }
    return wtype::map_lane(work,visit);
}

fn map_validated_bodies(m: const wdec::Module&, features: const wtype::FeatureSet&,
    limits: const wtype::ResourceLimits&, st: ValState&, out: u64[>..]&) -> bool {
    let threads,profile = body_plan(m,m.bytes.len,features,limits);
    if threads < 2 { return false; }
    let tag = (limits.max_type_work<<3) | 4 | profile;
    let before = st.type_work_left;
    let ok = wtype::map_ordered(m.bytes,tag,m.bodies.len,threads,out) { bi =>
        body_result(m,features,limits,bi,st)
    };
    st.type_work_left = before;
    return ok;
}

// Only use this immediately after decoding the same input. A caller
// passing a mutable decoded module to validate_module may have edited
// instructions since decoding, so that API checks the supplied records.
fn validate_decoded_input(m: const wdec::Module&, features: const wtype::FeatureSet&, limits: const wtype::ResourceLimits&) -> wtype::Error {
    var st = ValState {};
    return validate_active(m,features,limits,st,wdec::NO_BODY_CACHE,true);
}

fn validate_active(m: const wdec::Module&, features: const wtype::FeatureSet&, limits: const wtype::ResourceLimits&,
                    st: ValState&, cache: const wdec::CachedBodyMetrics[:], fresh: bool = false) -> wtype::Error {
    let es = validate_module_sections(m, features, m.bytes, st, limits);
    if !wtype::err_is_ok(es) { return es; }

    // The decoder accounts for declared locals. Validation also
    // charges parameters before allocating any function's local vector.
    var total: i64 = 0;
    for bi in m.bodies.len {
        let locals = if bi < cache.len && cache[bi].hit { cache[bi].total_locals as i64 } else { m.bodies[bi].locals_len };
        let count = m.subtypes[m.functions[bi]].len1 + locals;
        if count > limits.max_locals { return wtype::err_new(wtype::ErrorKind.ResourceLimit, "too many locals"); }
        total += count;
        if total > limits.max_total_locals { return wtype::err_new(wtype::ErrorKind.ResourceLimit, "too many module locals"); }
    }

    if fresh {
        var results: u64[>..] = [];
        let parallel = map_validated_bodies(m,features,limits,st,results);
        for bi in m.bodies.len {
            if bi < cache.len && cache[bi].hit { continue; }
            if parallel && results[bi] != 0 {
                let item = results[bi];
                let work = (item >> 40) as i64;
                if work <= st.type_work_left {
                    st.type_work_left -= work;
                    if st.collect_bounds {
                        st.bounds.push(FunctionBounds { (item & 0xfffff) as i64,((item>>20) & 0xfffff) as i64 });
                    }
                    continue;
                }
            }
            let eb = validate_function_body(m, features, limits, bi, st);
            if !wtype::err_is_ok(eb) { return eb; }
            if st.record_codegen && st.needs_stack_restore { st.restore_bodies.push(bi); }
            if st.record_codegen && st.has_deep_return { st.deep_ret_bodies.push(bi); }
            if st.collect_bounds { st.bounds.push(st.current); }
        }
    } else {
        for bi in m.bodies.len {
            if bi < cache.len && cache[bi].hit { continue; }
            let eb = validate_function_body(m, features, limits, bi, st);
            if !wtype::err_is_ok(eb) { return eb; }
            if st.record_codegen && st.needs_stack_restore { st.restore_bodies.push(bi); }
            if st.record_codegen && st.has_deep_return { st.deep_ret_bodies.push(bi); }
            if st.collect_bounds { st.bounds.push(st.current); }
        }
    }

    return wtype::err_ok();
}

// Keep the decoded bytes and policy in this scope. The consumer receives
// read-only borrows only after the last body passes validation.
fn with_validated_module<Visit>(bytes: const u8[:], cfg: wtype::Config) -> wtype::Error {
    let ef = wtype::features_validate(cfg.features);
    if !wtype::err_is_ok(ef) { return ef; }
    var m = wdec::Module {};
    let ed = wdec::decode_module(bytes, cfg.features, cfg.limits, m);
    if !wtype::err_is_ok(ed) { return ed; }
    var st = ValState { collect_bounds: true, .. };
    let ev = validate_active(m, cfg.features, cfg.limits, st, wdec::NO_BODY_CACHE,true);
    if !wtype::err_is_ok(ev) { return ev; }
    let decoded: const wdec::Module& = m;
    let policy: const wtype::Config& = cfg;
    let bounds: const FunctionBounds[:] = st.bounds;
    Visit(decoded, policy, bounds);
    return wtype::err_ok();
}
