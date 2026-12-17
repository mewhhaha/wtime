namespace waot;

import types.types;
import decode.module;

// Flat argument and return storage reserved at the end of a Store frame.
let STORE_CALL_BYTES: i64 = 65536;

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
    if k == wtype::HeapKind.Exn { return 2; }
    if k == wtype::HeapKind.NoExn { return 11; }
    if k == wtype::HeapKind.Any { return 3; }
    if k == wtype::HeapKind.Eq { return 4; }
    if k == wtype::HeapKind.I31 { return 5; }
    if k == wtype::HeapKind.Struct { return 6; }
    if k == wtype::HeapKind.Defined { return 14; }
    if k == wtype::HeapKind.ExactDefined { return 15; }
    if k == wtype::HeapKind.Array { return 7; }
    if k == wtype::HeapKind.None { return 8; }
    if k == wtype::HeapKind.NoFunc { return 9; }
    if k == wtype::HeapKind.NoExtern { return 10; }
    if k == wtype::HeapKind.Cont { return 12; }
    if k == wtype::HeapKind.NoCont { return 13; }
    return 255;
}

fn store_function_heap(k: wtype::HeapKind) -> bool {
    return k == wtype::HeapKind.Func || k == wtype::HeapKind.NoFunc;
}

fn store_indexed(k: wtype::HeapKind) -> bool {
    return k == wtype::HeapKind.Defined || k == wtype::HeapKind.ExactDefined;
}

fn store_function_ref(m: const wdec::Module&, h: wtype::HeapType) -> bool {
    if store_indexed(h.kind) {
        return h.idx < m.subtypes.len && m.subtypes[h.idx].comp_kind == wtype::CompositeKind.Func;
    }
    return store_function_heap(h.kind);
}

fn store_value_type(t: wtype::ValType) -> u8 {
    if t.kind == wtype::ValKind.V128 { return 4; }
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

fn store_exception_ref(k: wtype::HeapKind) -> bool {
    return k == wtype::HeapKind.Exn || k == wtype::HeapKind.NoExn;
}

fn store_cont_ref(m: const wdec::Module&, h: wtype::HeapType) -> bool {
    if store_indexed(h.kind) {
        return h.idx < m.subtypes.len && m.subtypes[h.idx].comp_kind == wtype::CompositeKind.Cont;
    }
    return h.kind == wtype::HeapKind.Cont || h.kind == wtype::HeapKind.NoCont;
}

// Tag payloads use 8-byte scalar slots and naturally aligned vectors.
// The first word contains the Store-wide tag ID and four reserved bytes.
fn store_payload(m: const wdec::Module&, ty: wtype::SubTypeRec, offsets: i32[>..]&) -> i32 {
    var pos: i32 = 8;
    for i in ty.len1 {
        let vector = m.val_types[ty.start1+i].kind == wtype::ValKind.V128;
        if vector { pos = (pos+15)& -16; }
        offsets.push(pos);
        pos += if vector { 16 } else { 8 };
    }
    return (pos+15)& -16;
}

// Store ABI 5 packs managed and external references into four bytes
// inside heap objects. Function and exception references remain full machine words.
fn gc_width(m: const wdec::Module&, s: wtype::StorageType) -> u8 {
    if s.kind == wtype::StorageKind.I8 { return 1; }
    if s.kind == wtype::StorageKind.I16 { return 2; }
    let v = s.val_type;
    if v.kind == wtype::ValKind.V128 { return 16; }
    if v.kind == wtype::ValKind.I64 || v.kind == wtype::ValKind.F64 ||
        (v.kind == wtype::ValKind.Ref && (store_function_ref(m,v.ref_type.heap) || store_exception_ref(v.ref_type.heap.kind) ||
            store_cont_ref(m,v.ref_type.heap))) { return 8; }
    return 4;
}

// ABI 5 packs 16-byte vectors on 8-byte boundaries. Keep the emitter
// and the native heap walker on the same field alignment rule.
fn gc_field_offset(pos: u32, width: u32) -> u32 {
    let mask = if width == 16 { 7 } else { width-1 };
    return (pos+mask)&(0xffffffff-mask);
}

fn gc_compressed(m: const wdec::Module&, s: wtype::StorageType) -> bool {
    return s.kind == wtype::StorageKind.Val && s.val_type.kind == wtype::ValKind.Ref && gc_width(m,s) == 4;
}

// Store ABI 5 has ten inline ancestors, including the type itself.
// The Rust host and compiler accept at most 1024 supertype edges.
let DISPLAY_LEN: i64 = 10;
let MAX_SUBTYPE_DEPTH: i64 = 1024;

fn store_type_depth(types: const wtype::SubTypeRec[:], index: i64) -> i64 {
    var id = index;
    var depth: i64 = 0;
    while types[id].has_super {
        let parent = types[id].supertype;
        if parent >= id || depth == MAX_SUBTYPE_DEPTH { return -1; }
        id = parent;
        depth += 1;
    }
    return depth;
}

// A module containing only function imports can check recursive type
// identities without calling across heaps or publishing references.
fn store_declarations_only(m: const wdec::Module&) -> bool {
    return m.imported_funcs == m.imports.len && m.functions.len == 0 &&
        m.exports.len == 0 && !m.has_start && m.globals.len == 0 && m.tables.len == 0 &&
        m.tags.len == 0 && m.memories.len == 0 && m.elements.len == 0 && m.data.len == 0;
}

// Numeric globals can be shared across isolated heaps. Their addresses
// remain stable and neither their reads nor writes invoke guest code.
fn store_global_imports_only(m: const wdec::Module&) -> bool {
    if m.imported_globals == 0 || m.imported_globals != m.imports.len { return false; }
    for imp in m.imports {
        if store_value_type(imp.global_type.value) > 4 { return false; }
    }
    return true;
}

fn x64_global_layout(m: const wdec::Module&, base: u32, start: u32, vectors: u32[>..]&) -> u32 {
    // Keep scalar and import offsets stable. Defined vectors have aligned
    // cells after the fixed region. Imported vectors use a pointer slot.
    var size = start;
    for imp in m.imports {
        if imp.kind == wdec::ImportKindTag.Global {
            vectors.push(if imp.global_type.value.kind == wtype::ValKind.V128 { base+8*(vectors.len as u32) } else { 0 });
        }
    }
    for g in m.globals {
        if g.ty.value.kind != wtype::ValKind.V128 { vectors.push(0); continue; }
        size = (size+15)&0xfffffff0;
        vectors.push(size);
        size += 16;
    }
    return size;
}

// Initializers run without a collecting guest frame. Count live machine
// words, including both halves of each v128. The number of instructions
// is a poor bound for long chains of extended constant arithmetic.
let STORE_INIT_LIMIT: i64 = 2097152;

fn store_expr_bytes(m: const wdec::Module&, expr: wdec::ExprSpan) -> i64 {
    if expr.len == 0 { return 0; }
    var live: i64 = 0;
    var peak: i64 = 0;
    for ip in expr.start..expr.start+expr.len-1 {
        let ins = m.insns[ip];
        let op = ins.opcode;
        var consumed: i64 = 0;
        var result: i64 = 1;
        if op == 0xfd0c { result = 2; }
        else if op == 0x23 {
            let g, _ = wdec::mod_global_type(m,ins.a);
            if g.value.kind == wtype::ValKind.V128 { result = 2; }
        } else if (op >= 0x6a && op <= 0x6c) || (op >= 0x7c && op <= 0x7e) { consumed = 2; }
        else if op == 0xfb1a || op == 0xfb1b || op == 0xfb1c || op == 0xfb07 { consumed = 1; }
        else if op == 0xfb00 || op == 0xfb20 || op == 0xfb21 {
            if op != 0xfb00 { consumed = 1; } // descriptor operand
            if op != 0xfb21 {
                let t = m.subtypes[ins.a];
                for j in t.start1..t.start1+t.len1 {
                    consumed += if gc_width(m,m.fields[j].storage) == 16 { 2 } else { 1 };
                }
            }
        } else if op == 0xfb06 || op == 0xfb08 {
            let width = gc_width(m,m.fields[m.subtypes[ins.a].start1].storage);
            let words: i64 = if width == 16 { 2 } else { 1 };
            consumed = if op == 0xfb06 { words+1 } else { words*(ins.b as i64) };
        }
        if consumed > live { return STORE_INIT_LIMIT+1; }
        live += result-consumed;
        if live > peak { peak = live; }
    }
    return (peak*8+15)& -16;
}

fn store_init_bytes(m: const wdec::Module&) -> i64 {
    var peak: i64 = 0;
    for g in m.globals { let n = store_expr_bytes(m,g.init); if n > peak { peak = n; } }
    for t in m.tables {
        if t.has_init { let n = store_expr_bytes(m,t.init); if n > peak { peak = n; } }
    }
    for el in m.elements { let n = store_expr_bytes(m,el.offset_expr); if n > peak { peak = n; } }
    for e in m.elem_exprs { let n = store_expr_bytes(m,e); if n > peak { peak = n; } }
    for d in m.data { let n = store_expr_bytes(m,d.offset_expr); if n > peak { peak = n; } }
    return peak;
}
