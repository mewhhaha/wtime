namespace wcomp;

import std;
import binary;
import types.error;
import types.types;
import runtime.store;
import runtime.canonical;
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
    inst.native_layouts.clear();
    for entry in inst.native_modules {
        let _ = wwasi::native_store_release(entry.base,entry.length);
    }
    inst.native_modules.clear();
    if inst.native_memory != 0 {
        let _ = wwasi::native_store_release(inst.native_memory,4328521728);
        inst.native_memory = 0;
    }
}

fn native_modules(inst: ComponentInstance&, bytes: const u8[:], images: const waot::ModuleImage[:],
    instances: i64) -> ComponentError {
    let mask = wwasi::native_store_cpu();
    if mask < 0 { return link_error("native Store requires Linux x64"); }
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
        inst.native_modules.push(NativeModule { start,base,image.length,elf });
        inst.native_data.append(desc);
        inst.native_data.append(raw);
        var m = wdec::Module {};
        var meta = waot::StoreMeta {};
        var code = waot::StoreCode {};
        if !waot::store_descriptor(raw,elf,base as u64,desc,m,meta,code) || meta.ctx_bytes > 67108864 ||
            !wwasi::native_tables_supported(m,meta) {
            return link_error("invalid native Store descriptor");
        }
        let size = wwasi::native_bounds(m,meta).size;
        if size > stride { stride = size; }
    }
    if stride > 0 && instances > 268435456/stride { return link_error("native Store frame limit exceeded"); }
    // Reserve all frames before publishing any pointers into their storage.
    inst.native_stride = stride;
    let size = instances*stride;
    let zeros: u8[4096] = [0;4096];
    for i in size/4096 { inst.native_frames.append(zeros); }
    inst.native_frames.append(zeros[..size%4096]);
    inst.native_busy.resize(instances,false);
    return ComponentError {};
}

fn native_component_memory(inst: ComponentInstance&, s: wrt::Store&, m: const wdec::Module&) -> ComponentError {
    if m.memories.len == 0 {
        for imp in m.imports {
            if imp.kind == wdec::ImportKindTag.Func || imp.kind == wdec::ImportKindTag.Table { continue; }
            if imp.kind != wdec::ImportKindTag.Memory { return link_error("unsupported native core import"); }
            let mem, found = wrt::store_lookup_link(s,wdec::mod_slice(m,imp.module_span),wdec::mod_slice(m,imp.name_span));
            if !found || mem.kind != wtype::ExternalKind.Memory || mem.addr != 0 || inst.native_memory == 0 {
                return link_error("missing native memory import");
            }
            let mt = imp.mem_type;
            let stored = s.mems[0];
            if mt.page_size_log2 != 16 || mt.shared || mt.index_type != stored.ty.index_type ||
                mt.limits.min > stored.cur_pages || (mt.limits.has_max &&
                (!stored.ty.limits.has_max || stored.ty.limits.max > mt.limits.max)) {
                return link_error("incompatible native memory import");
            }
        }
        return ComponentError {};
    }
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

// Local canonical slots are private to each image. Translate both the
// caller's map and the function records to the engine's type identities
// before publishing any pointers through active element segments.
fn native_table_links(eng: wrt::Engine&, s: const wrt::Store&, inst: ComponentInstance&,
    m: const wdec::Module&, meta: const waot::StoreMeta&, pos: i64, bounds: wwasi::FrameBounds) -> ComponentError {
    let f = inst.native_frames[pos..pos+inst.native_stride];
    var key: u8[>..] = [];
    for t in m.val_types {
        if t.kind == wtype::ValKind.Ref { return link_error("unsupported native table signature"); }
    }
    for t in m.subtypes {
        if t.has_super || t.has_descriptor || t.has_describes || t.comp_kind != wtype::CompositeKind.Func {
            return link_error("unsupported native table type");
        }
    }
    for g in m.type_groups {
        let first,err = wrt::intern_group(eng,m,0,g,key);
        if !wtype::err_is_ok(err) { return runtime_error(err); }
        for i in g.len { wwasi::put32(f,bounds.canon+4*meta.canon[g.start+i],first+(i as u32)); }
    }
    for ty,i in meta.func_types {
        wwasi::put32(f,bounds.funcs+24*i+16,binary::u32le(f,bounds.canon+4*meta.canon[ty]));
    }
    var next = bounds.tables;
    for imp in m.imports {
        if imp.kind != wdec::ImportKindTag.Table { continue; }
        let ext,ok = wrt::store_lookup_link(s,wdec::mod_slice(m,imp.module_span),wdec::mod_slice(m,imp.name_span));
        if !ok || ext.kind != wtype::ExternalKind.Table || ext.addr >= inst.native_tables.len {
            return link_error("missing native table import");
        }
        let table = inst.native_tables[ext.addr];
        let t = imp.table_type;
        if t.element.heap.kind != table.ty.element.heap.kind || !t.element.nullable || t.index_type != table.ty.index_type ||
            t.limits.min > table.ty.limits.min || (t.limits.has_max &&
            (!table.ty.limits.has_max || table.ty.limits.max > t.limits.max)) { return link_error("incompatible native table import"); }
        wwasi::put64(f,next,table.ptr);
        next += 8;
        inst.native_shared_tables = true;
    }
    return ComponentError {};
}

fn bind_native(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, id: i64, group: i64) -> ComponentError {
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
    if m.imported_funcs+m.imported_memories+m.imported_tables != m.imports.len || m.tags.len != 0 ||
        meta.gc || meta.exceptions || meta.threads || meta.continuations || meta.elem_bytes != 0 ||
        meta.memory_max.len > 1 || m.has_start || (s.epoch_deadline >= 0 && s.budget.interrupt_word == 0) {
        return link_error("unsupported native component features");
    }
    if m.memories.len == 1 && m.memories[0].limits.min > meta.memory_max[0] {
        return link_error("invalid native memory limits");
    }
    let allocated = native_component_memory(inst,s,m);
    if allocated.kind != ComponentErrorKind.None { return allocated; }
    let memory = if meta.memory_max.len > 0 { inst.native_memory } else { 0 };
    let index = inst.native_count;
    inst.native_count += 1;
    let pos = index*inst.native_stride;
    let f = inst.native_frames[pos..pos+inst.native_stride];
    var message: u8[>..] = [];
    if !wwasi::native_layout(m,meta,code,s,memory,f,message) { return link_error(message); }
    let bounds = wwasi::native_bounds(m,meta);
    inst.native_layouts.push(NativeFrame { binary::u64le(f,wwasi::CTX+144),bounds.floor,bounds.hosts,m.imported_funcs,memory != 0 });
    if m.tables.len+m.imported_tables > 0 {
        let linked = native_table_links(eng,s,inst,m,meta,pos,bounds);
        if linked.kind != ComponentErrorKind.None { return linked; }
    }
    if s.budget.interrupt_word != 0 { wwasi::put64(f,wwasi::CTX+216,s.budget.interrupt_word); }
    if s.budget.has_fuel {
        if s.budget.fuel == 0 { return component_error(ComponentErrorKind.Runtime,"out of fuel"); }
        s.budget.fuel -= 1;
    }
    // Native init owns data segment application. No source Wasm function
    // executes here, even when the component embeds the original bytes.
    let result = wwasi::native_call(inst.native_frames,pos,pos+inst.native_stride,s,memory,code.init,0,wrt::HOST_COMPONENT) { kind,addr =>
        wtype::err_new(wtype::ErrorKind.Host,"unexpected callback from initializer")
    };
    if result != 0 { return component_error(ComponentErrorKind.Runtime,wwasi::native_trap(result)); }
    if memory != 0 && wwasi::native_store_sync(s.fast_mem0,memory,0) != 0 { return link_error("native memory sync failed"); }
    for ex, i in m.exports {
        let name = wdec::mod_slice(m,ex.name);
        if ex.kind == wtype::ExternalKind.Memory {
            bind_member(inst.bindings,group,name,CORE_MEMORY,0);
        } else if ex.kind == wtype::ExternalKind.Table {
            let ty,ok = wdec::mod_table_type(m,ex.index);
            if !ok { return link_error("invalid native table export"); }
            let ptr = binary::u64le(f,bounds.tables+8*ex.index);
            bind_member(inst.bindings,group,name,CORE_TABLE,inst.native_tables.len);
            inst.native_tables.push(NativeTable { ptr,ty });
        } else if ex.kind == wtype::ExternalKind.Func && ex.index >= m.imported_funcs {
            let ty = m.subtypes[meta.func_types[ex.index]];
            let slot = meta.export_slots[i];
            let sig = meta.export_sigs[slot];
            if ty.len1 > 64 || ty.len2 > 64 || !wwasi::native_params(m,ty.start1,ty.len1,sig.params) ||
                !wwasi::native_params(m,ty.start2,ty.len2,sig.results) { return link_error("unsupported native export signature"); }
            let handle, err = wrt::store_create_host_func(eng,s,wrt::HOST_NATIVE,inst.native_funcs.len as u32,
                m.val_types[ty.start1..ty.start1+ty.len1],m.val_types[ty.start2..ty.start2+ty.len2]);
            if !wtype::err_is_ok(err) { return runtime_error(err); }
            let func = code.defs[ex.index-m.imported_funcs];
            if func < code.first { return link_error("invalid native code range"); }
            let saved = save_name(inst.bindings,name);
            inst.native_funcs.push(NativeExport { index,id+1,ex.index,func-code.first,saved,handle,code.exports[slot],func,memory });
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

// An indirect call can enter a different module without passing through
// the component dispatcher. Its host calls must park the currently running
// stack. Keep module globals local and rebind the shared invocation state
// on entry and after a nested call returns.
fn activate_native(inst: ComponentInstance&, index: i64) {
    inst.native_active = index;
    if index < 0 { return; }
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
    let memory = if inst.native_shared_tables { inst.native_memory } else { ex.memory };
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
            return wtype::err_new(wtype::ErrorKind.Host,"native memory sync failed");
        }
    }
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
    if inst.native_shared_tables { activate_native(inst,ex.index); }
    inst.native_busy[ex.index] = true;
    let result = wwasi::native_call(inst.native_frames,at,at+inst.native_stride,s,memory,ex.trampoline,ex.code,wrt::HOST_COMPONENT,H);
    let finished = inst.native_frames[at..at+inst.native_stride];
    let pc = binary::u64le(finished,344);
    if nested {
        for i in parked.len { finished[248+i] = parked[i]; }
    }
    inst.native_busy[ex.index] = nested;
    if inst.native_shared_tables { activate_native(inst,previous); }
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
