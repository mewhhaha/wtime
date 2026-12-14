namespace waot;

import types.types;

fn store_scalar(kind: wtype::ValKind) -> u8 {
    if kind == wtype::ValKind.I32 { return 0; }
    if kind == wtype::ValKind.I64 { return 1; }
    if kind == wtype::ValKind.F32 { return 2; }
    if kind == wtype::ValKind.F64 { return 3; }
    return 255;
}

// Heap tags are part of the Store wire format, independent of ValKind.
fn store_heap_tag(k: wtype::HeapKind) -> u8 {
    if k == wtype::HeapKind.Func { return 0; }
    if k == wtype::HeapKind.Extern { return 1; }
    if k == wtype::HeapKind.Any { return 3; }
    if k == wtype::HeapKind.Eq { return 4; }
    if k == wtype::HeapKind.I31 { return 5; }
    if k == wtype::HeapKind.Struct { return 6; }
    if k == wtype::HeapKind.Defined { return 14; }
    if k == wtype::HeapKind.Array { return 7; }
    if k == wtype::HeapKind.None { return 8; }
    return 255;
}

fn store_value_type(t: wtype::ValType) -> u8 {
    if t.kind == wtype::ValKind.Ref && store_heap_tag(t.ref_type.heap.kind) != 255 { return 5; }
    return store_scalar(t.kind);
}

fn store_object_type(kind: wtype::CompositeKind) -> bool {
    return kind == wtype::CompositeKind.Array || kind == wtype::CompositeKind.Struct;
}

fn store_machine_type(code: u8) -> u8 {
    if code == 5 { return 1; }
    return code;
}

// Store ABI 5 packs managed and external references into four bytes
// inside heap objects. Function references remain full machine words.
fn gc_width(s: wtype::StorageType) -> u8 {
    if s.kind == wtype::StorageKind.I8 { return 1; }
    if s.kind == wtype::StorageKind.I16 { return 2; }
    let v = s.val_type;
    if v.kind == wtype::ValKind.I64 || v.kind == wtype::ValKind.F64 ||
        (v.kind == wtype::ValKind.Ref && v.ref_type.heap.kind == wtype::HeapKind.Func) { return 8; }
    return 4;
}

fn gc_compressed(s: wtype::StorageType) -> bool {
    return s.kind == wtype::StorageKind.Val && s.val_type.kind == wtype::ValKind.Ref && gc_width(s) == 4;
}
