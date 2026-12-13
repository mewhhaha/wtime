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

fn is_defined_supertype(m: const wdec::Module&, sub_idx: u32, sup_idx: u32) -> bool {
    if sub_idx == sup_idx { return true; }
    var cur = sub_idx;
    var steps: i64 = 0;
    while steps < 1024 {
        if (cur as i64) >= m.subtypes.len { return false; }
        let st = m.subtypes[cur];
        if !st.has_super { return false; }
        if st.supertype == sup_idx { return true; }
        if st.supertype >= cur { return false; }
        cur = st.supertype;
        steps += 1;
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
        return sub.kind == wtype::HeapKind.ExactDefined && sub.idx == sup.idx;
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
            return is_defined_supertype(m, sub.idx, sup.idx);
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

fn field_matches(m: const wdec::Module&, sub: wtype::FieldType, sup: wtype::FieldType) -> bool {
    if sub.mutable != sup.mutable { return false; }
    if sub.mutable {
        return storage_matches(m, sub.storage, sup.storage) && storage_matches(m, sup.storage, sub.storage);
    }
    return storage_matches(m, sub.storage, sup.storage);
}

// Structural equality of two type indices (within same or different modules)
recursive fn heap_structurally_equal(
    m1: const wdec::Module&,
    h1: wtype::HeapType,
    m2: const wdec::Module&,
    h2: wtype::HeapType,
    depth: i64,
) -> bool {
    if h1.kind != h2.kind { return false; }
    if h1.kind != wtype::HeapKind.Defined && h1.kind != wtype::HeapKind.ExactDefined {
        return true;
    }
    return type_structurally_equal(m1, h1.idx, m2, h2.idx, depth + 1);
}

recursive fn val_structurally_equal(
    m1: const wdec::Module&,
    v1: wtype::ValType,
    m2: const wdec::Module&,
    v2: wtype::ValType,
    depth: i64,
) -> bool {
    if v1.kind != v2.kind { return false; }
    if v1.kind != wtype::ValKind.Ref { return true; }
    if v1.ref_type.nullable != v2.ref_type.nullable { return false; }
    return heap_structurally_equal(m1, v1.ref_type.heap, m2, v2.ref_type.heap, depth);
}

recursive fn field_structurally_equal(
    m1: const wdec::Module&,
    f1: wtype::FieldType,
    m2: const wdec::Module&,
    f2: wtype::FieldType,
    depth: i64,
) -> bool {
    if f1.mutable != f2.mutable { return false; }
    if f1.storage.kind != f2.storage.kind { return false; }
    if f1.storage.kind != wtype::StorageKind.Val { return true; }
    return val_structurally_equal(m1, f1.storage.val_type, m2, f2.storage.val_type, depth);
}

recursive fn type_structurally_equal(
    m1: const wdec::Module&,
    idx1: u32,
    m2: const wdec::Module&,
    idx2: u32,
    depth: i64,
) -> bool {
    if depth > 64 { return true; }
    if (idx1 as i64) >= m1.subtypes.len || (idx2 as i64) >= m2.subtypes.len { return false; }
    let s1 = m1.subtypes[idx1];
    let s2 = m2.subtypes[idx2];
    if s1.final_ != s2.final_ { return false; }
    if s1.has_super != s2.has_super { return false; }
    if s1.has_descriptor != s2.has_descriptor { return false; }
    if s1.has_describes != s2.has_describes { return false; }
    if s1.comp_kind != s2.comp_kind { return false; }
    let g1 = m1.type_groups[s1.group_idx];
    let g2 = m2.type_groups[s2.group_idx];
    if g1.len != g2.len || s1.member_idx != s2.member_idx { return false; }
    if s1.has_super && !type_structurally_equal(m1, s1.supertype, m2, s2.supertype, depth + 1) {
        return false;
    }
    match s1.comp_kind {
        Func => {
            if s1.len1 != s2.len1 || s1.len2 != s2.len2 { return false; }
            for i in 0..s1.len1 {
                if !val_structurally_equal(m1, m1.val_types[s1.start1 + i], m2, m2.val_types[s2.start1 + i], depth + 1) {
                    return false;
                }
            }
            for i in 0..s1.len2 {
                if !val_structurally_equal(m1, m1.val_types[s1.start2 + i], m2, m2.val_types[s2.start2 + i], depth + 1) {
                    return false;
                }
            }
            return true;
        },
        Struct => {
            if s1.len1 != s2.len1 { return false; }
            for i in 0..s1.len1 {
                if !field_structurally_equal(m1, m1.fields[s1.start1 + i], m2, m2.fields[s2.start1 + i], depth + 1) {
                    return false;
                }
            }
            return true;
        },
        Array => {
            return field_structurally_equal(m1, m1.fields[s1.start1], m2, m2.fields[s2.start1], depth + 1);
        },
        Cont => {
            return type_structurally_equal(m1, s1.cont_func, m2, s2.cont_func, depth + 1);
        },
    }
}

fn validate_types(m: const wdec::Module&, features: const wtype::FeatureSet&) -> wtype::Error {
    for i in m.subtypes.len {
        let st = m.subtypes[i];
        let g = m.type_groups[st.group_idx];
        let max_valid_idx = g.start + g.len;
        if (!st.final_ || st.has_super) && !features.gc {
            return wtype::err_new(wtype::ErrorKind.DisabledFeature, "subtypes require GC");
        }
        if st.has_super {
            if (st.supertype as i64) >= i {
                return wtype::err_new(wtype::ErrorKind.Validation, "supertype must precede subtype");
            }
            let sup = m.subtypes[st.supertype];
            if sup.final_ {
                return wtype::err_new(wtype::ErrorKind.Validation, "cannot subtype final type");
            }
            if st.comp_kind != sup.comp_kind {
                return wtype::err_new(wtype::ErrorKind.Validation, "subtype composite kind mismatch");
            }
            match st.comp_kind {
                Func => {
                    if st.len1 != sup.len1 || st.len2 != sup.len2 {
                        return wtype::err_new(wtype::ErrorKind.Validation, "function subtype arity mismatch");
                    }
                    // Contravariant params, covariant results
                    for p in 0..st.len1 {
                        if !val_matches(m, m.val_types[sup.start1 + p], m.val_types[st.start1 + p]) {
                            return wtype::err_new(wtype::ErrorKind.Validation, "function subtype parameter mismatch");
                        }
                    }
                    for r in 0..st.len2 {
                        if !val_matches(m, m.val_types[st.start2 + r], m.val_types[sup.start2 + r]) {
                            return wtype::err_new(wtype::ErrorKind.Validation, "function subtype result mismatch");
                        }
                    }
                },
                Struct => {
                    if st.len1 < sup.len1 {
                        return wtype::err_new(wtype::ErrorKind.Validation, "struct subtype has fewer fields");
                    }
                    for f in 0..sup.len1 {
                        if !field_matches(m, m.fields[st.start1 + f], m.fields[sup.start1 + f]) {
                            return wtype::err_new(wtype::ErrorKind.Validation, "struct subtype field mismatch");
                        }
                    }
                },
                Array => {
                    if !field_matches(m, m.fields[st.start1], m.fields[sup.start1]) {
                        return wtype::err_new(wtype::ErrorKind.Validation, "array subtype element mismatch");
                    }
                },
                Cont => {
                    if !is_defined_supertype(m, st.cont_func, sup.cont_func) {
                        return wtype::err_new(wtype::ErrorKind.Validation, "continuation subtype mismatch");
                    }
                },
            }
        }
        if st.has_descriptor {
            if !features.custom_descriptors {
                return wtype::err_new(wtype::ErrorKind.DisabledFeature, "custom descriptors disabled");
            }
            if (st.descriptor as i64) >= max_valid_idx {
                return wtype::err_new(wtype::ErrorKind.Validation, "descriptor type index out of bounds");
            }
            let d = m.subtypes[st.descriptor];
            if !d.has_describes || (d.describes as i64) != i {
                return wtype::err_new(wtype::ErrorKind.Validation, "descriptor does not describe target type");
            }
        }
        if st.has_describes {
            if !features.custom_descriptors {
                return wtype::err_new(wtype::ErrorKind.DisabledFeature, "custom descriptors disabled");
            }
            if (st.describes as i64) >= max_valid_idx {
                return wtype::err_new(wtype::ErrorKind.Validation, "describes type index out of bounds");
            }
        }
        match st.comp_kind {
            Func => {
                if st.len2 > 1 && !features.multi_value {
                    return wtype::err_new(wtype::ErrorKind.DisabledFeature, "multi-value function results disabled");
                }
                for p in 0..st.len1 {
                    let vt = m.val_types[st.start1 + p];
                    if !val_valid(m, vt) {
                        return wtype::err_new(wtype::ErrorKind.Validation, "invalid parameter value type");
                    }
                    if vt.kind == wtype::ValKind.V128 && !features.simd128 {
                        return wtype::err_new(wtype::ErrorKind.DisabledFeature, "SIMD disabled");
                    }
                    if vt.kind == wtype::ValKind.Ref && !features.reference_types {
                        return wtype::err_new(wtype::ErrorKind.DisabledFeature, "reference types disabled");
                    }
                }
                for r in 0..st.len2 {
                    let vt = m.val_types[st.start2 + r];
                    if !val_valid(m, vt) {
                        return wtype::err_new(wtype::ErrorKind.Validation, "invalid result value type");
                    }
                    if vt.kind == wtype::ValKind.V128 && !features.simd128 {
                        return wtype::err_new(wtype::ErrorKind.DisabledFeature, "SIMD disabled");
                    }
                    if vt.kind == wtype::ValKind.Ref && !features.reference_types {
                        return wtype::err_new(wtype::ErrorKind.DisabledFeature, "reference types disabled");
                    }
                }
            },
            Struct => {
                if !features.gc {
                    return wtype::err_new(wtype::ErrorKind.DisabledFeature, "GC struct types disabled");
                }
                for f in 0..st.len1 {
                    let ft = m.fields[st.start1 + f];
                    if ft.storage.kind == wtype::StorageKind.Val && !val_valid(m, ft.storage.val_type) {
                        return wtype::err_new(wtype::ErrorKind.Validation, "invalid struct field type");
                    }
                }
            },
            Array => {
                if !features.gc {
                    return wtype::err_new(wtype::ErrorKind.DisabledFeature, "GC array types disabled");
                }
                let ft = m.fields[st.start1];
                if ft.storage.kind == wtype::StorageKind.Val && !val_valid(m, ft.storage.val_type) {
                    return wtype::err_new(wtype::ErrorKind.Validation, "invalid array element type");
                }
            },
            Cont => {
                if !features.stack_switching {
                    return wtype::err_new(wtype::ErrorKind.DisabledFeature, "stack switching disabled");
                }
                if (st.cont_func as i64) >= max_valid_idx || m.subtypes[st.cont_func].comp_kind != wtype::CompositeKind.Func {
                    return wtype::err_new(wtype::ErrorKind.Validation, "continuation must reference function type");
                }
            },
        }
    }
    return wtype::err_ok();
}
