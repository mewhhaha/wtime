namespace waot;

import std;
import binary;
import types.types;
import decode.reader;
import decode.module;

// WTST0001 describes a compiled Store module. Keep names and signatures in
// the core decoder's representation so the linker can use the same types.
// There are no Wasm bodies here. Native function tables use different
// index spaces for definitions, imports and machine signatures.
struct TrampSig {
    params: wtype::Span = wtype::Span {},
    results: wtype::Span = wtype::Span {},
}

struct PassiveRange {
    segment: u32,
    start: u32,
    count: u32,
}

root struct StoreMeta {
    ctx_bytes: u64 = 0,
    gc: bool = false,
    exceptions: bool = false,
    threads: bool = false,
    continuations: bool = false,
    elem_bytes: u64 = 0,
    passive: PassiveRange[>..] = [],
    dropped: i64 = -1,
    table_caps: u32[>..] = [],
    canon_count: u32 = 0,
    canon: u32[>..] = [],
    func_types: u32[>..] = [],
    memory_max: u64[>..] = [],
    global_offsets: u32[>..] = [],
    export_slots: u32[>..] = [],
    host_sigs: TrampSig[>..] = [],
    export_sigs: TrampSig[>..] = [],
}

struct MetaReader {
    r: binary::Reader,
    ok: bool = true,
}

fn meta_byte(d: MetaReader&) -> u8 {
    let v, ok = binary::read_u8(d.r);
    if !ok { d.ok = false; }
    return v;
}

fn meta_u32(d: MetaReader&) -> u32 {
    let v, ok = binary::read_u32le(d.r);
    if !ok { d.ok = false; }
    return v;
}

fn meta_u64(d: MetaReader&) -> u64 {
    let v, ok = binary::read_u64le(d.r);
    if !ok { d.ok = false; }
    return v;
}

// All vector elements use at least one byte. Never allocate or iterate
// based on a count larger than the remainder of the metadata.
fn meta_count(d: MetaReader&, width: i64) -> i64 {
    if !d.ok { return 0; }
    let n = meta_u32(d) as i64;
    if n > (d.r.data.len-d.r.pos)/width { d.ok = false; return 0; }
    return n;
}

fn meta_span(d: MetaReader&, name: bool) -> wtype::Span {
    let n = meta_count(d,1);
    let at = d.r.pos;
    d.r.pos += n;
    let bytes = d.r.data[at..d.r.pos];
    if name {
        if !wdec::is_valid_utf8(bytes) { d.ok = false; }
    } else {
        for code in bytes { if code > 4 { d.ok = false; } }
    }
    return wtype::Span { at,d.r.pos };
}

fn meta_ref(d: MetaReader&) -> wtype::RefType {
    let nullable = meta_byte(d) != 0;
    let code = meta_byte(d);
    let kinds: wtype::HeapKind[16] = [
        wtype::HeapKind.Func,wtype::HeapKind.Extern,wtype::HeapKind.Exn,wtype::HeapKind.Any,
        wtype::HeapKind.Eq,wtype::HeapKind.I31,wtype::HeapKind.Struct,wtype::HeapKind.Array,
        wtype::HeapKind.None,wtype::HeapKind.NoFunc,wtype::HeapKind.NoExtern,wtype::HeapKind.NoExn,
        wtype::HeapKind.Cont,wtype::HeapKind.NoCont,wtype::HeapKind.Defined,wtype::HeapKind.ExactDefined];
    if code >= 16 { d.ok = false; return wtype::RefType {}; }
    var h = wtype::heap_abstract(kinds[code]);
    if code >= 14 { h.idx = meta_u32(d); }
    return wtype::RefType { nullable,h };
}

fn meta_value(d: MetaReader&) -> wtype::ValType {
    let t = meta_byte(d);
    if t == 0 { return wtype::vt_i32(); }
    if t == 1 { return wtype::vt_i64(); }
    if t == 2 { return wtype::vt_f32(); }
    if t == 3 { return wtype::vt_f64(); }
    if t == 4 { return wtype::vt_v128(); }
    if t == 5 { return wtype::vt_ref(meta_ref(d)); }
    d.ok = false;
    return wtype::ValType {};
}

fn meta_types(d: MetaReader&, m: wdec::Module&) -> bool {
    for group in meta_count(d,5) {
        let explicit = meta_byte(d) != 0;
        let n = meta_count(d,3);
        m.type_groups.push(wtype::TypeGroupRec { explicit,m.subtypes.len,n });
        for i in n {
            let flags = meta_byte(d);
            if flags > 7 { return false; }
            var st = wtype::SubTypeRec { final_: (flags&1) != 0,has_descriptor: (flags&2) != 0,
                has_describes: (flags&4) != 0, group_idx: group as u32, member_idx: i as u32, .. };
            if st.has_descriptor { st.descriptor = meta_u32(d); }
            if st.has_describes { st.describes = meta_u32(d); }
            st.has_super = meta_byte(d) != 0;
            if st.has_super { st.supertype = meta_u32(d); }
            let kind = meta_byte(d);
            if kind == 0 {
                st.start1 = m.val_types.len;
                st.len1 = meta_count(d,1);
                for j in st.len1 { m.val_types.push(meta_value(d)); }
                st.start2 = m.val_types.len;
                st.len2 = meta_count(d,1);
                for j in st.len2 { m.val_types.push(meta_value(d)); }
            } else if kind == 1 || kind == 2 {
                st.comp_kind = if kind == 1 { wtype::CompositeKind.Struct } else { wtype::CompositeKind.Array };
                st.start1 = m.fields.len;
                st.len1 = if kind == 1 { meta_count(d,2) } else { 1 };
                for j in st.len1 {
                    let tag = meta_byte(d);
                    var field = wtype::FieldType {};
                    if tag == 0 { field.storage.kind = wtype::StorageKind.I8; }
                    else if tag == 1 { field.storage.kind = wtype::StorageKind.I16; }
                    else if tag == 2 { field.storage.val_type = meta_value(d); }
                    else { return false; }
                    field.mutable = meta_byte(d) != 0;
                    m.fields.push(field);
                }
            } else if kind == 3 {
                st.comp_kind = wtype::CompositeKind.Cont;
                st.cont_func = meta_u32(d);
            } else { return false; }
            if !d.ok { return false; }
            m.subtypes.push(st);
        }
    }
    return d.ok;
}

fn meta_memory(d: MetaReader&, meta: StoreMeta&) -> wtype::MemoryType {
    var mt = wtype::MemoryType {};
    mt.limits.min = meta_u64(d);
    meta.memory_max.push(meta_u64(d));
    mt.limits.has_max = meta_byte(d) != 0;
    if mt.limits.has_max { mt.limits.max = meta_u64(d); }
    if meta_byte(d) != 0 { mt.index_type = wtype::IndexType.I64; }
    mt.shared = meta_byte(d) != 0;
    return mt;
}

fn meta_table(d: MetaReader&) -> wtype::TableType {
    var t = wtype::TableType {};
    t.element = meta_ref(d);
    t.limits.min = meta_u64(d);
    t.limits.has_max = meta_byte(d) != 0;
    if t.limits.has_max { t.limits.max = meta_u64(d); }
    if meta_byte(d) != 0 { t.index_type = wtype::IndexType.I64; }
    return t;
}

fn meta_global(d: MetaReader&, meta: StoreMeta&) -> wtype::GlobalType {
    let ty = meta_value(d);
    let mutable = meta_byte(d) != 0;
    meta.global_offsets.push(meta_u32(d));
    return wtype::GlobalType { ty,mutable };
}

// Import records are grouped in storage order, with a separate directory
// restoring declaration order. Directory kind numbers follow Wasm, not
// the order of the groups.
fn meta_imports(d: MetaReader&, m: wdec::Module&, meta: StoreMeta&) -> bool {
    let count = meta_count(d,5);
    let order = d.r.pos;
    d.r.pos += count*5;
    var grouped: wdec::ImportRec[>..] = [];
    var start: i64[5] = [0,0,0,0,0];
    var size: i64[5] = [0,0,0,0,0];
    let groups: i64[5] = [0,3,2,1,4];
    for kind in groups {
        start[kind] = grouped.len;
        size[kind] = meta_count(d,8);
        if grouped.len+size[kind] > count { return false; }
        for i in size[kind] {
            var imp = wdec::ImportRec {};
            imp.module_span = meta_span(d,true);
            imp.name_span = meta_span(d,true);
            if kind == 0 {
                imp.type_idx = meta_u32(d);
                if i >= meta.func_types.len || imp.type_idx != meta.func_types[i] { return false; }
            } else if kind == 3 {
                imp.kind = wdec::ImportKindTag.Global;
                imp.global_type = meta_global(d,meta);
            } else if kind == 2 {
                imp.kind = wdec::ImportKindTag.Memory;
                imp.mem_type = meta_memory(d,meta);
            } else if kind == 1 {
                imp.kind = wdec::ImportKindTag.Table;
                imp.table_type = meta_table(d);
            } else {
                imp.kind = wdec::ImportKindTag.Tag;
                imp.tag_type.function = meta_u32(d);
                let idx = imp.tag_type.function;
                if idx >= m.subtypes.len || m.subtypes[idx].comp_kind != wtype::CompositeKind.Func { return false; }
            }
            if !d.ok { return false; }
            grouped.push(imp);
        }
    }
    if grouped.len != count || size[0] != m.imported_funcs { return false; }
    m.imported_tables = size[1] as u32;
    m.imported_memories = size[2] as u32;
    m.imported_globals = size[3] as u32;
    m.imported_tags = size[4] as u32;
    var next: i64[5] = [0,0,0,0,0];
    for i in count {
        let kind = d.r.data[order+5*i];
        let index = binary::u32le(d.r.data,order+5*i+1) as i64;
        if kind >= 5 || index != next[kind] || index >= size[kind] { return false; }
        next[kind] += 1;
        m.imports.push(grouped[start[kind]+index]);
    }
    wdec::index_imports(m);
    return d.ok;
}

fn meta_definitions(d: MetaReader&, m: wdec::Module&, meta: StoreMeta&) -> bool {
    for i in meta_count(d,11) {
        if meta_u32(d) != m.imported_globals+i { return false; }
        m.globals.push(wdec::GlobalDefRec { ty: meta_global(d,meta), .. });
        let _ = meta_byte(d); // GC tracing bit
    }
    for i in meta_count(d,23) {
        if meta_u32(d) != m.imported_memories+i { return false; }
        m.memories.push(meta_memory(d,meta));
    }
    for i in meta_count(d,27) {
        if meta_u32(d) != m.imported_tables+i { return false; }
        let initial = meta_u32(d);
        let capacity = meta_u32(d);
        let wide = meta_byte(d) != 0;
        let funcs = meta_byte(d) != 0;
        let family = meta_byte(d);
        let ty = meta_table(d);
        if ty.limits.min != initial || capacity < initial || (ty.limits.has_max && capacity > ty.limits.max) ||
            wide != (ty.index_type == wtype::IndexType.I64) || funcs != (family == 0) { return false; }
        meta.table_caps.push(capacity);
        m.tables.push(wdec::TableDefRec { ty: ty, .. });
    }
    for i in meta_count(d,8) {
        if meta_u32(d) != m.imported_tags+i { return false; }
        let idx = meta_u32(d);
        if idx >= m.subtypes.len || m.subtypes[idx].comp_kind != wtype::CompositeKind.Func { return false; }
        m.tags.push(wtype::TagType { function: idx });
    }
    for i in meta_count(d,8) {
        let _ = meta_u32(d); // Exception payload size and field layouts
        let n = meta_count(d,6);
        d.r.pos += n*6;
    }
    return d.ok;
}

fn meta_before(a: const u8[:], b: const u8[:]) -> bool {
    for i in a.len {
        if i >= b.len { return false; }
        if a[i] != b[i] { return a[i] < b[i]; }
    }
    return a.len < b.len;
}

fn meta_exports(d: MetaReader&, m: wdec::Module&, meta: StoreMeta&) -> bool {
    let kinds: wtype::ExternalKind[5] = [wtype::ExternalKind.Func,wtype::ExternalKind.Global,
        wtype::ExternalKind.Memory,wtype::ExternalKind.Table,wtype::ExternalKind.Tag];
    let sizes: i64[5] = [meta.func_types.len,m.imported_globals+m.globals.len,
        meta.memory_max.len,m.imported_tables+m.tables.len,m.imported_tags+m.tags.len];
    for k in 5 {
        for i in meta_count(d,8) {
            let name = meta_span(d,true);
            let idx = meta_u32(d);
            if idx >= sizes[k] { return false; }
            if k == 0 { meta.export_slots.push(meta_u32(d)); }
            if k == 1 {
                let _ = meta_value(d);
                let _ = meta_byte(d);
                if meta_u32(d) != meta.global_offsets[idx] { return false; }
            }
            m.exports.push(wdec::ExportRec { name,kinds[k],idx });
        }
    }
    var end: u64 = 0;
    for i in meta_count(d,12) {
        let segment = meta_u32(d);
        let start = meta_u32(d);
        let count = meta_u32(d);
        if (start&7) != 0 || start < end { return false; }
        end = (start as u64)+8*(count as u64);
        if end > meta.elem_bytes { return false; }
        meta.passive.push(PassiveRange { segment,start,count });
    }
    if meta_byte(d) != 0 {
        meta.dropped = meta_u32(d) as i64;
        for r in meta.passive {
            if meta.dropped < 256 || ((meta.dropped as u64)+(r.segment as u64)) >= meta.ctx_bytes { return false; }
        }
    }
    for side in 2 {
        for i in meta_count(d,8) {
            let params = meta_span(d,false);
            let results = meta_span(d,false);
            if !d.ok { return false; }
            let sig = TrampSig { params,results };
            if side == 0 { meta.host_sigs.push(sig); } else { meta.export_sigs.push(sig); }
        }
    }
    for slot in meta.export_slots { if slot >= meta.export_sigs.len { return false; } }
    if !d.ok || d.r.pos == d.r.data.len { return d.ok; }
    var prev = wtype::Span {};
    for i in m.exports.len {
        let idx = meta_u32(d);
        if idx >= m.exports.len { return false; }
        let name = m.exports[idx].name;
        if i > 0 && !meta_before(wdec::mod_slice(m,prev),wdec::mod_slice(m,name)) { return false; }
        prev = name;
    }
    var pages = false;
    while d.ok && d.r.pos < d.r.data.len {
        let tag, ok = binary::read_bytes(d.r,4);
        if !ok { return false; }
        if tag == "CT01" && !meta.continuations {
            if meta_u32(d) != 1 { return false; }
            meta.continuations = true;
        } else if tag == "PS01" && !pages {
            pages = true;
            if meta_count(d,1) != meta.memory_max.len { return false; }
            var index: i64 = 0;
            for i in m.imports.len {
                if m.imports[i].kind == wdec::ImportKindTag.Memory {
                    m.imports[i].mem_type.page_size_log2 = meta_byte(d);
                    index += 1;
                }
            }
            for i in m.memories.len { m.memories[i].page_size_log2 = meta_byte(d); }
            for b in d.r.data[d.r.pos-index-m.memories.len..d.r.pos] { if b != 0 && b != 16 { return false; } }
        } else { return false; }
    }
    return d.ok;
}

fn decode_store_metadata(data: const u8[:], m: wdec::Module&, meta: StoreMeta&) -> bool {
    if !starts_with(data,"WTST0001") { return false; }
    var d = MetaReader { r: binary::Reader { data,8 }, .. };
    if meta_u32(d) != 5 { return false; }
    m.bytes.append(data);
    meta.gc = meta_byte(d) != 0;
    meta.exceptions = meta_byte(d) != 0;
    meta.threads = meta_byte(d) != 0;
    meta.ctx_bytes = meta_u64(d);
    meta.elem_bytes = meta_u64(d);
    m.imported_funcs = meta_u32(d);
    let defined = meta_u32(d) as i64;
    meta.canon_count = meta_u32(d);
    m.has_start = meta_byte(d) != 0;
    if m.has_start { m.start_func = meta_u32(d); }
    if !meta_types(d,m) || meta_count(d,4) != m.subtypes.len { return false; }
    for i in m.subtypes.len {
        let id = meta_u32(d);
        if id >= meta.canon_count { return false; }
        meta.canon.push(id);
    }
    if meta_count(d,4) != m.imported_funcs+defined { return false; }
    for i in m.imported_funcs+defined {
        let ty = meta_u32(d);
        if ty >= m.subtypes.len || m.subtypes[ty].comp_kind != wtype::CompositeKind.Func { return false; }
        meta.func_types.push(ty);
        if i >= m.imported_funcs { m.functions.push(ty); }
    }
    return (!m.has_start || m.start_func < meta.func_types.len) &&
        meta_imports(d,m,meta) && meta_definitions(d,m,meta) && meta_exports(d,m,meta);
}
