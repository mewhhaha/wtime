namespace waot;

import std;
import binary;
import dictionary;
import types.types;
import decode.module;
import aot.store_layout;

// WTST0001 describes the Store's public types and how they map to the
// native tables. The emitter consumes a validated module. Reject features
// without a matching runtime layout before publishing any metadata.
root struct StorePlan {
    ctx_bytes: u64 = 0,
    gc: bool = false,
    exceptions: bool = false,
    threads: bool = false,
    continuations: bool = false,
    mapped: bool = false,
    no_table_grow: bool = false, // the code has no table.grow, for a caller that has not decoded it into m.insns
    elem_bytes: i64 = 0,
    elem_offsets: i64[>..] = [],
    func_types: u32[>..] = [],
    signatures: u32[>..] = [],
    slots: u32[>..] = [],
    fields: u32[>..] = [],
    vectors: u32[>..] = [],
    canon_count: u32 = 0,
    trampolines: u32[>..] = [],
}

fn store_write_value(m: const wdec::Module&, out: u8[>..]&, v: wtype::ValType, plan: StorePlan&) -> bool {
    let code = store_value_type(v);
    if code == 255 { return false; }
    out.push(code);
    if code == 5 {
        let tag = store_heap_tag(v.ref_type.heap.kind);
        // Indexed function references point into a stable Store directory.
        // They do not require a moving heap just because they have a type ID.
        if tag >= 3 && !store_function_ref(m,v.ref_type.heap) && !store_exception_ref(v.ref_type.heap.kind) { plan.gc = true; }
        out.push(if v.ref_type.nullable { 1 } else { 0 });
        out.push(tag);
        if tag == 14 || tag == 15 {
            let idx = v.ref_type.heap.idx;
            binary::write_u32le(out,idx);
        }
    }
    return true;
}

fn store_types(m: const wdec::Module&, plan: StorePlan&, types: u8[>..]&, sigs: u8[>..]&) -> bool {
    var machine: u8[>..] = [];
    var layouts: wtype::Span[>..] = [];
    plan.fields.resize(m.fields.len,0);
    binary::write_u32le(types,m.type_groups.len as u32);
    for group in m.type_groups {
        types.push(if group.explicit { 1 } else { 0 });
        binary::write_u32le(types,group.len as u32);
        for j in group.len {
            let ty = m.subtypes[group.start+j];
            if ty.has_super || !ty.final_ { plan.gc = true; }
            var flags: u8 = if ty.final_ { 1 } else { 0 };
            if ty.has_descriptor { flags = flags|2; }
            if ty.has_describes { flags = flags|4; }
            types.push(flags);
            if ty.has_descriptor { binary::write_u32le(types,ty.descriptor); }
            if ty.has_describes { binary::write_u32le(types,ty.describes); }
            types.push(if ty.has_super { 1 } else { 0 });
            if ty.has_super { binary::write_u32le(types,ty.supertype); }
            let offset = machine.len;
            if store_object_type(ty.comp_kind) {
                plan.gc = true;
                if ty.comp_kind == wtype::CompositeKind.Struct {
                    types.push(1);
                    binary::write_u32le(types,ty.len1 as u32);
                } else { types.push(2); }
                // The implicit descriptor occupies the first compressed
                // reference slot. Only declared fields appear in metadata.
                var pos: u32 = if ty.has_descriptor { 12 } else { 8 };
                for at in ty.start1..ty.start1+ty.len1 {
                    let field = m.fields[at];
                    if field.storage.kind == wtype::StorageKind.I8 { types.push(0); }
                    else if field.storage.kind == wtype::StorageKind.I16 { types.push(1); }
                    else {
                        types.push(2);
                        if !store_write_value(m,types,field.storage.val_type,plan) { return false; }
                    }
                    types.push(if field.mutable { 1 } else { 0 });
                    let width = gc_width(m,field.storage) as u32;
                    pos = gc_field_offset(pos,width);
                    plan.fields[at] = pos;
                    pos += width;
                }
                layouts.push(wtype::Span { offset,offset });
                continue;
            }
            if ty.comp_kind == wtype::CompositeKind.Cont {
                plan.continuations = true;
                types.push(3);
                binary::write_u32le(types,ty.cont_func);
                layouts.push(wtype::Span { offset,offset });
                continue;
            }
            if ty.comp_kind != wtype::CompositeKind.Func { return false; }
            types.push(0);
            for side in 2 {
                let at = if side == 0 { ty.start1 } else { ty.start2 };
                let n = if side == 0 { ty.len1 } else { ty.len2 };
                binary::write_u32le(types,n as u32);
                binary::write_u32le(machine,n as u32);
                for j in n {
                    let v = m.val_types[at+j];
                    if !store_write_value(m,types,v,plan) { return false; }
                    machine.push(store_machine_type(store_value_type(v)));
                }
            }
            layouts.push(wtype::Span { offset,machine.len });
        }
    }
    // A funcref, an externref and an i64 can share a trampoline, but
    // substituting one for another must still trap at call_indirect.
    // Keep the engine's canonical IDs separate from trampoline numbers.
    // Concrete type indices in the wire format are module-relative.
    var stubs = dictionary<u8[:],u32> {};
    for i in layouts.len {
        if layouts[i].start == layouts[i].end {
            plan.trampolines.push(0xffffffff);
            continue;
        }
        let layout = machine[layouts[i].start..layouts[i].end];
        let stub = stubs.get(layout);
        if stub { plan.trampolines.push(stub); }
        else {
            let next = plan.signatures.len as u32;
            let _ = stubs.insert(layout,next);
            plan.trampolines.push(next);
            plan.signatures.push(i as u32);
            sigs.append(layout);
        }
    }
    return true;
}

fn store_name(out: u8[>..]&, name: const u8[:]) {
    binary::write_u32le(out,name.len as u32);
    out.append(name);
}

fn store_memory_type(out: u8[>..]&, mt: wtype::MemoryType) -> bool {
    if mt.page_size_log2 != 16 && mt.page_size_log2 != 0 { return false; }
    let wide = mt.index_type == wtype::IndexType.I64;
    let limit: u64 = if !wide && mt.page_size_log2 == 0 { 4294967295 } else { wtype::memory_addressable_pages(mt) };
    binary::write_u64le(out,mt.limits.min);
    binary::write_u64le(out,if mt.limits.has_max { mt.limits.max } else { limit });
    out.push(if mt.limits.has_max { 1 } else { 0 });
    if mt.limits.has_max { binary::write_u64le(out,mt.limits.max); }
    out.push(if wide { 1 } else { 0 });
    out.push(if mt.shared { 1 } else { 0 });
    return true;
}

fn store_table_type(out: u8[>..]&, ty: wtype::TableType) -> bool {
    if ty.limits.min > 1048576 { return false; }
    let tag = store_heap_tag(ty.element.heap.kind);
    if tag == 255 { return false; }
    out.push(if ty.element.nullable { 1 } else { 0 });
    out.push(tag);
    if tag == 14 || tag == 15 { binary::write_u32le(out,ty.element.heap.idx); }
    binary::write_u64le(out,ty.limits.min);
    out.push(if ty.limits.has_max { 1 } else { 0 });
    if ty.limits.has_max { binary::write_u64le(out,ty.limits.max); }
    out.push(if ty.index_type == wtype::IndexType.I64 { 1 } else { 0 });
    return true;
}

// ABI 5 stores one drop flag per segment after the defined globals.
fn store_drop_base(m: const wdec::Module&) -> u32 {
    return 256+8*(m.imported_globals+(m.globals.len as u32));
}

fn encode_store_metadata(m: const wdec::Module&, plan: StorePlan&, out: u8[>..]&, component: bool) -> bool {
    if m.imported_funcs+m.imported_globals+m.imported_memories+m.imported_tables+m.imported_tags != m.imports.len ||
        m.imported_memories+m.memories.len > 65 { return false; }
    plan.exceptions = wdec::mod_total_tags(m) != 0;
    var types: u8[>..] = [];
    var sigs: u8[>..] = [];
    if !store_types(m,plan,types,sigs) { return false; }
    for mt in m.memories {
        if mt.shared { plan.threads = true; }
    }
    // A table that no instruction grows and nobody else can reach stays as it is.
    var growing: bool[>..] = [];
    growing.resize(m.tables.len,m.insns.len == 0 && m.bodies.len != 0 && !plan.no_table_grow);
    for ex in m.exports {
        if ex.kind == wtype::ExternalKind.Table && ex.index >= m.imported_tables { growing[ex.index-m.imported_tables] = true; }
    }
    for ins in m.insns {
        if ins.opcode == 0xfc0f && ins.a >= m.imported_tables { growing[ins.a-m.imported_tables] = true; }
        if ins.opcode >= 0xe0 && ins.opcode <= 0xe6 { plan.continuations = true; }
        if (ins.opcode>>8) == 0xfe { plan.threads = true; }
        if ins.opcode == 8 || ins.opcode == 10 || ins.opcode == 0x1f ||
            (ins.imm_kind == wdec::IMM_HEAP && store_exception_ref(wdec::heap_immediate(ins).kind)) { plan.exceptions = true; }
        if ins.opcode == 0xfb1a { plan.gc = true; }
    }
    for v in m.local_types {
        if v.kind == wtype::ValKind.Ref && store_exception_ref(v.ref_type.heap.kind) { plan.exceptions = true; }
    }
    for g in m.globals {
        if g.ty.value.kind == wtype::ValKind.Ref && !store_function_ref(m,g.ty.value.ref_type.heap) &&
            !store_exception_ref(g.ty.value.ref_type.heap.kind) { plan.gc = true; }
    }
    for imp in m.imports {
        if imp.kind == wdec::ImportKindTag.Memory && imp.mem_type.shared { plan.threads = true; }
        if imp.kind == wdec::ImportKindTag.Global && imp.global_type.value.kind == wtype::ValKind.Ref &&
            !store_exception_ref(imp.global_type.value.ref_type.heap.kind) { plan.gc = true; }
        if imp.kind == wdec::ImportKindTag.Table && !store_function_ref(m,imp.table_type.element.heap) &&
            store_heap_tag(imp.table_type.element.heap.kind) >= 3 { plan.gc = true; }
    }
    for table in m.tables {
        if !store_function_ref(m,table.ty.element.heap) && store_heap_tag(table.ty.element.heap.kind) >= 3 { plan.gc = true; }
    }
    if m.elem_exprs.len > 2097152 { return false; }
    var ranges: u32 = 0;
    for el in m.elements {
        // Typed function segments resolve through the instance's function
        // directory just like funcref segments. Their slots are not GC roots.
        if el.mode == wdec::SegmentModeKind.Passive && !store_function_ref(m,el.ref_type.heap) &&
            store_heap_tag(el.ref_type.heap.kind) >= 3 {
            if store_heap_tag(el.ref_type.heap.kind) == 255 { return false; }
            if store_indexed(el.ref_type.heap.kind) &&
                !store_object_type(m.subtypes[el.ref_type.heap.idx].comp_kind) { return false; }
            plan.gc = true;
            plan.elem_offsets.push(plan.elem_bytes);
            plan.elem_bytes += 8*el.items_len;
            if el.items_len > 0 { ranges += 1; }
        } else { plan.elem_offsets.push(-1); }
    }
    plan.mapped = (plan.gc || plan.continuations) && m.root_maps_complete;
    if plan.continuations && !plan.mapped { return false; }
    // Callback re-entry can trigger moving GC while the caller is
    // suspended. Only publish such calls with maps for the entire module.
    if plan.gc && !component && !plan.mapped && m.imports.len > 0 &&
        !store_declarations_only(m) && !store_global_imports_only(m) { return false; }
    let size = x64_global_layout(m,256,store_drop_base(m)+((m.elements.len+m.data.len) as u32),plan.vectors);
    plan.ctx_bytes = ((size as u64)+4095)&0xfffffffffffff000;
    if plan.ctx_bytes > 67108864 { return false; }
    out.append("WTST0001");
    binary::write_u32le(out,5);
    out.push(if plan.gc { 1 } else { 0 });
    out.push(if plan.exceptions { 1 } else { 0 });
    out.push(if plan.threads { 1 } else { 0 });
    binary::write_u64le(out,plan.ctx_bytes);
    binary::write_u64le(out,((plan.elem_bytes+4095)& -4096) as u64);
    binary::write_u32le(out,m.imported_funcs);
    binary::write_u32le(out,m.functions.len as u32);
    binary::write_u32le(out,plan.canon_count);
    out.push(if m.has_start { 1 } else { 0 });
    if m.has_start { binary::write_u32le(out,m.start_func); }
    out.append(types);
    binary::write_u32le(out,plan.slots.len as u32);
    for id in plan.slots { binary::write_u32le(out,id); }
    for imp in m.imports {
        if imp.kind == wdec::ImportKindTag.Func { plan.func_types.push(imp.type_idx); }
    }
    plan.func_types.append(m.functions);
    binary::write_u32le(out,plan.func_types.len as u32);
    for id in plan.func_types { binary::write_u32le(out,id); }

    // Preserve declaration order in a separate directory, then group
    // the records by kind in the ABI's storage order.
    binary::write_u32le(out,m.imports.len as u32);
    var funcs: u32 = 0;
    var globals: u32 = 0;
    var tables: u32 = 0;
    var memories: u32 = 0;
    var tags: u32 = 0;
    for imp in m.imports {
        if imp.kind == wdec::ImportKindTag.Func {
            out.push(0);
            binary::write_u32le(out,funcs);
            funcs += 1;
        } else if imp.kind == wdec::ImportKindTag.Table {
            out.push(1);
            binary::write_u32le(out,tables);
            tables += 1;
        } else if imp.kind == wdec::ImportKindTag.Global {
            out.push(3);
            binary::write_u32le(out,globals);
            globals += 1;
        } else if imp.kind == wdec::ImportKindTag.Tag {
            out.push(4);
            binary::write_u32le(out,tags);
            tags += 1;
        } else {
            out.push(2);
            binary::write_u32le(out,memories);
            memories += 1;
        }
    }
    let counts: u32[5] = [funcs,globals,m.imported_memories,tables,tags];
    let groups: wdec::ImportKindTag[5] = [wdec::ImportKindTag.Func,wdec::ImportKindTag.Global,
        wdec::ImportKindTag.Memory,wdec::ImportKindTag.Table,wdec::ImportKindTag.Tag];
    for kind,group in groups {
        binary::write_u32le(out,counts[group]);
        var index: u32 = 0;
        for imp in m.imports {
            if imp.kind != kind { continue; }
            store_name(out,wdec::mod_slice(m,imp.module_span));
            store_name(out,wdec::mod_slice(m,imp.name_span));
            if group == 0 { binary::write_u32le(out,imp.type_idx); }
            else if group == 1 {
                if !store_write_value(m,out,imp.global_type.value,plan) { return false; }
                out.push(if imp.global_type.mutable { 1 } else { 0 });
                binary::write_u32le(out,256+8*index);
                index += 1;
            } else if group == 2 {
                if !store_memory_type(out,imp.mem_type) { return false; }
            } else if group == 4 { binary::write_u32le(out,imp.tag_type.function); }
            else if !store_table_type(out,imp.table_type) { return false; }
        }
    }
    binary::write_u32le(out,m.globals.len as u32);
    for g, i in m.globals {
        let idx = globals+(i as u32);
        binary::write_u32le(out,idx);
        if !store_write_value(m,out,g.ty.value,plan) { return false; }
        out.push(if g.ty.mutable { 1 } else { 0 });
        binary::write_u32le(out,if plan.vectors[idx] != 0 { plan.vectors[idx] } else { 256+8*idx });
        let traced = g.ty.value.kind == wtype::ValKind.Ref && !store_function_ref(m,g.ty.value.ref_type.heap) &&
            !store_exception_ref(g.ty.value.ref_type.heap.kind) && !store_cont_ref(m,g.ty.value.ref_type.heap);
        out.push(if traced { 1 } else { 0 });
    }
    binary::write_u32le(out,m.memories.len as u32);
    for mt,i in m.memories {
        binary::write_u32le(out,m.imported_memories+(i as u32));
        if !store_memory_type(out,mt) { return false; }
    }
    binary::write_u32le(out,m.tables.len as u32);
    var total: u64 = 0;
    for table,i in m.tables {
        let t = table.ty;
        total += t.limits.min;
        if total > 2097152 || t.limits.min > 1048576 { return false; }
        let max: u64 = if !growing[i] { t.limits.min } else if t.limits.has_max && t.limits.max < 131072 { t.limits.max } else { 131072 };
        binary::write_u32le(out,tables+(i as u32));
        binary::write_u32le(out,t.limits.min as u32);
        binary::write_u32le(out,if max < t.limits.min { t.limits.min as u32 } else { max as u32 });
        out.push(if t.index_type == wtype::IndexType.I64 { 1 } else { 0 });
        if store_function_ref(m,t.element.heap) { out.append("\x01\x00"); }
        else if t.element.heap.kind == wtype::HeapKind.Extern || t.element.heap.kind == wtype::HeapKind.NoExtern { out.append("\x00\x01"); }
        else if store_exception_ref(t.element.heap.kind) { out.append("\x00\x03"); }
        else if store_cont_ref(m,t.element.heap) { out.append("\x00\x04"); }
        else { out.append("\x00\x02"); } // traced references
        if !store_table_type(out,t) { return false; }
    }
    binary::write_u32le(out,m.tags.len as u32);
    var tag_types: u32[>..] = [];
    for imp in m.imports {
        if imp.kind == wdec::ImportKindTag.Tag { tag_types.push(imp.tag_type.function); }
    }
    for tag,i in m.tags {
        binary::write_u32le(out,tags+(i as u32));
        binary::write_u32le(out,tag.function);
        tag_types.push(tag.function);
    }
    binary::write_u32le(out,tag_types.len as u32);
    var offsets: i32[>..] = [];
    for id in tag_types {
        offsets.clear();
        let ty = m.subtypes[id];
        binary::write_u32le(out,store_payload(m,ty,offsets) as u32);
        binary::write_u32le(out,ty.len1 as u32);
        for off,j in offsets {
            let v = m.val_types[ty.start1+j];
            out.push(store_machine_type(store_value_type(v)));
            binary::write_u32le(out,off as u32);
            var traced: u8 = 0;
            if v.kind == wtype::ValKind.Ref {
                let k = v.ref_type.heap.kind;
                if k == wtype::HeapKind.Extern || k == wtype::HeapKind.NoExtern { traced = 2; }
                else if !store_function_ref(m,v.ref_type.heap) && !store_exception_ref(k) && !store_cont_ref(m,v.ref_type.heap) { traced = 1; }
            }
            out.push(traced);
        }
    }

    let kinds: wtype::ExternalKind[5] = [wtype::ExternalKind.Func,wtype::ExternalKind.Global,wtype::ExternalKind.Memory,wtype::ExternalKind.Table,wtype::ExternalKind.Tag];
    var names: wtype::Span[>..] = [];
    var order: u32[>..] = [];
    for k in kinds {
        var count: u32 = 0;
        for ex in m.exports { if ex.kind == k { count += 1; } }
        binary::write_u32le(out,count);
        for ex in m.exports {
            if ex.kind != k { continue; }
            order.push(names.len as u32);
            names.push(ex.name);
            store_name(out,wdec::mod_slice(m,ex.name));
            binary::write_u32le(out,ex.index);
            if k == wtype::ExternalKind.Func {
                binary::write_u32le(out,plan.trampolines[plan.func_types[ex.index]]);
            } else if k == wtype::ExternalKind.Global {
                let ty,ok = wdec::mod_global_type(m,ex.index);
                if !ok { return false; }
                if !store_write_value(m,out,ty.value,plan) { return false; }
                out.push(if ty.mutable { 1 } else { 0 });
                binary::write_u32le(out,if plan.vectors[ex.index] != 0 { plan.vectors[ex.index] } else { 256+8*ex.index });
            }
        }
    }
    binary::write_u32le(out,ranges);
    for offset,i in plan.elem_offsets {
        if offset < 0 || m.elements[i].items_len == 0 { continue; }
        binary::write_u32le(out,i as u32);
        binary::write_u32le(out,offset as u32);
        binary::write_u32le(out,m.elements[i].items_len as u32);
    }
    out.push(if m.elements.len > 0 { 1 } else { 0 });
    if m.elements.len > 0 { binary::write_u32le(out,store_drop_base(m)); }
    for side in 2 {
        binary::write_u32le(out,plan.signatures.len as u32);
        out.append(sigs);
    }
    sort(order) { a,b => compare(wdec::mod_slice(m,names[a]),wdec::mod_slice(m,names[b])) < 0 };
    for idx in order { binary::write_u32le(out,idx); }
    // Store ABI 5 omits the page directory for all-default memories.
    var pages: u8[>..] = [];
    for imp in m.imports {
        if imp.kind == wdec::ImportKindTag.Memory { pages.push(imp.mem_type.page_size_log2); }
    }
    for mt in m.memories { pages.push(mt.page_size_log2); }
    for size in pages {
        if size == 16 { continue; }
        out.append("PS01");
        binary::write_u32le(out,pages.len as u32);
        out.append(pages);
        break;
    }
    if plan.continuations {
        out.append("CT01");
        binary::write_u32le(out,1);
    }
    return true;
}
