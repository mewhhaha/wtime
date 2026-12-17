namespace wval;

import std;
import types.error;
import types.features;
import types.types;
import decode.module;

fn heap_valid(m: const wdec::Module&, h: wtype::HeapType) -> bool {
    match h.kind {
        Defined => (h.idx as i64) < m.subtypes.len,
        ExactDefined => (h.idx as i64) < m.subtypes.len,
        _ => true,
    }
}

fn val_valid(m: const wdec::Module&, vt: wtype::ValType) -> bool {
    if vt.kind != wtype::ValKind.Ref { return true; }
    return heap_valid(m, vt.ref_type.heap);
}

// Recursive groups are compared as units. An index within the current
// group denotes a member position. An earlier index denotes another group
// whose definition also needs to match. The worklist avoids recursion even
// for long chains of supertypes. Bases translate module-local type indices
// into the shared engine pool (both are zero during module validation).
struct GroupPair {
    left: i64,
    right: i64,
}

fn compare_type_ref(
    m: const wdec::Module&, left: i64, right: i64,
    group1: wtype::TypeGroupRec, group2: wtype::TypeGroupRec,
    pending: GroupPair[>..]&,
) -> bool {
    if left >= m.subtypes.len || right >= m.subtypes.len { return false; }
    if left >= group1.start || right >= group2.start {
        return left >= group1.start && left < group1.start + group1.len && left - group1.start == right - group2.start;
    }
    if left == right { return true; }
    let a = m.subtypes[left];
    let b = m.subtypes[right];
    if a.member_idx != b.member_idx { return false; }
    for pair in pending {
        if pair.left == a.group_idx && pair.right == b.group_idx { return true; }
    }
    pending.push(GroupPair { left: a.group_idx, right: b.group_idx });
    return true;
}

fn compare_member_value(
    m: const wdec::Module&, base1: i64, base2: i64,
    group1: wtype::TypeGroupRec, group2: wtype::TypeGroupRec,
    a: wtype::ValType, b: wtype::ValType, pending: GroupPair[>..]&,
) -> bool {
    if a.kind != b.kind { return false; }
    if a.kind != wtype::ValKind.Ref { return true; }
    let x = a.ref_type;
    let y = b.ref_type;
    if x.nullable != y.nullable || x.heap.kind != y.heap.kind { return false; }
    if x.heap.kind != wtype::HeapKind.Defined && x.heap.kind != wtype::HeapKind.ExactDefined { return true; }
    return compare_type_ref(m, base1 + x.heap.idx, base2 + y.heap.idx, group1, group2, pending);
}

fn equivalent_type(m: const wdec::Module&, base1: i64, idx1: u32, base2: i64, idx2: u32) -> bool {
    var work: i64 = 0x7fffffffffffffff;
    return equivalent_type_budgeted(m, base1, idx1, base2, idx2, work);
}

fn equivalent_type_budgeted(m: const wdec::Module&, base1: i64, idx1: u32, base2: i64, idx2: u32, work: i64&) -> bool {
    if base1 + idx1 >= m.subtypes.len || base2 + idx2 >= m.subtypes.len { return false; }
    if base1 == base2 && idx1 == idx2 { return true; }
    let lhs = m.subtypes[base1 + idx1];
    let rhs = m.subtypes[base2 + idx2];
    if lhs.member_idx != rhs.member_idx { work -= 1; return false; }
    var pending: GroupPair[>..] = [];
    pending.push(GroupPair { left: lhs.group_idx, right: rhs.group_idx });
    var pos: i64 = 0;
    while pos < pending.len {
        let g = m.type_groups[pending[pos].left];
        let h = m.type_groups[pending[pos].right];
        pos += 1;
        // Each compared member costs one visit. A new group also
        // charges for placing its members on the work list.
        if g.len != h.len { work -= 1; return false; }
        work -= g.len;
        for i in g.len {
            work -= 1;
            if work < 0 { return false; }
            let a = m.subtypes[g.start + i];
            let b = m.subtypes[h.start + i];
            if a.comp_kind != b.comp_kind || a.final_ != b.final_ || a.has_super != b.has_super
                || a.has_descriptor != b.has_descriptor || a.has_describes != b.has_describes
                || a.len1 != b.len1 || a.len2 != b.len2 { return false; }
            if a.has_super && !compare_type_ref(m, base1 + a.supertype, base2 + b.supertype, g, h, pending) { return false; }
            if a.has_descriptor && !compare_type_ref(m, base1 + a.descriptor, base2 + b.descriptor, g, h, pending) { return false; }
            if a.has_describes && !compare_type_ref(m, base1 + a.describes, base2 + b.describes, g, h, pending) { return false; }
            if a.comp_kind == wtype::CompositeKind.Func || a.comp_kind == wtype::CompositeKind.Struct {
                work -= a.len1 + a.len2;
            }
            if work < 0 { return false; }
            if a.comp_kind == wtype::CompositeKind.Func {
                for j in a.len1 {
                    if !compare_member_value(m, base1, base2, g, h, m.val_types[a.start1 + j], m.val_types[b.start1 + j], pending) { return false; }
                }
                for j in a.len2 {
                    if !compare_member_value(m, base1, base2, g, h, m.val_types[a.start2 + j], m.val_types[b.start2 + j], pending) { return false; }
                }
            } else if a.comp_kind == wtype::CompositeKind.Cont {
                if !compare_type_ref(m, base1 + a.cont_func, base2 + b.cont_func, g, h, pending) { return false; }
            } else {
                for j in a.len1 {
                    let x = m.fields[a.start1 + j];
                    let y = m.fields[b.start1 + j];
                    if x.mutable != y.mutable || x.storage.kind != y.storage.kind { return false; }
                    if x.storage.kind == wtype::StorageKind.Val
                        && !compare_member_value(m, base1, base2, g, h, x.storage.val_type, y.storage.val_type, pending) { return false; }
                }
            }
        }
    }
    return true;
}

fn defined_subtype(m: const wdec::Module&, base1: i64, sub_idx: u32, base2: i64, sup_idx: u32) -> bool {
    var work: i64 = 0x7fffffffffffffff;
    return defined_subtype_budgeted(m, base1, sub_idx, base2, sup_idx, work);
}

fn defined_subtype_budgeted(m: const wdec::Module&, base1: i64, sub_idx: u32, base2: i64, sup_idx: u32, work: i64&) -> bool {
    var cur = sub_idx;
    while base1 + cur < m.subtypes.len {
        work -= 1;
        if work < 0 { return false; }
        if equivalent_type_budgeted(m, base1, cur, base2, sup_idx, work) { return true; }
        if work < 0 { return false; }
        let st = m.subtypes[base1 + cur];
        if !st.has_super || st.supertype >= cur { return false; }
        cur = st.supertype;
    }
    return false;
}

fn heap_top_kind(m: const wdec::Module&, h: wtype::HeapType) -> wtype::HeapKind {
    match h.kind {
        Func => wtype::HeapKind.Func,
        NoFunc => wtype::HeapKind.Func,
        Extern => wtype::HeapKind.Extern,
        NoExtern => wtype::HeapKind.Extern,
        Any => wtype::HeapKind.Any,
        Eq => wtype::HeapKind.Any,
        I31 => wtype::HeapKind.Any,
        Struct => wtype::HeapKind.Any,
        Array => wtype::HeapKind.Any,
        None => wtype::HeapKind.Any,
        Exn => wtype::HeapKind.Exn,
        NoExn => wtype::HeapKind.Exn,
        Cont => wtype::HeapKind.Cont,
        NoCont => wtype::HeapKind.Cont,
        Defined => {
            if (h.idx as i64) >= m.subtypes.len { return wtype::HeapKind.Any; }
            match m.subtypes[h.idx].comp_kind {
                Func => wtype::HeapKind.Func,
                Struct => wtype::HeapKind.Any,
                Array => wtype::HeapKind.Any,
                Cont => wtype::HeapKind.Cont,
            }
        },
        ExactDefined => {
            if (h.idx as i64) >= m.subtypes.len { return wtype::HeapKind.Any; }
            match m.subtypes[h.idx].comp_kind {
                Func => wtype::HeapKind.Func,
                Struct => wtype::HeapKind.Any,
                Array => wtype::HeapKind.Any,
                Cont => wtype::HeapKind.Cont,
            }
        },
    }
}

fn heap_matches(m: const wdec::Module&, sub: wtype::HeapType, sup: wtype::HeapType) -> bool {
    var work: i64 = 0x7fffffffffffffff;
    return heap_matches_budgeted(m, sub, sup, work);
}

fn heap_matches_budgeted(m: const wdec::Module&, sub: wtype::HeapType, sup: wtype::HeapType, work: i64&) -> bool {
    if sub == sup { return true; }
    // Bottom types
    if sub.kind == wtype::HeapKind.NoFunc {
        return heap_top_kind(m, sup) == wtype::HeapKind.Func;
    }
    if sub.kind == wtype::HeapKind.NoExtern {
        return heap_top_kind(m, sup) == wtype::HeapKind.Extern;
    }
    if sub.kind == wtype::HeapKind.None {
        return heap_top_kind(m, sup) == wtype::HeapKind.Any;
    }
    if sub.kind == wtype::HeapKind.NoExn {
        return heap_top_kind(m, sup) == wtype::HeapKind.Exn;
    }
    if sub.kind == wtype::HeapKind.NoCont {
        return heap_top_kind(m, sup) == wtype::HeapKind.Cont;
    }
    // Exact target only accepts exact same type or matching bottom (handled above)
    if sup.kind == wtype::HeapKind.ExactDefined {
        return sub.kind == wtype::HeapKind.ExactDefined && equivalent_type_budgeted(m, 0, sub.idx, 0, sup.idx, work);
    }
    // Abstract supertypes
    if sup.kind == wtype::HeapKind.Any {
        return heap_top_kind(m, sub) == wtype::HeapKind.Any;
    }
    if sup.kind == wtype::HeapKind.Eq {
        if sub.kind == wtype::HeapKind.I31 || sub.kind == wtype::HeapKind.Struct || sub.kind == wtype::HeapKind.Array || sub.kind == wtype::HeapKind.Eq {
            return true;
        }
        if (sub.kind == wtype::HeapKind.Defined || sub.kind == wtype::HeapKind.ExactDefined) && (sub.idx as i64) < m.subtypes.len {
            let ck = m.subtypes[sub.idx].comp_kind;
            return ck == wtype::CompositeKind.Struct || ck == wtype::CompositeKind.Array;
        }
        return false;
    }
    if sup.kind == wtype::HeapKind.Struct {
        if (sub.kind == wtype::HeapKind.Defined || sub.kind == wtype::HeapKind.ExactDefined) && (sub.idx as i64) < m.subtypes.len {
            return m.subtypes[sub.idx].comp_kind == wtype::CompositeKind.Struct;
        }
        return false;
    }
    if sup.kind == wtype::HeapKind.Array {
        if (sub.kind == wtype::HeapKind.Defined || sub.kind == wtype::HeapKind.ExactDefined) && (sub.idx as i64) < m.subtypes.len {
            return m.subtypes[sub.idx].comp_kind == wtype::CompositeKind.Array;
        }
        return false;
    }
    if sup.kind == wtype::HeapKind.Func {
        return heap_top_kind(m, sub) == wtype::HeapKind.Func;
    }
    if sup.kind == wtype::HeapKind.Cont {
        return heap_top_kind(m, sub) == wtype::HeapKind.Cont;
    }
    if sup.kind == wtype::HeapKind.Extern {
        return sub.kind == wtype::HeapKind.Extern;
    }
    if sup.kind == wtype::HeapKind.Exn {
        return sub.kind == wtype::HeapKind.Exn;
    }
    // Defined supertype
    if sup.kind == wtype::HeapKind.Defined {
        if sub.kind == wtype::HeapKind.Defined || sub.kind == wtype::HeapKind.ExactDefined {
            if sub.idx == sup.idx { return true; }
            return defined_subtype_budgeted(m, 0, sub.idx, 0, sup.idx, work);
        }
    }
    return false;
}

fn ref_matches(m: const wdec::Module&, sub: wtype::RefType, sup: wtype::RefType) -> bool {
    if sub.nullable && !sup.nullable { return false; }
    return heap_matches(m, sub.heap, sup.heap);
}

fn val_matches(m: const wdec::Module&, sub: wtype::ValType, sup: wtype::ValType) -> bool {
    if sub.kind != sup.kind { return false; }
    if sub.kind != wtype::ValKind.Ref { return true; }
    return ref_matches(m, sub.ref_type, sup.ref_type);
}

fn storage_matches(m: const wdec::Module&, sub: wtype::StorageType, sup: wtype::StorageType) -> bool {
    if sub.kind != sup.kind { return false; }
    if sub.kind != wtype::StorageKind.Val { return true; }
    return val_matches(m, sub.val_type, sup.val_type);
}

fn validate_field_subtype(m: const wdec::Module&, sub: wtype::FieldType, sup: wtype::FieldType) -> wtype::Error {
    if sub.mutable != sup.mutable { return wtype::err_new(wtype::ErrorKind.Validation, "field mutability mismatch"); }
    if sub.storage.kind != sup.storage.kind { return wtype::err_new(wtype::ErrorKind.Validation, "packed storage mismatch"); }
    if !storage_matches(m, sub.storage, sup.storage) { return wtype::err_new(wtype::ErrorKind.Validation, "field type mismatch"); }
    if sub.mutable && !storage_matches(m, sup.storage, sub.storage) {
        return wtype::err_new(wtype::ErrorKind.Validation, "mutable field must be invariant");
    }
    return wtype::err_ok();
}

fn valid_group_value(m: const wdec::Module&, vt: wtype::ValType, end: i64) -> bool {
    if !val_valid(m, vt) { return false; }
    if vt.kind != wtype::ValKind.Ref { return true; }
    let h = vt.ref_type.heap;
    return (h.kind != wtype::HeapKind.Defined && h.kind != wtype::HeapKind.ExactDefined) || h.idx < end;
}

// The public validator reports a common diagnostic for proposal gates.
// Encoding-specific gates have separate diagnostics in the binary reader.
fn disabled_feature() -> wtype::Error {
    wtype::err_new(wtype::ErrorKind.DisabledFeature, "instruction feature disabled")
}

fn validate_value_type(m: const wdec::Module&, features: const wtype::FeatureSet&, vt: wtype::ValType) -> wtype::Error {
    if vt.kind == wtype::ValKind.V128 && !features.simd128 { return disabled_feature(); }
    if vt.kind != wtype::ValKind.Ref { return wtype::err_ok(); }
    if !features.reference_types { return disabled_feature(); }
    let h = vt.ref_type.heap;
    if !heap_valid(m, h) {
        return wtype::err_new(wtype::ErrorKind.Validation, "heap type index out of bounds");
    }
    let enabled = match h.kind {
        Func, Extern => true,
        Defined => features.function_references || features.gc,
        ExactDefined => features.custom_descriptors,
        Exn, NoExn => features.exception_handling,
        Cont, NoCont => features.stack_switching,
        _ => features.gc,
    };
    if !enabled { return disabled_feature(); }
    return wtype::err_ok();
}

fn validate_types(m: const wdec::Module&, features: const wtype::FeatureSet&, max_work: i64) -> wtype::Error {
    var work: i64 = 0;
    for i in m.subtypes.len {
        let st = m.subtypes[i];
        let g = m.type_groups[st.group_idx];
        let max_valid_idx = g.start + g.len;
        if (st.has_descriptor && st.descriptor >= m.subtypes.len) || (st.has_describes && st.describes >= m.subtypes.len) {
            return wtype::err_new(wtype::ErrorKind.Validation, "descriptor type index out of bounds");
        }
        if (!st.final_ || st.has_super) && !features.gc && !features.function_references {
            return disabled_feature();
        }
        if st.has_super {
            if (st.supertype as i64) >= i {
                return wtype::err_new(wtype::ErrorKind.Validation, "supertype must precede subtype");
            }
            let sup = m.subtypes[st.supertype];
            if sup.has_descriptor != st.has_descriptor || sup.has_describes != st.has_describes {
                return wtype::err_new(wtype::ErrorKind.Validation, "descriptor subtype square missing edge");
            }
            if sup.final_ {
                return wtype::err_new(wtype::ErrorKind.Validation, "cannot extend final type");
            }
            if st.comp_kind != sup.comp_kind {
                return wtype::err_new(wtype::ErrorKind.Validation, "supertype kind mismatch");
            }
            match st.comp_kind {
                Func => {
                    if st.len1 != sup.len1 || st.len2 != sup.len2 {
                        return wtype::err_new(wtype::ErrorKind.Validation, "function subtype arity");
                    }
                    // Contravariant params, covariant results
                    for p in 0..st.len1 {
                        if !val_matches(m, m.val_types[sup.start1 + p], m.val_types[st.start1 + p]) {
                            return wtype::err_new(wtype::ErrorKind.Validation, "function parameter variance");
                        }
                    }
                    for r in 0..st.len2 {
                        if !val_matches(m, m.val_types[st.start2 + r], m.val_types[sup.start2 + r]) {
                            return wtype::err_new(wtype::ErrorKind.Validation, "function result variance");
                        }
                    }
                },
                Struct => {
                    if st.len1 < sup.len1 {
                        return wtype::err_new(wtype::ErrorKind.Validation, "struct subtype has fewer fields");
                    }
                    for f in 0..sup.len1 {
                        let ef = validate_field_subtype(m, m.fields[st.start1 + f], m.fields[sup.start1 + f]);
                        if !wtype::err_is_ok(ef) { return ef; }
                    }
                },
                Array => {
                    let ef = validate_field_subtype(m, m.fields[st.start1], m.fields[sup.start1]);
                    if !wtype::err_is_ok(ef) { return ef; }
                },
                Cont => {
                    if !defined_subtype(m, 0, st.cont_func, 0, sup.cont_func) {
                        return wtype::err_new(wtype::ErrorKind.Validation, "continuation subtype mismatch");
                    }
                },
            }
        }
        if st.has_descriptor {
            if !features.custom_descriptors {
                return disabled_feature();
            }
            let d = m.subtypes[st.descriptor];
            if !d.has_describes || (d.describes as i64) != i {
                return wtype::err_new(wtype::ErrorKind.Validation, "descriptor reciprocity mismatch");
            }
            if st.comp_kind != wtype::CompositeKind.Struct || d.comp_kind != wtype::CompositeKind.Struct {
                return wtype::err_new(wtype::ErrorKind.Validation, "descriptor must connect struct types");
            }
            if st.final_ != d.final_ {
                return wtype::err_new(wtype::ErrorKind.Validation, "descriptor finality mismatch");
            }
            if st.has_super && (!d.has_super || d.supertype != m.subtypes[st.supertype].descriptor) {
                return wtype::err_new(wtype::ErrorKind.Validation, "descriptor subtype square mismatch");
            }
        }
        if st.has_describes {
            if !features.custom_descriptors {
                return disabled_feature();
            }
            if st.describes >= i { return wtype::err_new(wtype::ErrorKind.Validation, "describes must refer to preceding type"); }
            let target = m.subtypes[st.describes];
            if !target.has_descriptor || target.descriptor != i {
                return wtype::err_new(wtype::ErrorKind.Validation, "describes reciprocity mismatch");
            }
            if st.has_super && (!target.has_super || target.supertype != m.subtypes[st.supertype].describes) {
                return wtype::err_new(wtype::ErrorKind.Validation, "describes subtype square mismatch");
            }
        }
        match st.comp_kind {
            Func => {
                if st.len2 > 1 && !features.multi_value {
                    return disabled_feature();
                }
                for p in 0..st.len1 {
                    let vt = m.val_types[st.start1 + p];
                    if !valid_group_value(m, vt, max_valid_idx) {
                        return wtype::err_new(wtype::ErrorKind.Validation, "type reference beyond recursion group");
                    }
                    let err = validate_value_type(m, features, vt);
                    if !wtype::err_is_ok(err) { return err; }
                }
                for r in 0..st.len2 {
                    let vt = m.val_types[st.start2 + r];
                    if !valid_group_value(m, vt, max_valid_idx) {
                        return wtype::err_new(wtype::ErrorKind.Validation, "type reference beyond recursion group");
                    }
                    let err = validate_value_type(m, features, vt);
                    if !wtype::err_is_ok(err) { return err; }
                }
            },
            Struct => {
                if !features.gc {
                    return disabled_feature();
                }
                for f in 0..st.len1 {
                    let ft = m.fields[st.start1 + f];
                    if ft.storage.kind == wtype::StorageKind.Val && !valid_group_value(m, ft.storage.val_type, max_valid_idx) {
                        return wtype::err_new(wtype::ErrorKind.Validation, "type reference beyond recursion group");
                    }
                    let err = validate_value_type(m, features, wtype::storage_unpacked(ft.storage));
                    if !wtype::err_is_ok(err) { return err; }
                }
            },
            Array => {
                if !features.gc {
                    return disabled_feature();
                }
                let ft = m.fields[st.start1];
                if ft.storage.kind == wtype::StorageKind.Val && !valid_group_value(m, ft.storage.val_type, max_valid_idx) {
                    return wtype::err_new(wtype::ErrorKind.Validation, "type reference beyond recursion group");
                }
                let err = validate_value_type(m, features, wtype::storage_unpacked(ft.storage));
                if !wtype::err_is_ok(err) { return err; }
            },
            Cont => {
                if !features.stack_switching {
                    return disabled_feature();
                }
                if (st.cont_func as i64) >= max_valid_idx || m.subtypes[st.cont_func].comp_kind != wtype::CompositeKind.Func {
                    return wtype::err_new(wtype::ErrorKind.Validation, "expected function type");
                }
            },
        }
        work += 1;
        if st.comp_kind == wtype::CompositeKind.Func || st.comp_kind == wtype::CompositeKind.Struct {
            work += st.len1 + st.len2;
        }
        if work > max_work { return wtype::err_new(wtype::ErrorKind.ResourceLimit, "type validation work limit"); }
    }
    return wtype::err_ok();
}
