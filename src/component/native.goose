namespace wcomp;

import std;
import binary;
import types.error;
import types.types;
import runtime.store;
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
        if !waot::store_descriptor(raw,elf,base as u64,desc,m,meta,code) || meta.ctx_bytes > 67108864 {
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
            if imp.kind == wdec::ImportKindTag.Func { continue; }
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
    if m.imported_funcs+m.imported_memories != m.imports.len || m.tables.len != 0 || m.tags.len != 0 ||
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

fn native_export<H>(s: wrt::Store&, inst: ComponentInstance&, id: u32) -> wtype::Error {
    if id >= inst.native_funcs.len { return wtype::err_new(wtype::ErrorKind.Host,"foreign native export"); }
    let ex = inst.native_funcs[id];
    if inst.native_busy[ex.index] { return wtype::err_new(wtype::ErrorKind.Host,"cannot enter component instance"); }
    let at = ex.index*inst.native_stride;
    let f = inst.native_frames[at..at+inst.native_stride];
    let frame = binary::u64le(f,wwasi::CTX+144);
    let args = binary::u64le(f,wwasi::CTX+40)-65536;
    let offset = (args-frame) as i64;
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
    if ex.memory != 0 {
        wwasi::put64(f,wwasi::MEM_DESC+8,s.mems[0].byte_len);
        if wwasi::native_store_sync(s.fast_mem0,ex.memory,1) != 0 {
            return wtype::err_new(wtype::ErrorKind.Host,"native memory sync failed");
        }
    }
    inst.native_busy[ex.index] = true;
    let result = wwasi::native_call(inst.native_frames,at,at+inst.native_stride,s,ex.memory,ex.trampoline,ex.code,wrt::HOST_COMPONENT,H);
    let finished = inst.native_frames[at..at+inst.native_stride];
    inst.native_busy[ex.index] = false;
    if s.budget.has_fuel { s.budget.fuel = binary::u64le(finished,232); }
    if ex.memory != 0 && wwasi::native_store_sync(s.fast_mem0,ex.memory,0) != 0 {
        return wtype::err_new(wtype::ErrorKind.Host,"native memory sync failed");
    }
    if result == 0x7fff0002 && s.budget.interrupt_word != 0 {
        return wtype::err_new(wtype::ErrorKind.Host,wwasi::native_trap(result));
    }
    if result == 0x7fff0001 && inst.error.kind != ComponentErrorKind.None {
        attach_callback_trace(inst,ex,binary::u64le(finished,344));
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
        if s.host_val_types[func.host_results_start+i].kind == wtype::ValKind.I32 {
            s.stack.push(wtype::val_u32(bits as! u32));
        } else { s.stack.push(wtype::val_u64(bits)); }
    }
    return wtype::err_ok();
}
