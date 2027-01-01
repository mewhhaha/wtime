namespace wcomp;

import std;
import binary;
import types.error;
import types.types;
import runtime.store;
import runtime.view_io;
import runtime.exec;
import aot.store_layout;
import runtime.canonical;
import validate.subtype;
import decode.module;
import aot.serialized;
import aot.store_metadata;
import aot.store_elf;
import wasi.store_machine;
import wasi.store_cont;
import wasi.store_collect;
import wasi.native;
import wasi.store_target;
import component.linker;
import component.buffer_wakers;
import component.error;
import component.scope;

// A component plan may be instantiated more than once. Each Store gets
// independent mappings, contexts and guest stacks. Resolve functions via
// the ordinary component linker so lowerings still use the canonical ABI.

fn release_native(inst: ComponentInstance&) {
    release_buffer_wakers(inst);
    if inst.native_modules.len == 0 { return; }
    inst.native_funcs.clear();
    // The byte buffers belong to this single-use ComponentInstance.
    // Keep them alive until the last reference to the instance expires.
    inst.native_busy.clear();
    inst.native_poll = wwasi::NativePoll {};
    wwasi::release_async_roots(inst.native_pool,inst.native_async_roots);
    inst.native_async_roots = 0;
    inst.native_tables.clear();
    inst.native_globals.clear();
    for i in inst.native_layouts.len {
        wwasi::release_exceptions(inst.native_frames[inst.native_offsets[i]..]);
    }
    var fibers = native_fibers(inst);
    fibers.pool.limit = -1;
    wwasi::release_fibers(fibers);
    let _ = wwasi::take_warm_stack(fibers.pool,0);
    inst.native_tags.clear();
    inst.native_tag_ends.clear();
    inst.native_tag_fields.clear();
    inst.pending_exception = 0;
    inst.exception_records.clear();
    inst.exception_owner = 0;
    inst.native_pins.clear();
    inst.native_callers.len = 0;
    inst.native_weak.clear();
    inst.native_structs.clear();
    inst.native_layouts.clear();
    inst.gc_layouts.clear();
    inst.gc_fields.clear();
    inst.gc_tags.clear();
    inst.gc_roots.clear();
    inst.gc_images.clear();
    for entry in inst.native_modules {
        let _ = wwasi::native_store_release(entry.base,wwasi::store_mapping_length(entry.length,entry.elf));
    }
    inst.native_modules.clear();
    if inst.native_heap != 0 {
        wwasi::release_native_heap(inst.native_pool,inst.native_heap);
        inst.native_heap = 0;
    }
    wwasi::release_memories(inst.native_memories,inst.native_pool);
    wwasi::return_native_slots(inst.native_pool,inst.native_held);
    wwasi::release_native_store(inst.native_pool,inst.native_pool_store);
    inst.native_fields.clear();
}

let ROOT_STACK: i64 = wwasi::STACK_BYTES+16;

fn native_modules(eng: wrt::Engine&, inst: ComponentInstance&, bytes: const u8[:], images: const waot::ModuleImage[:],
    order: const i64[:]) -> ComponentError {
    let mask = wwasi::native_store_cpu();
    if mask < 0 { return link_error("native Store requires Linux x64"); }
    // Intern complete recursion groups before publishing any pointers.
    // The engine retains the types. Only the component needs the mapping
    // from native image indices to canonical IDs.
    var gc = false;
    var extra: i64 = 0;
    var sizes: i64[>..] = [];
    var spills: i64[>..] = [];
    var callbacks: bool[>..] = [];
    for image in images {
        if (image.isa & (mask as u32)) != image.isa { return link_error("unsupported native CPU features"); }
        let raw = bytes[image.start..image.start+image.length];
        var elf = waot::StoreElf {};
        let arm = waot::store_arch(wwasi::STORE_TARGET) == "aarch64";
        if !waot::store_elf(raw,elf,arm) { return link_error("invalid native Store ELF"); }
        var desc: u8[96] = [0;96];
        let base = wwasi::map_store_image(raw,elf,desc);
        if base <= 0 { return link_error("failed to map native Store ELF"); }
        let start = inst.native_data.len;
        inst.native_modules.push(NativeModule { start,base,image.length,elf,inst.native_ids.len,false });
        inst.native_data.append(desc);
        inst.native_data.append(raw);
        var m = wdec::Module {};
        var meta = waot::StoreMeta {};
        var code = waot::StoreCode {};
        if !waot::store_descriptor(raw,elf,base as u64,desc,m,meta,code) {
            return link_error("invalid native Store descriptor");
        }
        let problem = wrt::check_pool_module(eng.pool_limits,m,meta.ctx_bytes);
        if problem.len != 0 { return link_error(problem); }
        if meta.ctx_bytes > 67108864 || !wwasi::native_tables_supported(m,meta,false,true) {
            return link_error("invalid native Store descriptor");
        }
        let first = eng.canonical_ids.len;
        let interned = wrt::intern_module_types(eng,m);
        if !wtype::err_is_ok(interned) { return runtime_error(interned); }
        inst.native_ids.append(eng.canonical_ids[first..]);
        eng.canonical_ids.resize(first,0);
        if meta.gc { gc = true; }
        if meta.continuations { inst.native_continuations = true; }
        extra += wwasi::native_gc_extra(m);
        let bounds = wwasi::native_bounds(m,meta,true);
        spills.push(bounds.floor-bounds.tail-waot::STORE_CALL_BYTES);
        sizes.push(bounds.tail+waot::STORE_CALL_BYTES);
        // An import or a reference can reach another module or host.
        // Count conservatively even if the guest never makes the call.
        var linked = m.imports.len > 0 || m.tables.len > 0 || m.globals.len > 0 || meta.continuations || meta.gc;
        for v in m.val_types { if v.kind == wtype::ValKind.Ref { linked = true; break; } }
        callbacks.push(linked && meta.func_types.len > 0);
    }
    let zeros: u8[4096] = [0;4096];
    var budget: i64 = 268435456;
    if gc {
        inst.native_overflow = 64*eng.canonical_parents.len;
        let descriptors = inst.native_overflow+extra;
        budget -= descriptors+wwasi::GC_INITIAL;
        if budget < 0 { return link_error("native Store type limit exceeded"); }
        for i in descriptors/4096 { inst.native_descriptors.append(zeros); }
        inst.native_descriptors.append(zeros[..descriptors%4096]);
        inst.native_needs_heap = true;
    }
    // A module may occur many times or never. Reserve exactly the
    // planned frames up front so embedded addresses remain stable.
    var size: i64 = 0;
    var parked: i64 = 0;
    var leaf: i64 = 0;
    // A tail call in a peer still uses the active caller's StoreState.
    // Reserve the largest spill area among instantiated modules only.
    for id in order {
        if id < 0 || id >= sizes.len { return link_error("unknown native module"); }
        if spills[id] > inst.native_tail_bytes { inst.native_tail_bytes = spills[id]; }
    }
    for id in order {
        let extent = sizes[id]+inst.native_tail_bytes;
        if extent > budget-size { return link_error("native Store frame limit exceeded"); }
        size += extent;
        if callbacks[id] { parked += 1; } else { leaf = 1; }
    }
    // Reserve a root stack per possible parked invocation plus one for
    // calls which cannot re-enter. Only simultaneous calls consume slots.
    let available = (budget-size)/ROOT_STACK;
    if available == 0 && order.len > 0 { return link_error("native Store frame limit exceeded"); }
    let slots = if parked+leaf < available { parked+leaf } else { available };
    // A Goose byte arena may begin on an eight-byte boundary. Reserve
    // alignment space before publishing pointers, then keep every frame
    // (including the context's vector scratch area) aligned to 16 bytes.
    if gc { inst.native_heap_cap = budget-size-slots*ROOT_STACK+wwasi::GC_INITIAL; }
    let bytes_needed = size+slots*ROOT_STACK+15;
    for i in bytes_needed/4096 { inst.native_frames.append(zeros); }
    inst.native_frames.append(zeros[..bytes_needed%4096]);
    let first = wwasi::native_frame_padding(inst.native_frames);
    inst.native_stack_base = first+size;
    inst.native_offsets.push(first);
    inst.native_busy.resize(order.len,false);
    return ComponentError {};
}

// A table type is invariant. Convert concrete element types to the
// engine registry before checking a provider from another module.
fn native_table_type(t: wtype::TableType, ids: const u32[:]) -> wtype::TableType {
    var ty = t;
    if waot::store_indexed(ty.element.heap.kind) {
        ty.element.heap.idx = ids[ty.element.heap.idx];
    }
    return ty;
}

fn native_types(inst: ComponentInstance&, id: i64,
    m: const wdec::Module&, meta: const waot::StoreMeta&, pos: i64, bounds: wwasi::FrameBounds) -> ComponentError {
    let f = inst.native_frames[pos..pos+bounds.size];
    let start = inst.native_modules[id].types;
    let ids = inst.native_ids[start..start+m.subtypes.len];
    wwasi::native_type_map(m,meta,ids,f,bounds);
    if inst.native_heap != 0 {
        let desc = wwasi::native_store_frame(inst.native_descriptors);
        if desc <= 0 { return link_error("missing native type descriptors"); }
        wwasi::native_gc_space(f,inst.native_heap as u64,inst.native_heap_cap);
        if inst.native_cursor != 0 { wwasi::put64(f,0,inst.native_cursor); }
        wwasi::put64(f,112,desc as u64);
        if !inst.native_modules[id].described {
            inst.native_overflow = wwasi::native_gc_descriptors(m,ids,inst.native_descriptors,desc as u64,inst.native_overflow);
            register_native_structs(inst,m,ids);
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
    if target.mutable {
        if waot::store_indexed(b.heap.kind) { b.heap.idx = ids[b.heap.idx]; }
        return a == b;
    }
    if waot::store_indexed(a.heap.kind) {
        if waot::store_indexed(b.heap.kind) {
            if a.nullable && !b.nullable { return false; }
            let exact = b.heap.kind == wtype::HeapKind.ExactDefined;
            if exact && a.heap.kind != wtype::HeapKind.ExactDefined { return false; }
            let actual = wrt::CanonicalTypeId { eng.engine_id,a.heap.idx };
            let wanted = wrt::CanonicalTypeId { eng.engine_id,ids[b.heap.idx] };
            let ok,err = wrt::canonical_subtype(eng,actual,wanted,exact,waot::MAX_SUBTYPE_DEPTH);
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
    m: const wdec::Module&, entry: NativeModule, refs: u64[>..]&, tables: u64[>..]&, memories: u32[>..]&, tags: u32[>..]&) -> ComponentError {
    var cells: u64[>..] = [];
    let ids = inst.native_ids[entry.types..entry.types+m.subtypes.len];
    // Resolve names before checking types, preserving declaration order
    // for the first failure at either stage.
    var imports: wrt::ExternVal[>..] = [];
    for imp in m.imports {
        let group = wdec::mod_slice(m,imp.module_span);
        let name = wdec::mod_slice(m,imp.name_span);
        let ext,ok = wrt::store_lookup_link(s,group,name);
        if !ok {
            var msg: u8[>..] = [];
            format(msg,"unknown import \x60",group,"::",name,"\x60");
            return link_error(msg);
        }
        imports.push(ext);
    }
    for imp,position in m.imports {
        let group = wdec::mod_slice(m,imp.module_span);
        let name = wdec::mod_slice(m,imp.name_span);
        let ext = imports[position];
        let kind = if imp.kind == wdec::ImportKindTag.Func { 0 }
            else if imp.kind == wdec::ImportKindTag.Table { 1 }
            else if imp.kind == wdec::ImportKindTag.Memory { 2 }
            else if imp.kind == wdec::ImportKindTag.Global { 3 } else { 4 };
        let kinds: wtype::ExternalKind[5] = [wtype::ExternalKind.Func,wtype::ExternalKind.Table,
            wtype::ExternalKind.Memory,wtype::ExternalKind.Global,wtype::ExternalKind.Tag];
        if ext.kind != kinds[kind] {
            var msg: u8[>..] = [];
            format(msg,"import #",position," has wrong extern kind (expected kind ",kind,")");
            return link_error(msg);
        }
        if imp.kind == wdec::ImportKindTag.Memory {
            if ext.addr >= inst.native_memories.len {
                return link_error("missing native memory import");
            }
            let mt = imp.mem_type;
            let stored = s.mems[ext.addr];
            if mt.page_size_log2 != stored.ty.page_size_log2 || mt.shared != stored.ty.shared || mt.index_type != stored.ty.index_type ||
                mt.limits.min > stored.cur_pages || (mt.limits.has_max &&
                (!stored.ty.limits.has_max || stored.ty.limits.max > mt.limits.max)) {
                return runtime_error(wrt::import_mismatch(imp.kind,group,name,position));
            }
            memories.push(ext.addr);
        } else if imp.kind == wdec::ImportKindTag.Table {
            if ext.addr >= inst.native_tables.len {
                return link_error("missing native table import");
            }
            let table = inst.native_tables[ext.addr];
            let t = native_table_type(imp.table_type,ids);
            // The producer or an earlier importer can grow the table in a
            // start function. Read its ABI 5 descriptor at link time, even
            // for a re-export whose handle refers to a different frame.
            let offset = table.ptr-inst.native_layouts[0].base+(inst.native_offsets[0] as u64);
            if offset+24 > (inst.native_frames.len as u64) || table.ptr < inst.native_layouts[0].base {
                return link_error("invalid native table descriptor");
            }
            let length = binary::u32le(inst.native_frames,(offset as i64)+8);
            if t.element.heap.kind != table.ty.element.heap.kind || t.element.nullable != table.ty.element.nullable ||
                (waot::store_indexed(t.element.heap.kind) && t.element.heap.idx != table.ty.element.heap.idx) ||
                t.index_type != table.ty.index_type ||
                t.limits.min > length || (t.limits.has_max &&
                (!table.ty.limits.has_max || table.ty.limits.max > t.limits.max)) {
                return runtime_error(wrt::import_mismatch(imp.kind,group,name,position));
            }
            tables.push(table.ptr);
            inst.native_cross_calls = true;
        } else if imp.kind == wdec::ImportKindTag.Tag {
            if ext.addr >= inst.native_tags.len || inst.native_tags[ext.addr] != ids[imp.tag_type.function] {
                var msg: u8[>..] = [];
                format(msg,"incompatible tag import \x60",group,"\x60::\x60",name,"\x60");
                return link_error(msg);
            }
            tags.push(ext.addr);
        } else if imp.kind == wdec::ImportKindTag.Global {
            if ext.addr >= inst.native_globals.len {
                return link_error("missing native global import");
            }
            let source = inst.native_globals[ext.addr];
            if !native_global_matches(eng,m,ids,source,imp.global_type) {
                return runtime_error(wrt::import_mismatch(imp.kind,group,name,position));
            }
            cells.push(source.cell);
        } else if imp.kind == wdec::ImportKindTag.Func {
            if ext.addr >= s.funcs.len ||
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
        if m.val_types[j].kind == wtype::ValKind.Ref { return true; }
    }
    for j in ty.start2..ty.start2+ty.len2 {
        let v = m.val_types[j];
        if v.kind == wtype::ValKind.Ref && !waot::store_function_ref(m,v.ref_type.heap) { return true; }
    }
    return false;
}

// Keep the host field indices, machine offsets and tracing maps in the
// same Store-wide order for host-created and guest-defined tags.
fn register_native_tag(inst: ComponentInstance&, entry: NativeModule, m: const wdec::Module&, function: u32) -> u32 {
    let tag = inst.native_tags.len as u32;
    inst.native_tags.push(inst.native_ids[entry.types+function]);
    // fiber_tag records the ABI offset of each machine
    // word. Keep the mapping from typed fields to those words.
    let signature = m.subtypes[function];
    var word: i64 = 0;
    for i in signature.len1 {
        let v = m.val_types[signature.start1+i];
        let managed = waot::gc_compressed(m,wtype::StorageType { val_type: v, .. });
        let canonical: i64 = if managed && waot::store_indexed(v.ref_type.heap.kind) {
            inst.native_ids[entry.types+v.ref_type.heap.idx] as i64
        } else { -1 };
        inst.native_tag_fields.push(NativeExceptionField { v.kind,word,managed,canonical });
        word += if v.kind == wtype::ValKind.V128 { 2 } else { 1 };
    }
    inst.native_tag_ends.push(inst.native_tag_fields.len);
    var fibers = native_fibers(inst);
    wwasi::fiber_tag(fibers,m,signature);
    var trace = native_trace(inst);
    wwasi::trace_tag(trace,m,signature);
    return tag;
}

// Allocate from a mapped module's import type before instantiating it.
// Use the original declaration index, including non-tag imports, since
// names need not be unique. Publishing the new identity is a separate step.
fn new_native_tag(inst: ComponentInstance&, id: i64, position: i64) -> u32, ComponentError {
    if id < 0 || id >= inst.native_modules.len { return 0,link_error("unknown native module"); }
    let entry = inst.native_modules[id];
    let desc = inst.native_data[entry.start..entry.start+96];
    let raw = inst.native_data[entry.start+96..entry.start+96+entry.length];
    var m = wdec::Module {};
    var meta = waot::StoreMeta {};
    var code = waot::StoreCode {};
    if !waot::store_descriptor(raw,entry.elf,entry.base as u64,desc,m,meta,code) {
        return 0,link_error("invalid native Store descriptor");
    }
    if position < 0 || position >= m.imports.len || m.imports[position].kind != wdec::ImportKindTag.Tag {
        return 0,link_error("expected a native tag import");
    }
    let function = m.imports[position].tag_type.function;
    let tag = register_native_tag(inst,entry,m,function);
    return tag,ComponentError {};
}

fn bind_native<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, id: i64, group: i64) -> ComponentError {
    fn prepare(raw: const u8[:], m: wdec::Module&, meta: const waot::StoreMeta&) -> ComponentError {
        return ComponentError {};
    }
    fn initialize(m: const wdec::Module&, meta: const waot::StoreMeta&, code: const waot::StoreCode&,
        index: i64, pos: i64, bounds: wwasi::FrameBounds) -> ComponentError {
        let f = inst.native_frames[pos..pos+bounds.size];
        if s.budget.has_fuel {
            if s.budget.fuel == 0 { return component_error(ComponentErrorKind.Runtime,"out of fuel"); }
            if !m.has_start { s.budget.fuel -= 1; }
            let fuel = s.budget.fuel;
            wwasi::put64(f,232,if fuel > 0x7fffffffffffffff { 0x7fffffffffffffff } else { fuel });
        }
        // Native init applies data and element segments and runs the core
        // start function once. It may call a previously linked module.
        let previous = inst.native_active;
        if inst.native_heap != 0 && inst.native_cursor == 0 {
            inst.native_cursor = binary::u64le(f,0);
            inst.native_limit = binary::u64le(f,8);
        }
        activate_native(inst,index);
        inst.native_busy[index] = true;
        fn get_fibers() -> wwasi::FiberStore { return native_fibers(inst); }
        var trace = native_trace(inst);
        inst.native_depth += 1;
        let result = wwasi::native_call(inst.native_frames,pos,pos+bounds.size,s,inst.native_memories,code.init,0,wrt::HOST_COMPONENT,trace,get_fibers,H);
        inst.native_depth -= 1;
        let finished = inst.native_frames[pos..pos+bounds.size];
        inst.native_busy[index] = false;
        activate_native(inst,previous);
        if s.budget.has_fuel { s.budget.fuel = binary::u64le(finished,232); }
        if result == 255 { return runtime_error(record_native_exception(inst,pos)); }
        if result != 0 {
            if result == 0x7fff0001 && inst.error.kind != ComponentErrorKind.None { return inst.error; }
            return runtime_error(wwasi::native_error(result,wwasi::native_trap(result)));
        }
        return ComponentError {};
    }
    return bind_native_with(eng,s,inst,id,group,prepare,initialize);
}

// Prepared instances use the same import checks, fresh mappings and
// export bindings as new ones. Only their initial state comes from the host.
fn bind_native_with<Prepare,Initialize>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&,
    id: i64, group: i64) -> ComponentError {
    if id < 0 || id >= inst.native_modules.len || inst.native_layouts.len >= inst.native_busy.len {
        return link_error("unknown native module");
    }
    if inst.store_id != 0 && inst.store_id != s.store_id {
        return link_error("native instance belongs to another Store");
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
    if m.imported_funcs+m.imported_memories+m.imported_tables+m.imported_globals+m.imported_tags != m.imports.len ||
        meta.memory_max.len > 65 || (s.epoch_deadline >= 0 && s.budget.interrupt_word == 0) {
        return link_error("unsupported native component features");
    }
    let prepared = Prepare(raw,m,meta);
    if prepared.kind != ComponentErrorKind.None { return prepared; }
    // A failed link publishes no frame. A trapping initializer keeps
    // its frame alive because its table entries may already be visible.
    let index = inst.native_layouts.len;
    let pos = inst.native_offsets[index];
    var bounds = wwasi::native_bounds(m,meta,true,inst.native_tail_bytes);
    let extent = bounds.floor;
    if extent > inst.native_stack_base-pos { return link_error("native Store frame limit exceeded"); }
    // Instantiation is serial. Initializers and top-level exports always
    // enter on the first stack, after all persistent frame data.
    bounds.floor = inst.native_stack_base-pos;
    bounds.size = bounds.floor+ROOT_STACK;
    let f = inst.native_frames[pos..pos+bounds.size];
    var message: u8[>..] = [];
    var refs: u64[>..] = [];
    var tables: u64[>..] = [];
    var memories: u32[>..] = [];
    var tags: u32[>..] = [];
    wwasi::acquire_native_store(inst.native_pool,s.store_id,inst.native_pool_store,message);
    if message.len != 0 { return link_error(message); }
    let resolved = native_import_links(eng,s,inst,m,entry,refs,tables,memories,tags);
    if resolved.kind != ComponentErrorKind.None { return resolved; }
    wwasi::check_capacity(inst.native_pool,m.memories.len,m.tables.len,message);
    if message.len != 0 { return link_error(message); }
    // A prepared component may never be instantiated. Only take a heap
    // after admission, before publishing any pointers into the frame.
    if inst.native_needs_heap && inst.native_heap == 0 {
        if s.limits.max_gc_bytes < inst.native_heap_cap { inst.native_heap_cap = s.limits.max_gc_bytes; }
        if inst.native_heap_cap <= 0 { return link_error("native Store heap limit exceeded"); }
        let heap = wwasi::take_native_heap(inst.native_pool);
        if heap <= 0 { return link_error("failed to reserve native managed heap"); }
        inst.native_heap = heap;
        inst.native_weak_limit = s.limits.max_gc_mark_work;
    }
    let ready = wwasi::native_layout(m,meta,code,s,0,f,message,0,refs,true,inst.native_tail_bytes);
    if ready {
        message.append(wwasi::map_memories(m,meta,s,f,pos,bounds,inst.native_memories,memories,inst.native_pool));
    }
    if !ready || message.len != 0 {
        // The next link can reuse this frame with a different layout.
        for i in extent { f[i] = 0; }
        return link_error(message);
    }
    // Publish the charges with the frame, before calling an initializer.
    inst.store_id = s.store_id;
    wwasi::charge_native_slots(inst.native_pool,inst.native_held,m.memories.len,m.tables.len);
    // All frames in the same component use the first frame's wait queue.
    wwasi::put64(f,432,binary::u64le(f,wwasi::CTX+144)-((pos-inst.native_offsets[0]) as u64)+440);
    wwasi::put64(f,wwasi::CTX+40,binary::u64le(f,wwasi::CTX+144)+(bounds.floor as u64));
    inst.native_offsets.push(pos+extent);
    inst.native_layouts.push(NativeFrame { binary::u64le(f,wwasi::CTX+144),bounds.floor,bounds.hosts,m.imported_funcs,false });
    for ptr,i in tables { wwasi::put64(f,bounds.tables+8*i,ptr); }
    // Separate declarations with identical signatures have distinct
    // identities. Imported aliases retain the original Store tag ID.
    for t in m.tags {
        tags.push(register_native_tag(inst,entry,m,t.function));
    }
    for tag,i in tags { wwasi::put32(f,bounds.tags+4*i,tag); }
    var fibers = native_fibers(inst);
    if !wwasi::fiber_link_types(fibers,m,meta,code,binary::u64le(f,304)) { return link_error("invalid continuation signature"); }
    let linked = native_types(inst,id,m,meta,pos,bounds);
    if linked.kind != ComponentErrorKind.None { return linked; }
    if s.budget.interrupt_word != 0 { wwasi::put64(f,wwasi::CTX+216,s.budget.interrupt_word); }
    // Register the guest text for both fresh and restored Stores. A
    // prepared snapshot skips the initializer but can still fault.
    var trace = native_trace(inst);
    if inst.native_heap != 0 || inst.native_continuations {
        wwasi::trace_register_frame(trace,m,meta,code,inst.native_ids[entry.types..entry.types+m.subtypes.len],pos,bounds.tables,bounds.elements);
    } else {
        wwasi::trace_register_image(trace,code,pos);
    }
    let initialized = Initialize(m,meta,code,index,pos,bounds);
    if initialized.kind != ComponentErrorKind.None { return initialized; }
    let finished = inst.native_frames[pos..pos+bounds.size];
    for ex, i in m.exports {
        let name = wdec::mod_slice(m,ex.name);
        if ex.kind == wtype::ExternalKind.Memory {
            bind_member(inst.bindings,group,name,CORE_MEMORY,memories[ex.index]);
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
                if waot::store_indexed(h.kind) {
                    let k = m.subtypes[h.idx].comp_kind;
                    value.family = if k == wtype::CompositeKind.Array { wtype::HeapKind.Array }
                        else if k == wtype::CompositeKind.Struct { wtype::HeapKind.Struct }
                        else if k == wtype::CompositeKind.Cont { wtype::HeapKind.Cont } else { wtype::HeapKind.Func };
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
        } else if ex.kind == wtype::ExternalKind.Tag {
            bind_member(inst.bindings,group,name,0x84,tags[ex.index]);
        } else if ex.kind == wtype::ExternalKind.Func && ex.index < m.imported_funcs {
            // Alias the provider's handle, preserving its memory, code
            // and canonical type across a chain of re-exports.
            var ordinal: u32 = 0;
            for imp in m.imports {
                if imp.kind != wdec::ImportKindTag.Func { continue; }
                if ordinal == ex.index {
                    let target,ok = wrt::store_lookup_link(s,wdec::mod_slice(m,imp.module_span),wdec::mod_slice(m,imp.name_span));
                    if !ok || target.kind != wtype::ExternalKind.Func { return link_error("unknown import"); }
                    bind_member(inst.bindings,group,name,CORE_FUNC,target.addr);
                    break;
                }
                ordinal += 1;
            }
        } else if ex.kind == wtype::ExternalKind.Func {
            let ty = m.subtypes[meta.func_types[ex.index]];
            let slot = meta.export_slots[i];
            let sig = meta.export_sigs[slot];
            let direct = requires_native_peer(m,ty);
            if !direct &&
                (!wwasi::native_params(m,ty.start1,ty.len1,sig.params) ||
                 !wwasi::native_params(m,ty.start2,ty.len2,sig.results,true)) {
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
            inst.native_funcs.push(NativeExport { index,id+1,ex.index,func-code.first,saved,handle,trampoline,record,func });
            bind_member(inst.bindings,group,name,CORE_FUNC,handle);
        } else { return link_error("unsupported native component export"); }
    }
    inst.native_layouts[index].ready = true;
    return ComponentError {};
}

// The inline error buffer is small. Keep the complete callback trace
// available to the embedding until its next invocation.
fn attach_callback_trace(inst: ComponentInstance&) {
    let trace = native_callback_backtrace(inst);
    let room = 256-inst.error.message.len;
    if trace.len <= room { inst.error.message.append(trace); return; }
    var end: i64 = 0;
    for ch,i in trace[..room] {
        if ch == '\n' && i > 18 { end = i+1; }
    }
    inst.error.message.append(trace[..end]);
}

fn native_callback_backtrace(inst: const ComponentInstance&) -> u8[>..] {
    var trace: u8[>..] = [];
    var at: i64 = 0;
    while at < inst.native_callers.len {
        let before = at;
        for i in inst.native_modules.len {
            append_native_frames(inst,i+1,inst.native_callers.addresses[..inst.native_callers.len],at,trace);
            if at != before { break; }
        }
        if before == at { break; }
    }
    return trace;
}

// Resolve a run of callers in the same module from one descriptor.
fn append_native_frames(inst: const ComponentInstance&, module_id: i64,
    pcs: const u64[:], depth: i64&, trace: u8[>..]&) {
    let entry = inst.native_modules[module_id-1];
    let desc = inst.native_data[entry.start..entry.start+96];
    if pcs[depth] < binary::u64le(desc,16) || pcs[depth] >= binary::u64le(desc,24) { return; }
    let raw = inst.native_data[entry.start+96..entry.start+96+entry.length];
    var m = wdec::Module {};
    var meta = waot::StoreMeta {};
    var code = waot::StoreCode {};
    if !waot::store_descriptor(raw,entry.elf,entry.base as u64,desc,m,meta,code) { return; }
    while depth < pcs.len {
        let pc = pcs[depth];
        if pc < code.first || pc >= code.last { return; }
        var index: i64 = -1;
        for addr,i in code.defs {
            if addr <= pc && (index < 0 || addr > code.defs[index]) { index = i; }
        }
        if index < 0 { return; }
        let func = m.imported_funcs+(index as u32);
        if depth == 0 { trace.append("\nwasm backtrace:\n"); }
        format(trace,if depth < 10 { "    " } else { "   " },depth,": module[",module_id,"]+0x");
        wwasi::store_hex(trace,pc-code.first);
        format(trace," - func[",func,"]");
        for item in m.exports {
            if item.kind == wtype::ExternalKind.Func && item.index == func {
                format(trace," `",wdec::mod_slice(m,item.name),"`");
                break;
            }
        }
        trace.append("+0x");
        wwasi::store_hex(trace,pc-code.defs[index]);
        trace.push('\n');
        depth += 1;
    }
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
            let at = inst.native_offsets[inst.native_active];
            inst.native_cursor = binary::u64le(inst.native_frames,at);
            inst.native_limit = binary::u64le(inst.native_frames,at+8);
        }
        if index >= 0 {
            let at = inst.native_offsets[index];
            wwasi::put64(inst.native_frames,at,inst.native_cursor);
            wwasi::put64(inst.native_frames,at+8,inst.native_limit);
        }
    }
    inst.native_active = index;
    if index < 0 || !inst.native_cross_calls { return; }
    let active = inst.native_layouts[index];
    for layout,i in inst.native_layouts {
        let at = inst.native_offsets[i];
        let f = inst.native_frames[at..inst.native_offsets[i+1]];
        wwasi::put64(f,wwasi::CTX+144,active.base);
        wwasi::put64(f,wwasi::CTX+40,active.base+(active.floor as u64));
        for j in layout.imports { wwasi::put64(f,layout.hosts+32*j+16,active.base); }
    }
}

// Lend an idle linked Store to a joined Linux worker. The calling
// thread cannot enter the linker, allocator or callbacks until Run
// finishes. The kernel key lease remains with the pool on the parent.
// A live async poll is thread-bound. Reject one on entry and tear down
// an abandoned call on its worker before returning to the parent.
fn with_native_owner<Run>(s: wrt::Store&, inst: ComponentInstance&) -> wtype::Error {
    let owner = wrt::view_io(15,0,0,0);
    if owner <= 0 || owner != wrt::view_io(18,0,0,0) || s.store_id == 0 ||
        inst.store_id != s.store_id || inst.native_layouts.len == 0 || !wwasi::native_key_ready(s) {
        return wtype::err_new(wtype::ErrorKind.Host,"expected a local native Store and matching instance");
    }
    if inst.native_depth != 0 || inst.call_depth != 0 || inst.native_poll.waiting ||
        s.frames.len != 0 || s.keyed_paused || s.stack.len != 0 {
        return wtype::err_new(wtype::ErrorKind.Host,"native Store is active");
    }
    let original = s.key_thread;
    if wrt::view_io(28,0,0,0) != 0 { return wtype::err_new(wtype::ErrorKind.Host,"cannot start native Store owner"); }
    let worker = wrt::view_io(15,0,0,0);
    if s.private_key != 0 { s.key_thread = worker; }
    var result = wtype::err_ok();
    if worker <= 0 || worker == owner || !wwasi::native_key_ready(s) {
        result = wtype::err_new(wtype::ErrorKind.Host,"cannot transfer native Store lease");
    } else {
        result = Run();
        if inst.native_depth != 0 || inst.native_poll.waiting {
            release_native(inst);
            result = wtype::err_new(wtype::ErrorKind.Host,"native Store worker abandoned a parked call");
        }
    }
    s.key_thread = original;
    if wrt::view_io(29,0,0,0) != 0 || wrt::view_io(15,0,0,0) != owner || !wwasi::native_key_ready(s) {
        return wtype::err_new(wtype::ErrorKind.Host,"cannot restore native Store owner");
    }
    return result;
}

fn native_export<H>(s: wrt::Store&, inst: ComponentInstance&, id: u32) -> wtype::Error {
    var poll = wwasi::NativePoll {};
    return start_native_export(s,inst,id,poll,H);
}

fn start_native_export_prep(s: wrt::Store&, inst: ComponentInstance&, id: u32,
    poll: wwasi::NativePoll&, parked: u8[104]&) -> wtype::Error, i64, i64, bool {
    if id >= inst.native_funcs.len { return wtype::err_new(wtype::ErrorKind.Host,"foreign native export"),0,0,false; }
    let ex = inst.native_funcs[id];
    if ex.trampoline == 0 { return wtype::err_new(wtype::ErrorKind.Host,"reference call requires a native peer"),0,0,false; }
    let nested = inst.native_busy[ex.index];
    let at = inst.native_offsets[ex.index];
    // Distinct instances can park one another via canonical lowerings.
    // Re-entry into this instance instead uses its own saved stack.
    if !nested {
        let start = inst.native_stack_base+inst.native_depth*ROOT_STACK;
        if start > inst.native_frames.len-ROOT_STACK {
            return wtype::err_new(wtype::ErrorKind.Host,"call stack exhausted"),0,0,false;
        }
        inst.native_layouts[ex.index].floor = start-at;
    }
    let layout = inst.native_layouts[ex.index];
    let end = at+layout.floor+ROOT_STACK;
    let f = inst.native_frames[at..end];
    if !nested {
        wwasi::put64(f,wwasi::CTX+40,layout.base+(layout.floor as u64));
        wwasi::put64(f,288,(layout.base+((layout.floor+ROOT_STACK) as u64))&0xfffffffffffffff0);
    }
    let func = s.funcs[ex.handle];
    let base = s.stack.len-func.host_params_len;
    if base < 0 { return wtype::err_new(wtype::ErrorKind.Host,"missing native argument"),0,0,false; }
    for v,i in s.stack[base..] {
        if v.kind != s.host_val_types[func.host_params_start+i].kind {
            return wtype::err_new(wtype::ErrorKind.Host,"wrong native argument type"),0,0,false;
        }
    }
    let input_bytes = wwasi::native_value_bytes(s.host_val_types[func.host_params_start..func.host_params_start+func.host_params_len]);
    let bytes = input_bytes+wwasi::native_value_bytes(s.host_val_types[func.host_results_start..func.host_results_start+func.host_results_len]);
    if bytes > waot::STORE_CALL_BYTES { return wtype::err_new(wtype::ErrorKind.ResourceLimit,"native call buffer exhausted"),0,0,false; }
    var offset = inst.native_offsets[ex.index+1]-at-waot::STORE_CALL_BYTES;
    if nested {
        let sp = binary::u64le(f,256);
        if sp < layout.base+(layout.floor as u64)+(waot::STORE_CALL_BYTES as u64) || sp > binary::u64le(f,288) {
            return wtype::err_new(wtype::ErrorKind.Host,"call stack exhausted"),0,0,false;
        }
        offset = (((sp-layout.base) as i64)-bytes)& -16;
        for i in parked.len { parked[i] = f[248+i]; }
    }
    if poll.enabled && !nested {
        let err = wwasi::acquire_async_root(inst.native_pool,poll);
        if !wtype::err_is_ok(err) { return err,0,0,false; }
        if poll.charged { inst.native_async_roots += 1; }
    }
    let args = layout.base+(offset as u64);
    if nested { wwasi::put64(f,288,args); }
    var arg_at = offset;
    for v in s.stack[base..] { arg_at += wwasi::write_native_value(f,arg_at,v); }
    s.stack.resize(base,wtype::Value {});
    wwasi::put64(f,320,args);
    wwasi::put64(f,328,args+(input_bytes as u64));
    if s.budget.has_fuel {
        let n = s.budget.fuel;
        wwasi::put64(f,232,if n > 0x7fffffffffffffff { 0x7fffffffffffffff } else { n });
    }
    let previous = inst.native_active;
    activate_native(inst,ex.index);
    inst.native_busy[ex.index] = true;
    if !nested { inst.native_depth += 1; }
    return wtype::err_ok(),base,previous,nested;
}

fn start_native_export<H>(s: wrt::Store&, inst: ComponentInstance&, id: u32, poll: wwasi::NativePoll&) -> wtype::Error {
    var parked: u8[104] = [0;104];
    let err, base, previous, nested = start_native_export_prep(s,inst,id,poll,parked);
    if !wtype::err_is_ok(err) { return err; }
    return drive_native_export(s,inst,id,base,previous,parked[..if nested { parked.len } else { 0 }],poll,wtype::err_ok(),H);
}

fn drive_native_export_finish(s: wrt::Store&, inst: ComponentInstance&, id: u32, base: i64,
    previous: i64, parked: const u8[:], poll: wwasi::NativePoll&, failure: wtype::Error, result: i64) -> wtype::Error {
    let ex = inst.native_funcs[id];
    let func = s.funcs[ex.handle];
    let nested = parked.len != 0;
    let at = inst.native_offsets[ex.index];
    let layout = inst.native_layouts[ex.index];
    let end = at+layout.floor+ROOT_STACK;
    if result != 0x7fff0001 && poll.fault_pc == 0 { inst.native_callers.len = 0; }
    if poll.waiting { return wtype::err_ok(); }
    if poll.charged {
        wwasi::release_async_roots(inst.native_pool,1);
        inst.native_async_roots -= 1;
        poll.charged = false;
    }
    if !nested { inst.native_depth -= 1; }
    let finished = inst.native_frames[at..end];
    let output = binary::u64le(finished,328);
    if nested {
        for i in parked.len { finished[248+i] = parked[i]; }
    }
    inst.native_busy[ex.index] = nested;
    activate_native(inst,previous);
    if s.budget.has_fuel { s.budget.fuel = binary::u64le(finished,232); }
    if result == 255 { return record_native_exception(inst,at); }
    if result == (wwasi::FIBER_LIMIT as i64) {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit,str("maximum concurrent stacks limit of ",inst.fiber_pool.denied_limit," reached"));
    }
    if result == 0x7fff0002 && s.budget.interrupt_word != 0 {
        return wwasi::native_error(result,wwasi::native_trap(result));
    }
    if result == 0x7fff0001 && inst.error.kind != ComponentErrorKind.None {
        attach_callback_trace(inst);
        return wtype::err_new(wtype::ErrorKind.Host,inst.error.message);
    }
    if result == 0x7fff0001 && !wtype::err_is_ok(failure) { return failure; }
    if result != 0 {
        var msg: u8[>..] = [];
        if poll.fault_pc != 0 {
            msg.append(wwasi::native_trap(result));
            msg.append(native_callback_backtrace(inst));
            return wwasi::native_error(result,msg);
        }
        format(msg,wwasi::native_trap(result),"\nwasm backtrace:\n    0: module[",ex.module_id,"]+0x");
        wwasi::store_hex(msg,ex.offset);
        format(msg," - func[",ex.func_index,"] \x60",inst.bindings.names[ex.name.start..ex.name.end],"\x60+0x0\n");
        return wwasi::native_error(result,msg);
    }
    var result_at = (output-layout.base) as i64;
    for i in func.host_results_len {
        let vt = s.host_val_types[func.host_results_start+i];
        if vt.kind != wtype::ValKind.Ref {
            s.stack.push(wwasi::read_native_value(finished,result_at,vt.kind));
            result_at += if vt.kind == wtype::ValKind.V128 { 16 } else { 8 };
            continue;
        }
        let bits = binary::u64le(finished,result_at);
        result_at += 8;
        if bits == 0 && vt.ref_type.nullable {
            s.stack.push(wtype::val_default(vt));
            continue;
        }
        var found = false;
        for peer in inst.native_funcs {
            if peer.record == bits && bits != 0 {
                s.stack.push(wtype::val_ref(wrt::store_func_ref(s,peer.handle)));
                found = true;
                break;
            }
        }
        if !found {
            s.stack.resize(base,wtype::Value {});
            return wtype::err_new(wtype::ErrorKind.Host,"unexported native function reference");
        }
    }
    return wtype::err_ok();
}

fn drive_native_export<H>(s: wrt::Store&, inst: ComponentInstance&, id: u32, base: i64,
    previous: i64, parked: const u8[:], poll: wwasi::NativePoll&, failed: wtype::Error) -> wtype::Error {
    let ex = inst.native_funcs[id];
    let at = inst.native_offsets[ex.index];
    let layout = inst.native_layouts[ex.index];
    let end = at+layout.floor+ROOT_STACK;
    fn get_fibers() -> wwasi::FiberStore { return native_fibers(inst); }
    var trace = native_trace(inst);
    inst.native_callers.len = 0;
    var failure = failed;
    let result = wwasi::native_call_with_error(inst.native_frames,at,end,s,inst.native_memories,
        ex.trampoline,ex.code,wrt::HOST_COMPONENT,trace,failure,poll,get_fibers,H);
    return drive_native_export_finish(s,inst,id,base,previous,parked,poll,failure,result);
}

fn native_trace(inst: ComponentInstance&) -> wwasi::NativeTrace {
    return wwasi::NativeTrace { inst.gc_layouts,inst.gc_tags,inst.gc_fields,inst.gc_roots,inst.gc_images,inst.gc_maps,inst.native_pins,&inst.native_weak,&inst.native_callers };
}

fn native_fibers(inst: ComponentInstance&) -> wwasi::FiberStore {
    var fibers = wwasi::FiberStore { inst.fiber_types,inst.fiber_tags,inst.fiber_offsets,inst.fiber_stacks,
        inst.fiber_handles,inst.fiber_free_head,inst.fiber_bound,inst.fiber_pool,inst.native_offsets,null };
    var pool = inst.native_pool;
    if pool { fibers.shared .= &pool.stacks; }
    return fibers;
}

// A host import may request a full collection while its caller is parked.
// Use the active frame's cursor until activate_native hands it back.
fn collect_native_caller(inst: ComponentInstance&, poll: wwasi::NativePoll = wwasi::NativePoll {}, host_request: u64 = 0) -> wtype::Error {
    let index = inst.native_active;
    if index < 0 || index >= inst.native_busy.len || !inst.native_busy[index] {
        return wtype::err_new(wtype::ErrorKind.Host,"no active native caller");
    }
    if inst.native_heap == 0 { return wtype::err_ok(); }
    var trace = native_trace(inst);
    var fs = native_fibers(inst);
    let site = if poll.pending_debit != 0 { wwasi::CollectionSite.Fuel } else { wwasi::CollectionSite.Callback };
    if wwasi::collect_native(trace,inst.native_frames,inst.native_offsets[index],fs,site,host_request) != 0 {
        return wtype::err_new(wtype::ErrorKind.Host,"native collection failed");
    }
    return wtype::err_ok();
}

// Unlisted contref locals can still be live during a host callback.
// Only an idle Store can reclaim detached continuation chains.
fn collect_native_store(inst: ComponentInstance&) -> wtype::Error {
    for active in inst.native_busy {
        if active { return wtype::err_new(wtype::ErrorKind.Host,"native Store is active"); }
    }
    if inst.native_layouts.len == 0 || (inst.native_heap == 0 && inst.fiber_handles.len == 0) { return wtype::err_ok(); }
    var trace = native_trace(inst);
    var fs = native_fibers(inst);
    let first = inst.native_offsets[0];
    wwasi::put64(inst.native_frames,first,inst.native_cursor);
    wwasi::put64(inst.native_frames,first+8,inst.native_limit);
    var e = wwasi::Evacuation {};
    if wwasi::compact_native(trace,inst.native_frames,first,fs,wwasi::CollectionSite.Idle,e) != 0 {
        return wtype::err_new(wtype::ErrorKind.Host,"native collection failed");
    }
    inst.native_cursor = binary::u64le(inst.native_frames,first);
    wwasi::fiber_sweep(fs,e.marked);
    return wtype::err_ok();
}

// A caught guest exception can outlive a call and move through other
// modules. The record itself stays in a slab until release_native. The
// collector rewrites its managed fields in place, so read on demand.
var next_exception_owner: u64 = 1;

fn record_native_exception(inst: ComponentInstance&, at: i64) -> wtype::Error {
    let ptr = binary::u64le(inst.native_frames,at+128);
    wwasi::put64(inst.native_frames,at+128,0);
    inst.pending_exception = ptr;
    var message: u8[>..] = [];
    wwasi::append_native_exception(message,ptr);
    return wtype::err_new(wtype::ErrorKind.Host,message);
}

fn take_pending_exception(inst: ComponentInstance&) -> NativeException, bool {
    if inst.pending_exception == 0 { return NativeException {},false; }
    if inst.exception_owner == 0 {
        inst.exception_owner = next_exception_owner;
        next_exception_owner += 1;
    }
    let ex = NativeException { inst.exception_owner,inst.exception_records.len };
    inst.exception_records.push(inst.pending_exception);
    // A later catch must not free the record that the host keeps.
    var mark: u8[1] = [0];
    if wwasi::heap_copy(mark,inst.pending_exception+4,0) {
        mark[0] |= 1;
        let _ = wwasi::heap_copy(mark,inst.pending_exception+4,1);
    }
    inst.pending_exception = 0;
    return ex,true;
}

fn native_exception_tag(inst: const ComponentInstance&, ex: NativeException) -> u32, bool {
    if ex.owner == 0 || ex.owner != inst.exception_owner ||
        ex.slot < 0 || ex.slot >= inst.exception_records.len { return 0,false; }
    var data: u8[4] = [0;4];
    if !wwasi::heap_copy(data,inst.exception_records[ex.slot],0) { return 0,false; }
    let tag = binary::u32le(data,0);
    return tag,tag < inst.native_tag_ends.len && tag < inst.fiber_tags.len;
}

fn read_exception_field(inst: const ComponentInstance&, ex: NativeException, index: i64,
    managed: bool, data: u8[:]) -> wtype::ValKind, bool {
    let tag,ok = native_exception_tag(inst,ex);
    if !ok { return wtype::ValKind.I32,false; }
    let start = if tag == 0 { 0 } else { inst.native_tag_ends[tag-1] };
    if index < 0 || index >= inst.native_tag_ends[tag]-start { return wtype::ValKind.I32,false; }
    let field = inst.native_tag_fields[start+index];
    if managed != field.managed || (field.kind == wtype::ValKind.Ref && !managed) { return field.kind,false; }
    let layout = inst.fiber_tags[tag];
    let offset = inst.fiber_offsets[layout.offsets+field.word];
    let size: i64 = if field.kind == wtype::ValKind.V128 { 16 } else { 8 };
    if data.len < size { return field.kind,false; }
    return field.kind,wwasi::heap_copy(data[..size],inst.exception_records[ex.slot]+(offset as u64),0);
}

fn native_exception_field(inst: const ComponentInstance&, ex: NativeException, index: i64) -> wtype::Value, bool {
    var data: u8[16] = [0;16];
    let kind,ok = read_exception_field(inst,ex,index,false,data);
    if !ok { return wtype::Value {},false; }
    let bits = binary::u64le(data,0);
    if kind == wtype::ValKind.V128 { return wtype::val_v128(bits,binary::u64le(data,8)),true; }
    return wwasi::native_value(kind,bits),true;
}

// Give the callback a root index, never a native address masquerading
// as an interpreter reference. Collections update the root in place.
fn with_exception_reference<Use>(inst: ComponentInstance&, ex: NativeException, index: i64) -> bool {
    var data: u8[8] = [0;8];
    let _,ok = read_exception_field(inst,ex,index,true,data);
    if !ok { return false; }
    let slot = inst.native_pins.len;
    inst.native_pins.push(binary::u64le(data,0));
    Use(slot);
    inst.native_pins.resize(slot,0);
    return true;
}

// Host callbacks return the outcome of one of these functions directly.
// Status 255 is delivered to the guest by native_callback. Other host
// errors remain traps and cannot match a guest catch_all.
fn throw_native_exception(inst: ComponentInstance&, ex: NativeException) -> wtype::Error {
    let index = inst.native_active;
    if index < 0 || index >= inst.native_busy.len || !inst.native_busy[index] {
        return wtype::err_new(wtype::ErrorKind.Host,"no active native caller");
    }
    let _,valid = native_exception_tag(inst,ex);
    if !valid { return wtype::err_new(wtype::ErrorKind.Host,"invalid native exception"); }
    wwasi::put64(inst.native_frames,inst.native_offsets[index]+128,inst.exception_records[ex.slot]);
    return wtype::err_ok();
}

// Pass numeric values and managed root slots in declaration order within
// each list. A reference must have the tag field's canonical type.
fn throw_native_values(inst: ComponentInstance&, tag: u32, values: const wtype::Value[:],
    roots: const i64[:] = []) -> wtype::Error {
    let index = inst.native_active;
    if index < 0 || index >= inst.native_busy.len || !inst.native_busy[index] {
        return wtype::err_new(wtype::ErrorKind.Host,"no active native caller");
    }
    if tag >= inst.native_tag_ends.len || tag >= inst.fiber_tags.len {
        return wtype::err_new(wtype::ErrorKind.Host,"invalid native tag");
    }
    let start = if tag == 0 { 0 } else { inst.native_tag_ends[tag-1] };
    if values.len+roots.len != inst.native_tag_ends[tag]-start {
        return wtype::err_new(wtype::ErrorKind.Host,"wrong native exception arity");
    }
    let layout = inst.fiber_tags[tag];
    var data: u8[>..] = [];
    data.resize(8*layout.words,0);
    var root: i64 = 0;
    var scalar: i64 = 0;
    for field in inst.native_tag_fields[start..inst.native_tag_ends[tag]] {
        if field.kind == wtype::ValKind.Ref {
            if field.canonical < 0 || root >= roots.len || native_struct_type(inst,roots[root]) != field.canonical {
                return wtype::err_new(wtype::ErrorKind.Host,"expected a matching rooted struct");
            }
            wwasi::put64(data,8*field.word,inst.native_pins[roots[root]]);
            root += 1;
            continue;
        }
        if scalar >= values.len || values[scalar].kind != field.kind {
            return wtype::err_new(wtype::ErrorKind.Host,"expected a matching numeric exception field");
        }
        let value = values[scalar];
        scalar += 1;
        wwasi::put64(data,8*field.word,value.lo);
        if field.kind == wtype::ValKind.V128 { wwasi::put64(data,8*field.word+8,value.hi); }
    }
    var fibers = native_fibers(inst);
    let result = wwasi::fiber_throw(fibers,inst.native_frames[inst.native_offsets[index]..],tag,data);
    if result != 255 { return wwasi::native_error(result as i64,wwasi::native_trap(result as i64)); }
    return wtype::err_ok();
}

// Keep numeric struct fields once per canonical type. The collector
// already records object sizes and managed field offsets separately.
fn register_native_structs(inst: ComponentInstance&, m: const wdec::Module&, ids: const u32[:]) {
    for ty,i in m.subtypes {
        if ty.comp_kind != wtype::CompositeKind.Struct || ty.has_descriptor || ty.has_describes { continue; }
        let id = ids[i] as i64;
        if id >= inst.native_structs.len { inst.native_structs.resize(id+1,NativeStructLayout {}); }
        if inst.native_structs[id].first >= 0 { continue; }
        let first = inst.native_fields.len;
        var pos: u32 = 8;
        for j in ty.len1 {
            let storage = m.fields[ty.start1+j].storage;
            let kind = wtype::storage_unpacked(storage).kind;
            if kind == wtype::ValKind.Ref { break; }
            let width = waot::gc_width(m,storage);
            pos = waot::gc_field_offset(pos,width);
            inst.native_fields.push(NativeStructField { kind,pos,width });
            pos += width;
        }
        if inst.native_fields.len == first+ty.len1 {
            inst.native_structs[id] = NativeStructLayout { first,ty.len1 };
        } else { inst.native_fields.resize(first,NativeStructField { wtype::ValKind.I32,0,0 }); }
    }
}

fn native_tag_struct_type(inst: const ComponentInstance&, tag: u32, index: i64) -> i64 {
    if tag >= inst.native_tag_ends.len { return -1; }
    let start = if tag == 0 { 0 } else { inst.native_tag_ends[tag-1] };
    if index < 0 || index >= inst.native_tag_ends[tag]-start { return -1; }
    let id = inst.native_tag_fields[start+index].canonical;
    if id < 0 || id >= inst.gc_layouts.len || inst.gc_layouts[id].array { return -1; }
    return id;
}

fn native_object_type(inst: const ComponentInstance&, slot: i64, kind: u32) -> i64 {
    if slot < 0 || slot >= inst.native_pins.len || inst.native_heap == 0 { return -1; }
    let ptr = inst.native_pins[slot];
    let limit = if inst.native_active < 0 { inst.native_cursor }
        else { binary::u64le(inst.native_frames,inst.native_offsets[inst.native_active]) };
    if ptr < (inst.native_heap as u64) || (ptr&7) != 0 || ptr >= limit { return -1; }
    var header: u8[4] = [0;4];
    if !wwasi::heap_copy(header,ptr,0) { return -1; }
    let word = binary::u32le(header,0);
    if (word&7) != kind { return -1; }
    return (word>>3) as i64;
}

fn native_struct_type(inst: const ComponentInstance&, slot: i64) -> i64 {
    return native_object_type(inst,slot,0);
}

// Accept scoped numeric struct roots only. Never expose a movable
// address to the host. A recycled slot gets a distinct identity.
struct NativeWeakHandle {
    slot: i64 = -1,
    id: u64 = 0,
}

var next_native_weak: u64 = 1;

fn native_weak_edge(inst: ComponentInstance&, owner: i64, key: i64, value: i64 = -1) -> NativeWeakHandle, wtype::Error {
    if native_struct_type(inst,owner) < 0 || native_struct_type(inst,key) < 0 ||
        (value != -1 && native_struct_type(inst,value) < 0) {
        return NativeWeakHandle {},wtype::err_new(wtype::ErrorKind.Host,"invalid weak reference operands");
    }
    let ptr: u64 = if value == -1 { 0 } else { inst.native_pins[value] };
    return register_native_edge(inst,inst.native_pins[owner],inst.native_pins[key],ptr);
}

// A weak table is a mutable nullable reference array with consecutive
// key and value slots. Registration itself does not keep it alive.
fn register_native_weak_table(inst: ComponentInstance&, root: i64) -> wtype::Error {
    let ty = native_object_type(inst,root,2);
    var header: u8[8] = [0;8];
    if ty < 0 || ty >= inst.gc_layouts.len || !inst.gc_layouts[ty].weak_eligible ||
        !wwasi::heap_copy(header,inst.native_pins[root],0) || (binary::u32le(header,4)&1) != 0 {
        return wtype::err_new(wtype::ErrorKind.Host,"expected a mutable array of nullable reference pairs");
    }
    let owner = inst.native_pins[root];
    for edge in inst.native_weak {
        if edge.owner == owner && edge.key == 0 { return wtype::err_ok(); }
    }
    let _,err = register_native_edge(inst,owner,0,0);
    return err;
}

fn register_native_edge(inst: ComponentInstance&, owner: u64, key: u64, ptr: u64) -> NativeWeakHandle, wtype::Error {
    var slot = inst.native_weak.len;
    for edge,i in inst.native_weak {
        if edge.id == 0 { slot = i; break; }
    }
    if slot >= inst.native_weak_limit || slot >= 0x7fffffff || next_native_weak == 0 {
        return NativeWeakHandle {},wtype::err_new(wtype::ErrorKind.ResourceLimit,"weak reference limit");
    }
    if slot == inst.native_weak.len { inst.native_weak.push(wwasi::NativeWeakEdge {}); }
    let id = next_native_weak;
    next_native_weak += 1;
    inst.native_weak[slot] = wwasi::NativeWeakEdge { id,owner,key,ptr };
    return NativeWeakHandle { slot,id },wtype::err_ok();
}

fn native_weak_live(inst: const ComponentInstance&, h: NativeWeakHandle) -> bool {
    return h.id != 0 && h.slot >= 0 && h.slot < inst.native_weak.len && inst.native_weak[h.slot].id == h.id;
}

fn remove_native_weak(inst: ComponentInstance&, h: NativeWeakHandle) {
    if native_weak_live(inst,h) { inst.native_weak[h.slot] = wwasi::NativeWeakEdge {}; }
}

fn with_native_weak<Use>(inst: ComponentInstance&, h: NativeWeakHandle) -> bool, wtype::Error {
    if !native_weak_live(inst,h) { return false,wtype::err_ok(); }
    let edge = inst.native_weak[h.slot];
    let slot = inst.native_pins.len;
    inst.native_pins.push(if edge.value != 0 { edge.value } else { edge.key });
    let err = Use(slot);
    inst.native_pins.resize(slot,0);
    return true,err;
}

fn native_struct_field(inst: const ComponentInstance&, slot: i64, index: i64) -> wtype::Value, bool {
    let id = native_struct_type(inst,slot);
    if id < 0 || id >= inst.native_structs.len { return wtype::Value {},false; }
    let ty = inst.native_structs[id];
    if index < 0 || index >= ty.count { return wtype::Value {},false; }
    let field = inst.native_fields[ty.first+index];
    var data: u8[16] = [0;16];
    if !wwasi::heap_copy(data[..field.width],inst.native_pins[slot]+(field.offset as u64),0) {
        return wtype::Value {},false;
    }
    let lo = binary::u64le(data,0);
    if field.kind == wtype::ValKind.V128 { return wtype::val_v128(lo,binary::u64le(data,8)),true; }
    return wwasi::native_value(field.kind,lo),true;
}

// A parked caller owns the current allocation cursor. Publish only a
// complete object and keep its root live until the host callback returns.
fn with_native_struct<Use>(inst: ComponentInstance&, id: i64, fields: const wtype::Value[:]) -> wtype::Error {
    let index = inst.native_active;
    if index < 0 || index >= inst.native_busy.len || !inst.native_busy[index] {
        return wtype::err_new(wtype::ErrorKind.Host,"no active native caller");
    }
    if id < 0 || id >= inst.native_structs.len || id >= inst.gc_layouts.len ||
        inst.native_structs[id].first < 0 || inst.gc_layouts[id].size < 8 {
        return wtype::err_new(wtype::ErrorKind.Host,"expected a native numeric struct");
    }
    let ty = inst.native_structs[id];
    if fields.len != ty.count { return wtype::err_new(wtype::ErrorKind.Host,"wrong native struct arity"); }
    let size = inst.gc_layouts[id].size;
    var data: u8[>..] = [];
    data.resize(size,0);
    wwasi::put32(data,0,(id as u32)<<3);
    for v,i in fields {
        let field = inst.native_fields[ty.first+i];
        if v.kind != field.kind { return wtype::err_new(wtype::ErrorKind.Host,"wrong native struct field type"); }
        for j in field.width as i64 {
            let val = if j >= 8 { v.hi } else { v.lo };
            data[field.offset+j] = (val>>(8*(j%8))) as! u8;
        }
    }
    let at = inst.native_offsets[index];
    var ptr = binary::u64le(inst.native_frames,at);
    var limit = binary::u64le(inst.native_frames,at+8);
    if ptr+(size as u64) > limit {
        let err = collect_native_caller(inst,wwasi::NativePoll {},size as u64);
        limit = binary::u64le(inst.native_frames,at+8);
        if !wtype::err_is_ok(err) { return err; }
        ptr = binary::u64le(inst.native_frames,at);
    }
    if ptr+(size as u64) > limit || !wwasi::heap_copy(data,ptr,1) {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit,"native struct allocation failed");
    }
    wwasi::put64(inst.native_frames,at,ptr+(size as u64));
    let slot = inst.native_pins.len;
    inst.native_pins.push(ptr);
    let err = Use(slot);
    inst.native_pins.resize(slot,0);
    return err;
}
