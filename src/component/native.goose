namespace wcomp;

import std;
import binary;
import types.error;
import types.types;
import runtime.store;
import aot.store_layout;
import runtime.canonical;
import validate.subtype;
import decode.module;
import aot.serialized;
import aot.store_metadata;
import aot.store_elf;
import wasi.store_machine;
import wasi.native;
import component.linker;
import component.error;
import component.scope;

// A component plan may be instantiated more than once. Each Store gets
// independent mappings, contexts and guest stacks. Resolve functions via
// the ordinary component linker so lowerings still use the canonical ABI.

fn release_native(inst: ComponentInstance&) {
    if inst.native_modules.len == 0 { return; }
    inst.native_funcs.clear();
    // The byte buffers belong to this single-use ComponentInstance.
    // Keep them alive until the last reference to the instance expires.
    inst.native_busy.clear();
    inst.native_tables.clear();
    inst.native_globals.clear();
    inst.native_layouts.clear();
    for entry in inst.native_modules {
        let _ = wwasi::native_store_release(entry.base,entry.length);
    }
    inst.native_modules.clear();
    if inst.native_heap != 0 {
        let _ = wwasi::native_store_release(inst.native_heap,wwasi::GC_RESERVE);
        inst.native_heap = 0;
    }
    if inst.native_memory != 0 {
        let _ = wwasi::native_store_release(inst.native_memory,4328521728);
        inst.native_memory = 0;
    }
}

fn native_modules(eng: wrt::Engine&, inst: ComponentInstance&, bytes: const u8[:], images: const waot::ModuleImage[:],
    instances: i64) -> ComponentError {
    let mask = wwasi::native_store_cpu();
    if mask < 0 { return link_error("native Store requires Linux x64"); }
    // Intern complete recursion groups before publishing any pointers.
    // The engine retains the types. Only the component needs the mapping
    // from native image indices to canonical IDs.
    var gc = false;
    var extra: i64 = 0;
    var stride: i64 = 0;
    for image in images {
        if (image.isa & (mask as u32)) != image.isa { return link_error("unsupported native CPU features"); }
        let raw = bytes[image.start..image.start+image.length];
        var elf = waot::StoreElf {};
        if !waot::store_elf(raw,elf) { return link_error("invalid native Store ELF"); }
        var desc: u8[96] = [0;96];
        let base = wwasi::native_store_image(raw,desc,elf.rx,elf.end,elf.entry);
        if base <= 0 { return link_error("failed to map native Store ELF"); }
        let start = inst.native_data.len;
        inst.native_modules.push(NativeModule { start,base,image.length,elf,inst.native_ids.len,false });
        inst.native_data.append(desc);
        inst.native_data.append(raw);
        var m = wdec::Module {};
        var meta = waot::StoreMeta {};
        var code = waot::StoreCode {};
        if !waot::store_descriptor(raw,elf,base as u64,desc,m,meta,code) || meta.ctx_bytes > 67108864 ||
            !wwasi::native_tables_supported(m,meta,false,true) {
            return link_error("invalid native Store descriptor");
        }
        let first = eng.canonical_ids.len;
        let interned = wrt::intern_module_types(eng,m);
        if !wtype::err_is_ok(interned) { return runtime_error(interned); }
        inst.native_ids.append(eng.canonical_ids[first..]);
        eng.canonical_ids.resize(first,0);
        if meta.gc { gc = true; }
        extra += wwasi::native_gc_extra(m);
        let size = wwasi::native_bounds(m,meta,true).size;
        if size > stride { stride = size; }
    }
    let zeros: u8[4096] = [0;4096];
    var budget: i64 = 268435456;
    if gc {
        inst.native_overflow = 64*eng.canonical_parents.len;
        let descriptors = inst.native_overflow+extra;
        budget -= descriptors+wwasi::GC_RESERVE;
        if budget < 0 { return link_error("native Store type limit exceeded"); }
        for i in descriptors/4096 { inst.native_descriptors.append(zeros); }
        inst.native_descriptors.append(zeros[..descriptors%4096]);
        let heap = wwasi::native_store_heap(wwasi::GC_RESERVE);
        if heap <= 0 { return link_error("failed to reserve native managed heap"); }
        inst.native_heap = heap;
    }
    if stride > 0 && instances > budget/stride { return link_error("native Store frame limit exceeded"); }
    // Reserve all frames before publishing any pointers into their storage.
    inst.native_stride = stride;
    let size = instances*stride;
    for i in size/4096 { inst.native_frames.append(zeros); }
    inst.native_frames.append(zeros[..size%4096]);
    inst.native_busy.resize(instances,false);
    return ComponentError {};
}

fn native_component_memory(inst: ComponentInstance&, s: wrt::Store&, m: const wdec::Module&) -> ComponentError {
    if m.memories.len == 0 { return ComponentError {}; }
    let mt = m.memories[0];
    if s.mems.len != 0 || mt.shared || mt.page_size_log2 != 16 || mt.limits.min > (wwasi::STORE_MIRROR_MAX>>16) {
        return link_error("unsupported native memory layout");
    }
    let addr, err = wrt::mem_alloc(s,mt);
    if !wtype::err_is_ok(err) || addr != 0 { return link_error("failed to allocate native memory"); }
    let size = s.mems[0].byte_len as i64;
    s.mems[0].is_flat0 = true;
    s.fast_mem0.resize(size>>2,0);
    let memory = wwasi::native_store_memory(0,size);
    if memory <= 0 { return link_error("failed to reserve native linear memory"); }
    inst.native_memory = memory;
    return ComponentError {};
}

// A table type is invariant. Convert concrete element types to the
// engine registry before checking a provider from another module.
fn native_table_type(t: wtype::TableType, ids: const u32[:]) -> wtype::TableType {
    var ty = t;
    if ty.element.heap.kind == wtype::HeapKind.Defined {
        ty.element.heap.idx = ids[ty.element.heap.idx];
    }
    return ty;
}

fn native_types(inst: ComponentInstance&, id: i64,
    m: const wdec::Module&, meta: const waot::StoreMeta&, pos: i64, bounds: wwasi::FrameBounds) -> ComponentError {
    let f = inst.native_frames[pos..pos+inst.native_stride];
    let start = inst.native_modules[id].types;
    let ids = inst.native_ids[start..start+m.subtypes.len];
    wwasi::native_type_map(m,meta,ids,f,bounds);
    if inst.native_heap != 0 {
        let desc = wwasi::native_store_frame(inst.native_descriptors);
        if desc <= 0 { return link_error("missing native type descriptors"); }
        wwasi::native_gc_space(f,inst.native_heap as u64);
        if inst.native_cursor != 0 { wwasi::put64(f,0,inst.native_cursor); }
        wwasi::put64(f,112,desc as u64);
        if !inst.native_modules[id].described {
            inst.native_overflow = wwasi::native_gc_descriptors(m,ids,inst.native_descriptors,desc as u64,inst.native_overflow);
            inst.native_modules[id].described = true;
        }
    }
    for ty,i in meta.func_types { wwasi::put32(f,bounds.funcs+24*i+16,ids[ty]); }
    return ComponentError {};
}

// Mutable cells require the same type in both modules. A read-only
// import may widen the reference type, including to an abstract heap.
fn native_global_matches(eng: const wrt::Engine&, m: const wdec::Module&, ids: const u32[:],
    source: NativeGlobal, target: wtype::GlobalType) -> bool {
    if source.ty.mutable != target.mutable || source.ty.value.kind != target.value.kind { return false; }
    if target.value.kind != wtype::ValKind.Ref { return true; }
    var a = source.ty.value.ref_type;
    var b = target.value.ref_type;
    if b.heap.kind == wtype::HeapKind.ExactDefined { return false; }
    if target.mutable {
        if b.heap.kind == wtype::HeapKind.Defined { b.heap.idx = ids[b.heap.idx]; }
        return a == b;
    }
    if a.heap.kind == wtype::HeapKind.Defined {
        if b.heap.kind == wtype::HeapKind.Defined {
            if a.nullable && !b.nullable { return false; }
            let actual = wrt::CanonicalTypeId { eng.engine_id,a.heap.idx };
            let wanted = wrt::CanonicalTypeId { eng.engine_id,ids[b.heap.idx] };
            let ok,err = wrt::canonical_subtype(eng,actual,wanted,false,waot::MAX_SUBTYPE_DEPTH);
            return ok && wtype::err_is_ok(err);
        }
        a.heap = wtype::heap_abstract(source.family);
    }
    return wval::ref_matches(m,a,b);
}

// Keep direct core calls on the active guest stack. The ABI 5 function
// record supplies the defining context, including for a typed ref result.
// Zero entries still go through the checked scalar host trampoline.
fn native_import_links(eng: const wrt::Engine&, s: const wrt::Store&, inst: ComponentInstance&,
    m: const wdec::Module&, entry: NativeModule, refs: u64[>..]&, tables: u64[>..]&) -> ComponentError {
    var cells: u64[>..] = [];
    let ids = inst.native_ids[entry.types..entry.types+m.subtypes.len];
    // Validate in source order so the first rejected import and its
    // position agree with the host even when kinds are interleaved.
    for imp,position in m.imports {
        let group = wdec::mod_slice(m,imp.module_span);
        let name = wdec::mod_slice(m,imp.name_span);
        let ext,ok = wrt::store_lookup_link(s,group,name);
        if imp.kind == wdec::ImportKindTag.Memory {
            if !ok || ext.kind != wtype::ExternalKind.Memory || ext.addr != 0 || inst.native_memory == 0 {
                return link_error("missing native memory import");
            }
            let mt = imp.mem_type;
            let stored = s.mems[0];
            if mt.page_size_log2 != 16 || mt.shared || mt.index_type != stored.ty.index_type ||
                mt.limits.min > stored.cur_pages || (mt.limits.has_max &&
                (!stored.ty.limits.has_max || stored.ty.limits.max > mt.limits.max)) {
                return runtime_error(wrt::import_mismatch(imp.kind,group,name,position));
            }
        } else if imp.kind == wdec::ImportKindTag.Table {
            if !ok || ext.kind != wtype::ExternalKind.Table || ext.addr >= inst.native_tables.len {
                return link_error("missing native table import");
            }
            let table = inst.native_tables[ext.addr];
            let t = native_table_type(imp.table_type,ids);
            // The producer or an earlier importer can grow the table in a
            // start function. Read its ABI 5 descriptor at link time, even
            // for a re-export whose handle refers to a different frame.
            let offset = table.ptr-inst.native_layouts[0].base;
            if offset+24 > (inst.native_frames.len as u64) || table.ptr < inst.native_layouts[0].base {
                return link_error("invalid native table descriptor");
            }
            let length = binary::u32le(inst.native_frames,(offset as i64)+8);
            if t.element.heap.kind != table.ty.element.heap.kind || t.element.nullable != table.ty.element.nullable ||
                (t.element.heap.kind == wtype::HeapKind.Defined && t.element.heap.idx != table.ty.element.heap.idx) ||
                t.index_type != table.ty.index_type ||
                t.limits.min > length || (t.limits.has_max &&
                (!table.ty.limits.has_max || table.ty.limits.max > t.limits.max)) {
                return runtime_error(wrt::import_mismatch(imp.kind,group,name,position));
            }
            tables.push(table.ptr);
            inst.native_cross_calls = true;
        } else if imp.kind == wdec::ImportKindTag.Global {
            if !ok || ext.kind != wtype::ExternalKind.Global || ext.addr >= inst.native_globals.len {
                return link_error("missing native global import");
            }
            let source = inst.native_globals[ext.addr];
            if !native_global_matches(eng,m,ids,source,imp.global_type) {
                return runtime_error(wrt::import_mismatch(imp.kind,group,name,position));
            }
            cells.push(source.cell);
        } else if imp.kind == wdec::ImportKindTag.Func {
            if !ok || ext.kind != wtype::ExternalKind.Func || ext.addr >= s.funcs.len ||
                s.funcs[ext.addr].host_kind != wrt::HOST_NATIVE {
                refs.push(0);
                continue;
            }
            let target = s.funcs[ext.addr];
            if target.host_id >= inst.native_funcs.len || inst.native_funcs[target.host_id].handle != ext.addr {
                return link_error("foreign native function import");
            }
            let actual = wrt::CanonicalTypeId { eng.engine_id,target.host_canonical };
            let expected = wrt::CanonicalTypeId { eng.engine_id,ids[imp.type_idx] };
            let matches,err = wrt::canonical_subtype(eng,actual,expected,false,waot::MAX_SUBTYPE_DEPTH);
            if !wtype::err_is_ok(err) || !matches { return runtime_error(wrt::import_mismatch(imp.kind,group,name,position)); }
            refs.push(inst.native_funcs[target.host_id].record);
            inst.native_cross_calls = true;
        } else { return link_error("unsupported native core import"); }
    }
    // ABI 5 groups cells after function records.
    refs.append(cells);
    return ComponentError {};
}

fn requires_native_peer(m: const wdec::Module&, ty: wtype::SubTypeRec) -> bool {
    for j in ty.start1..ty.start1+ty.len1 {
        if m.val_types[j].kind == wtype::ValKind.Ref || m.val_types[j].kind == wtype::ValKind.V128 { return true; }
    }
    for j in ty.start2..ty.start2+ty.len2 {
        if m.val_types[j].kind == wtype::ValKind.Ref || m.val_types[j].kind == wtype::ValKind.V128 { return true; }
    }
    return false;
}

// A start function and an exported call both run on the caller's
// stack, even when the memory belongs to another core instance.
fn prepare_native_memory(inst: ComponentInstance&, s: wrt::Store&, index: i64, own: i64) -> i64 {
    let layout = inst.native_layouts[index];
    let at = index*inst.native_stride;
    let f = inst.native_frames[at..at+inst.native_stride];
    let memory = if inst.native_cross_calls { inst.native_memory } else { own };
    if memory != 0 {
        // A module without a memory can still call a function whose
        // defining module owns one. Keep its growth limit and page flags
        // in the active frame alongside the current committed byte count.
        if !layout.memory {
            for other,i in inst.native_layouts {
                if !other.memory { continue; }
                let src = i*inst.native_stride+wwasi::MEM_DESC;
                for j in 32 { f[wwasi::MEM_DESC+j] = inst.native_frames[src+j]; }
                break;
            }
        }
        wwasi::put64(f,wwasi::MEM_DESC+8,s.mems[0].byte_len);
        if wwasi::native_store_sync(s.fast_mem0,memory,1) != 0 {
            return -1;
        }
    }
    return memory;
}

fn bind_native<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, id: i64, group: i64) -> ComponentError {
    if id < 0 || id >= inst.native_modules.len || inst.native_count >= inst.native_busy.len {
        return link_error("unknown native module");
    }
    let entry = inst.native_modules[id];
    let desc = inst.native_data[entry.start..entry.start+96];
    let raw = inst.native_data[entry.start+96..entry.start+96+entry.length];
    var m = wdec::Module {};
    var meta = waot::StoreMeta {};
    var code = waot::StoreCode {};
    if !waot::store_descriptor(raw,entry.elf,entry.base as u64,desc,m,meta,code) {
        return link_error("invalid native Store descriptor");
    }
    if m.imported_funcs+m.imported_memories+m.imported_tables+m.imported_globals != m.imports.len || m.tags.len != 0 ||
        meta.exceptions || meta.threads || meta.continuations ||
        meta.memory_max.len > 1 || (s.epoch_deadline >= 0 && s.budget.interrupt_word == 0) {
        return link_error("unsupported native component features");
    }
    if m.memories.len == 1 && m.memories[0].limits.min > meta.memory_max[0] {
        return link_error("invalid native memory limits");
    }
    let index = inst.native_count;
    inst.native_count += 1;
    let pos = index*inst.native_stride;
    let f = inst.native_frames[pos..pos+inst.native_stride];
    var message: u8[>..] = [];
    var refs: u64[>..] = [];
    var tables: u64[>..] = [];
    let resolved = native_import_links(eng,s,inst,m,entry,refs,tables);
    if resolved.kind != ComponentErrorKind.None { return resolved; }
    let allocated = native_component_memory(inst,s,m);
    if allocated.kind != ComponentErrorKind.None { return allocated; }
    let memory = if meta.memory_max.len > 0 { inst.native_memory } else { 0 };
    if !wwasi::native_layout(m,meta,code,s,memory,f,message,0,refs,true) { return link_error(message); }
    let bounds = wwasi::native_bounds(m,meta,true);
    inst.native_layouts.push(NativeFrame { binary::u64le(f,wwasi::CTX+144),bounds.floor,bounds.hosts,m.imported_funcs,memory != 0 });
    for ptr,i in tables { wwasi::put64(f,bounds.tables+8*i,ptr); }
    let linked = native_types(inst,id,m,meta,pos,bounds);
    if linked.kind != ComponentErrorKind.None { return linked; }
    if s.budget.interrupt_word != 0 { wwasi::put64(f,wwasi::CTX+216,s.budget.interrupt_word); }
    if s.budget.has_fuel {
        if s.budget.fuel == 0 { return component_error(ComponentErrorKind.Runtime,"out of fuel"); }
        if !m.has_start { s.budget.fuel -= 1; }
        let fuel = s.budget.fuel;
        wwasi::put64(f,232,if fuel > 0x7fffffffffffffff { 0x7fffffffffffffff } else { fuel });
    }
    // Native init applies data and element segments and runs the core
    // start function once. It may call a previously linked module.
    let active_memory = prepare_native_memory(inst,s,index,memory);
    if active_memory < 0 { return link_error("native memory sync failed"); }
    let previous = inst.native_active;
    if inst.native_heap != 0 && inst.native_cursor == 0 { inst.native_cursor = binary::u64le(f,0); }
    activate_native(inst,index);
    inst.native_busy[index] = true;
    let result = wwasi::native_call(inst.native_frames,pos,pos+inst.native_stride,s,active_memory,code.init,0,wrt::HOST_COMPONENT,H);
    let finished = inst.native_frames[pos..pos+inst.native_stride];
    inst.native_busy[index] = false;
    activate_native(inst,previous);
    if s.budget.has_fuel { s.budget.fuel = binary::u64le(finished,232); }
    if result != 0 {
        if result == 0x7fff0001 && inst.error.kind != ComponentErrorKind.None { return inst.error; }
        return component_error(ComponentErrorKind.Runtime,wwasi::native_trap(result));
    }
    if active_memory != 0 && wwasi::native_store_sync(s.fast_mem0,active_memory,0) != 0 { return link_error("native memory sync failed"); }
    for ex, i in m.exports {
        let name = wdec::mod_slice(m,ex.name);
        if ex.kind == wtype::ExternalKind.Memory {
            bind_member(inst.bindings,group,name,CORE_MEMORY,0);
        } else if ex.kind == wtype::ExternalKind.Global {
            let ty,ok = wdec::mod_global_type(m,ex.index);
            let off = meta.global_offsets[ex.index] as u64;
            let width: u64 = if ex.index >= m.imported_globals && ty.value.kind == wtype::ValKind.V128 { 16 } else { 8 };
            if !ok || off < 240 || off+width > meta.ctx_bytes {
                return link_error("invalid native global export");
            }
            var value = NativeGlobal { inst.native_layouts[index].base+(wwasi::CTX as u64)+off,ty,wtype::HeapKind.Any };
            if ex.index < m.imported_globals { value.cell = refs[m.imported_funcs+ex.index]; }
            if ty.value.kind == wtype::ValKind.Ref {
                let h = ty.value.ref_type.heap;
                if h.kind == wtype::HeapKind.ExactDefined { return link_error("unsupported native global type"); }
                if h.kind == wtype::HeapKind.Defined {
                    let k = m.subtypes[h.idx].comp_kind;
                    value.family = if k == wtype::CompositeKind.Array { wtype::HeapKind.Array }
                        else if k == wtype::CompositeKind.Struct { wtype::HeapKind.Struct } else { wtype::HeapKind.Func };
                    value.ty.value.ref_type.heap.idx = inst.native_ids[entry.types+h.idx];
                }
            }
            bind_member(inst.bindings,group,name,CORE_GLOBAL,inst.native_globals.len);
            inst.native_globals.push(value);
        } else if ex.kind == wtype::ExternalKind.Table {
            let ty,ok = wdec::mod_table_type(m,ex.index);
            if !ok { return link_error("invalid native table export"); }
            let ptr = binary::u64le(finished,bounds.tables+8*ex.index);
            bind_member(inst.bindings,group,name,CORE_TABLE,inst.native_tables.len);
            inst.native_tables.push(NativeTable { ptr,native_table_type(ty,inst.native_ids[entry.types..]) });
        } else if ex.kind == wtype::ExternalKind.Func && ex.index >= m.imported_funcs {
            let ty = m.subtypes[meta.func_types[ex.index]];
            let slot = meta.export_slots[i];
            let sig = meta.export_sigs[slot];
            let direct = requires_native_peer(m,ty);
            if ty.len1 > 64 || ty.len2 > 64 || (!direct &&
                (!wwasi::native_params(m,ty.start1,ty.len1,sig.params) ||
                 !wwasi::native_params(m,ty.start2,ty.len2,sig.results))) {
                return link_error("unsupported native export signature");
            }
            let err = wrt::reserve_objects(s,1);
            if !wtype::err_is_ok(err) { return runtime_error(err); }
            let canonical = inst.native_ids[entry.types+meta.func_types[ex.index]];
            let host = wrt::FuncInst { mod_id: -1,inst_id: -1,host_canonical: canonical,
                host_kind: wrt::HOST_NATIVE,host_id: inst.native_funcs.len as u32, .. };
            let handle = wrt::append_host_func(s,host,
                m.val_types[ty.start1..ty.start1+ty.len1],m.val_types[ty.start2..ty.start2+ty.len2]);
            let record = binary::u64le(finished,bounds.refs+8*ex.index);
            let trampoline: u64 = if direct { 0 } else { code.exports[slot] };
            let func = code.defs[ex.index-m.imported_funcs];
            if func < code.first { return link_error("invalid native code range"); }
            let saved = save_name(inst.bindings,name);
            inst.native_funcs.push(NativeExport { index,id+1,ex.index,func-code.first,saved,handle,trampoline,record,func,memory });
            bind_member(inst.bindings,group,name,CORE_FUNC,handle);
        } else { return link_error("unsupported native component export"); }
    }
    return ComponentError {};
}

// Resolve a callback at the actual call site, which may be inside an
// unexported helper. Keep the adapter's error category and message.
fn attach_callback_trace(inst: ComponentInstance&, ex: NativeExport, pc: u64) {
    let entry = inst.native_modules[ex.module_id-1];
    let desc = inst.native_data[entry.start..entry.start+96];
    if pc < binary::u64le(desc,16) || pc >= binary::u64le(desc,24) { return; }
    let raw = inst.native_data[entry.start+96..entry.start+96+entry.length];
    var m = wdec::Module {};
    var meta = waot::StoreMeta {};
    var code = waot::StoreCode {};
    if !waot::store_descriptor(raw,entry.elf,entry.base as u64,desc,m,meta,code) { return; }
    var index: i64 = -1;
    for addr,i in code.defs {
        if addr <= pc && (index < 0 || addr > code.defs[index]) { index = i; }
    }
    if index < 0 { return; }
    let func = m.imported_funcs+(index as u32);
    var trace: u8[>..] = [];
    format(trace,"\nwasm backtrace:\n    0: module[",ex.module_id,"]+0x");
    wwasi::store_hex(trace,pc-code.first);
    format(trace," - func[",func,"]");
    for item in m.exports {
        if item.kind == wtype::ExternalKind.Func && item.index == func {
            format(trace," \x60",wdec::mod_slice(m,item.name),"\x60");
            break;
        }
    }
    trace.append("+0x");
    wwasi::store_hex(trace,pc-code.defs[index]);
    trace.push('\n');
    if inst.error.message.len+trace.len <= 256 { inst.error.message.append(trace); }
}

// A direct or indirect call can enter another module without using
// the component dispatcher. Its host calls must park the currently running
// stack. Keep module globals local and rebind the shared invocation state
// on entry and after a nested call returns.
fn activate_native(inst: ComponentInstance&, index: i64) {
    // A native call can allocate before and after a nested callback.
    // Hand the bump pointer to the next stack on every transition.
    if inst.native_heap != 0 {
        if inst.native_active >= 0 {
            inst.native_cursor = binary::u64le(inst.native_frames,inst.native_active*inst.native_stride);
        }
        if index >= 0 { wwasi::put64(inst.native_frames,index*inst.native_stride,inst.native_cursor); }
    }
    inst.native_active = index;
    if index < 0 || !inst.native_cross_calls { return; }
    let active = inst.native_layouts[index];
    let desc = active.base+(wwasi::MEM_DESC as u64);
    for layout,i in inst.native_layouts {
        let at = i*inst.native_stride;
        let f = inst.native_frames[at..at+inst.native_stride];
        wwasi::put64(f,wwasi::CTX+144,active.base);
        wwasi::put64(f,wwasi::CTX+40,active.base+(active.floor as u64));
        if layout.memory {
            wwasi::put64(f,wwasi::CTX+24,desc);
            wwasi::put64(f,384,desc);
        }
        for j in layout.imports { wwasi::put64(f,layout.hosts+32*j+16,active.base); }
    }
}

fn native_export<H>(s: wrt::Store&, inst: ComponentInstance&, id: u32) -> wtype::Error {
    if id >= inst.native_funcs.len { return wtype::err_new(wtype::ErrorKind.Host,"foreign native export"); }
    let ex = inst.native_funcs[id];
    if ex.trampoline == 0 { return wtype::err_new(wtype::ErrorKind.Host,"reference call requires a native peer"); }
    let nested = inst.native_busy[ex.index];
    let at = ex.index*inst.native_stride;
    let f = inst.native_frames[at..at+inst.native_stride];
    let layout = inst.native_layouts[ex.index];
    // A canonical lowering can call the guest's realloc while that same
    // instance waits for its import. Preserve the parked stack switch and
    // put nested argument/result buffers below its saved registers.
    var parked: u8[104] = [0;104];
    var offset = layout.floor-65536;
    if nested {
        let sp = binary::u64le(f,256);
        if sp < layout.base+(layout.floor as u64)+65536 || sp > binary::u64le(f,288) {
            return wtype::err_new(wtype::ErrorKind.Host,"call stack exhausted");
        }
        offset = (((sp-layout.base) as i64)-1024)& -16;
        for i in parked.len { parked[i] = f[248+i]; }
    }
    let args = layout.base+(offset as u64);
    let memory = prepare_native_memory(inst,s,ex.index,ex.memory);
    if memory < 0 { return wtype::err_new(wtype::ErrorKind.Host,"native memory sync failed"); }
    if nested { wwasi::put64(f,288,args); }
    let func = s.funcs[ex.handle];
    let base = s.stack.len-func.host_params_len;
    for i in func.host_params_len { wwasi::put64(f,offset+8*i,s.stack[base+i].lo); }
    s.stack.resize(base,wtype::Value {});
    wwasi::put64(f,320,args);
    wwasi::put64(f,328,args+512);
    if s.budget.has_fuel {
        let n = s.budget.fuel;
        wwasi::put64(f,232,if n > 0x7fffffffffffffff { 0x7fffffffffffffff } else { n });
    }
    let previous = inst.native_active;
    if inst.native_cross_calls || inst.native_heap != 0 { activate_native(inst,ex.index); }
    inst.native_busy[ex.index] = true;
    let result = wwasi::native_call(inst.native_frames,at,at+inst.native_stride,s,memory,ex.trampoline,ex.code,wrt::HOST_COMPONENT,H);
    let finished = inst.native_frames[at..at+inst.native_stride];
    let pc = binary::u64le(finished,344);
    if nested {
        for i in parked.len { finished[248+i] = parked[i]; }
    }
    inst.native_busy[ex.index] = nested;
    if inst.native_cross_calls || inst.native_heap != 0 { activate_native(inst,previous); }
    if s.budget.has_fuel { s.budget.fuel = binary::u64le(finished,232); }
    if memory != 0 && wwasi::native_store_sync(s.fast_mem0,memory,0) != 0 {
        return wtype::err_new(wtype::ErrorKind.Host,"native memory sync failed");
    }
    if result == 0x7fff0002 && s.budget.interrupt_word != 0 {
        return wtype::err_new(wtype::ErrorKind.Host,wwasi::native_trap(result));
    }
    if result == 0x7fff0001 && inst.error.kind != ComponentErrorKind.None {
        attach_callback_trace(inst,ex,pc);
        return wtype::err_new(wtype::ErrorKind.Host,inst.error.message);
    }
    if result != 0 {
        var msg: u8[>..] = [];
        format(msg,wwasi::native_trap(result),"\nwasm backtrace:\n    0: module[",ex.module_id,"]+0x");
        wwasi::store_hex(msg,ex.offset);
        format(msg," - func[",ex.func_index,"] \x60",inst.bindings.names[ex.name.start..ex.name.end],"\x60+0x0\n");
        return wtype::err_new(wtype::ErrorKind.Host,msg);
    }
    for i in func.host_results_len {
        let bits = binary::u64le(finished,offset+512+8*i);
        s.stack.push(wwasi::native_value(s.host_val_types[func.host_results_start+i].kind,bits));
    }
    return wtype::err_ok();
}
