namespace wcapi;

import std;
import wasi.pool;
import types.types;
import types.features;
import types.error;
import runtime.engine;
import runtime.canonical;
import aot.store_layout;
import aot.serialized;
import wasi.store_target;
import decode.module;
import runtime.store;
import aot.store_metadata;
import aot.store_elf;
import wasi.store_machine;
import c_api.native;
import c_api.fibers;
import wasi.store_cont;
import wasi.store_collect;
import c_api.errors;
import c_api.handles;
import c_api.layout;
import c_api.modules;
import c_api.linker;

// The C handle is a pair (Store generation, instance slot). A slot is kept
// until Store deletion even if the C wrapper is released earlier.
let PRIOR: u64 = 0;
let MODULE: u64 = 8;
let MEMORY: u64 = 16;
let FRAME: u64 = 24;
let CANON_COUNT: u64 = 32;
let BINDINGS: u64 = 40;
let EXTRA_MEMORIES: u64 = 48;
let MEM_SHIFT: u64 = 56;
let FIBERS: u64 = 64;
let HAS_RESOURCES: u64 = 72;
let MANAGED_HEAP: u64 = 80;
let SLOT_KEY: u64 = 88;
let SLOT_SIZE: u64 = 96;
let MEM_BYTES: u64 = 360;
let MEM_MAX: u64 = 368;

// The lazy Store reservation survives a subsequent failed link.
fn acquire_instance(s: u64) -> u64 {
    let pool = engine_pool(load(s+STORE_ENGINE));
    if pool.limit == 0 { return 0; }
    if load(s+HAS_POOL_SLOT) == 0 {
        let e = reserve_slots(pool,wwasi::SlotRequest { stores: 1,.. });
        if e != 0 { return e; }
        save(s+HAS_POOL_SLOT,1);
    }
    return reserve_slots(pool,wwasi::SlotRequest { instances: 1,.. });
}

fn release_instance(eng: u64) {
    let _ = wwasi::return_slots(engine_pool(eng),wwasi::SlotRequest { instances: 1,.. });
}

fn module_resources(mod: u64) -> wwasi::SlotRequest {
    return wwasi::SlotRequest { memories: load(mod+MOD_MEMORIES) as i64, tables: load(mod+MOD_TABLES) as i64,.. };
}

fn acquire_memory(eng: u64) -> i64 {
    let node = load(eng+WARM_MEMORY);
    if node == 0 { return reserve(0,RESERVATION,0,0x22,-1,0); }
    let base = load(node+8);
    save(eng+WARM_MEMORY,load(node));
    save(eng+WARM_COUNT,load(eng+WARM_COUNT)-1);
    release(node);
    return base as i64;
}

// Return only anonymous linear memory to the Engine. Preserve at most
// four resident 64 KiB pages after zeroing them. Discard all other pages
// and revoke access before a new instance sets its own minimum size.
fn recycle_memory(eng: u64, base: u64, size: u64) -> bool {
    let count = load(eng+WARM_COUNT);
    if count >= 100 || count >= load(eng+POOL_LIMIT) { return false; }
    let keep: u64 = if size < 262144 { size & ~4095 } else { 262144 };
    let zero: u8[4096] = [0;4096];
    for i in keep/4096 { copy_out(base+4096*i,zero); }
    // Windows decommits the whole reservation in the protection call.
    if wwasi::STORE_TARGET != waot::StoreTarget.WindowsX64 &&
        advise(base+keep,RESERVATION-keep,4) != 0 { return false; }
    if protect(base,RESERVATION,0) != 0 { return false; }
    let node = alloc(16);
    if node == 0 { return false; }
    save(node,load(eng+WARM_MEMORY));
    save(node+8,base);
    save(eng+WARM_MEMORY,node);
    save(eng+WARM_COUNT,count+1);
    return true;
}

fn drop_slot(slot: u64, eng: u64, s: u64) {
    drop_fibers(load(slot+FIBERS),eng);
    let heap = load(slot+MANAGED_HEAP);
    if heap != 0 { let _ = unmap(heap,wwasi::GC_RESERVE as u64); }
    let extra = load(slot+EXTRA_MEMORIES);
    if extra != 0 {
        for i in 1..load(extra) {
            let desc = load(extra+8+8*i);
            if desc != 0 { let _ = unmap(load(desc),RESERVATION); }
        }
        release(extra);
    }
    let mem = load(slot+MEMORY);
    if mem != 0 && unmap(mem,RESERVATION) != 0 && load(slot+SLOT_KEY) != 0 {
        // Never reissue a key while a mapping could still use it.
        save(s+WORKER_KEY,16);
    }
    drop_bindings(load(slot+BINDINGS));
    let frame = load(slot+FRAME);
    if frame != 0 {
        var head = load(frame+464);
        while head != 0 {
            let next = load(head);
            let _ = unmap(head,65536);
            head = next;
        }
        release(frame);
    }
    if load(slot+HAS_RESOURCES) != 0 {
        let _ = wwasi::return_slots(engine_pool(eng),module_resources(load(slot+MODULE)));
    }
    wtime_module_delete(load(slot+MODULE));
    release(slot);
}

export fn wtime_store_delete(s: u64) {
    if s == 0 { return; }
    let eng = load(s+STORE_ENGINE);
    var slot = load(s+INSTANCES);
    while slot != 0 {
        let prev = load(slot+PRIOR);
        let mem = load(slot+MEMORY);
        if mem != 0 && load(eng+POOL) != 0 && recycle_memory(eng,mem,load(load(slot+FRAME)+MEM_BYTES)) {
            save(slot+MEMORY,0);
        }
        release_instance(eng);
        drop_slot(slot,eng,s);
        slot = prev;
    }
    if load(s+HAS_POOL_SLOT) != 0 {
        let _ = wwasi::return_slots(engine_pool(eng),wwasi::SlotRequest { stores: 1,.. });
    }
    let key = load(s+WORKER_KEY);
    if key > 0 && key <= 15 {
        let bits = (3 as u64) << (2*key);
        worker_set_mask((worker_mask() & ~bits) | (load(s+WORKER_PREVIOUS) & bits));
        let _ = worker_free(key);
    }
    wtime_engine_delete(eng);
    release(s);
}

export fn wtime_instance_delete(instance: u64) {
    release(instance);
}

// The library runs one native call at a time. Ticks are independent
// and take only the per-engine gate, including while a guest loops.
fn arm_epoch(eng: u64, s: u64) -> bool {
    gate(eng);
    let active = load(s+HAS_DEADLINE);
    let target = load(s+DEADLINE);
    let expired = active != 0 && load(eng+TICKS) >= target;
    save(eng+TARGET,target);
    save(eng+ARMED,active);
    save(eng+INTERRUPT,if expired { 0x7fff0002 } else { 0 });
    save(eng+EPOCH_GATE,0);
    return expired;
}

fn grow(frame: u64, slot: u64) -> u64 {
    let desc = load(frame+264);
    let no: u64 = 0xffffffffffffffff;
    var shift = load(slot+MEM_SHIFT);
    if desc != frame+(wwasi::MEM_DESC as u64) {
        let extra = load(slot+EXTRA_MEMORIES);
        if extra == 0 { return no; }
        var found = false;
        for i in 1..load(extra) {
            if load(extra+8+8*i) == desc { shift = load(desc+32); found = true; break; }
        }
        if !found { return no; }
    }
    let delta = load(frame+272);
    let mem = load(desc);
    let pages = load(desc+8)>>shift;
    let max = load(desc+16);
    let cap = (4294967296 as u64)>>shift;
    if mem == 0 || pages > max || pages > cap || delta > cap-pages || delta > max-pages { return no; }
    let size = (pages+delta)<<shift;
    if delta > 0 && commit_memory(mem,size,load(slot+SLOT_KEY)) != 0 { return no; }
    save(desc+8,size);
    return pages;
}

// A C instance owns its frame outside Goose memory. Recreate the tracing
// directory only on a slow allocation, and mirror the context and stack.
// The heap itself stays in a separate mapping and is compacted in place.
fn collect_guest(slot: u64, f: u64, fs: wwasi::FiberStore&) -> u64 {
    let mod = load(slot+MODULE);
    var m = wdec::Module {};
    var meta = waot::StoreMeta {};
    var code = waot::StoreCode {};
    var raw: u8[>..] = [];
    raw.resize(load(mod+RAW_SIZE) as i64,0);
    copy_in(load(mod+IMAGE)+load(mod+RAW_START),raw);
    if !descriptor(mod,raw,m,meta,code) || !meta.gc { return 12; }
    let bounds = wwasi::native_bounds(m,meta);
    var layouts: wwasi::HeapLayout[>..] = [];
    var tags: wwasi::HeapLayout[>..] = [];
    var fields: u32[>..] = [];
    var roots: wwasi::RootRange[>..] = [];
    var images: wwasi::TraceImage[>..] = [];
    var maps: u8[>..] = [];
    var pins: u64[>..] = [];
    var trace = wwasi::NativeTrace { layouts,tags,fields,roots,images,maps,pins,null,null };
    wwasi::trace_register(trace,m,meta,code,meta.canon,0,bounds.tables,bounds.elements);
    let prefix = bounds.elements+(meta.elem_bytes as i64);
    var mirror: u8[>..] = [];
    mirror.resize(bounds.size,0);
    copy_in(f,mirror[..prefix]);
    copy_in(f+(bounds.tail as u64),mirror[bounds.tail..]);
    let status = wwasi::collect_native(trace,mirror,0,fs);
    if status == 0 {
        copy_out(f,mirror[..prefix]);
        copy_out(f+(bounds.tail as u64),mirror[bounds.tail..]);
    }
    return status;
}

// Restore the host mask on every exit, including a callback, grow,
// suspension or trap. Re-enter with only key zero and this Store enabled.
fn worker_enter(slot: u64, f: u64, resume: u64) -> i64 {
    let key = load(slot+SLOT_KEY);
    if key == 0 { return enter(f,resume); }
    let previous = worker_mask();
    worker_set_mask(0xfffffffc & ~((3 as u64) << (2*key)));
    let status = enter(f,resume);
    worker_set_mask(previous);
    return status;
}

fn enter_guest(slot: u64, f: u64, resume: u64, host_error: u64&) -> i64 {
    var status = worker_enter(slot,f,resume);
    while status == -2 || status == -1 {
        if status == -2 { save(f+336,grow(f,slot)); }
        else {
            host_error = call_host(f,load(slot+BINDINGS));
            save(f+336,if host_error != 0 { 0x7fff0001 } else { 0 });
        }
        status = worker_enter(slot,f,1);
    }
    return status;
}

// Load the persisted scheduler once, on the first suspension or GC.
// Subsequent collections must see the live stacks and bindings.
fn resume_fibers(slot: u64, f: u64, host_error: u64&, initial: i64, eng: u64) -> i64 {
    fn drive(fs: wwasi::FiberStore&) -> i64 {
        var root: i64 = -1;
        var current: i64 = -1;
        var header: u8[>..] = [];
        header.resize(wwasi::CTX+152,0);
        var status = initial;
        while status == -3 || status == -4 || current != root {
            var resume: i64 = 1;
            if status == -4 {
                save(f+336,collect_guest(slot,f,fs));
            } else {
                if load(slot+FIBERS) == 0 { return 1; }
                copy_in(f,header);
                // Host callbacks may run other Stores sharing this Engine.
                read_stack_pool(eng,fs.pool);
                resume = wwasi::fiber_transition(fs,header,0,header.len,root,current,status);
                write_stack_pool(eng,fs.pool);
                copy_out(f,header);
            }
            status = enter_guest(slot,f,resume as u64,host_error);
        }
        if root >= 0 { fs.stacks[root] = wwasi::Fiber {}; }
        return status;
    }
    return with_fibers(slot+FIBERS,eng,drive);
}

fn invoke(s: u64, slot: u64, entry: u64, func: u64, args: u64, results: u64, debit: bool) -> u64 {
    let eng = load(s+STORE_ENGINE);
    let f = load(slot+FRAME);
    save(f+296,entry);
    save(f+312,func);
    save(f+320,args);
    save(f+328,results);
    let fuel = load(eng+FUEL) != 0;
    var excess: u64 = 0;
    if fuel {
        var balance = load(s+BALANCE);
        if balance == 0 { return error("out of fuel"); }
        if debit { balance -= 1; }
        if balance > 0x7fffffffffffffff {
            excess = balance-0x7fffffffffffffff;
            balance -= excess;
        }
        save(f+232,balance);
    }
    if arm_epoch(eng,s) { return error("execution interrupted"); }
    if func >= 0x8000000000000000 {
        return call_binding(load(slot+BINDINGS),func&0x7fffffffffffffff,args,results);
    }
    var host_error: u64 = 0;
    var status = enter_guest(slot,f,0,host_error);
    if status == -3 || status == -4 { status = resume_fibers(slot,f,host_error,status,eng); }
    if fuel {
        let left = load(f+232);
        save(s+BALANCE,if status == 0x7fff0004 || left > 0x7fffffffffffffff { 0 } else { excess+left });
    }
    if host_error != 0 { return host_error; }
    if status == (wwasi::FIBER_LIMIT as i64) {
        return error(str("maximum concurrent stacks limit of ",load(eng+POOL_LIMIT)," reached"));
    }
    if status == 255 {
        var message: u8[>..] = [];
        wwasi::append_native_exception(message,load(f+128));
        save(f+128,0);
        return error(message);
    }
    if status != 0 { return error(wwasi::native_trap(status)); }
    return 0;
}

// Both instances belong to one Store, which owns the records and cells
// until teardown. Resolve against the provider's actual exported types,
// never the local type numbers or erased machine signatures.
fn link_provider(m: const wdec::Module&, provider: u64, group: const u8[:], refs: u64[>..]&) -> u64 {
    if !waot::store_declarations_only(m) && !waot::store_global_imports_only(m) { return error("unsupported direct Store links"); }
    let slot = load(provider+8);
    let mod = load(slot+MODULE);
    var source = wdec::Module {};
    var meta = waot::StoreMeta {};
    var code = waot::StoreCode {};
    var raw: u8[>..] = [];
    raw.resize(load(mod+RAW_SIZE) as i64,0);
    copy_in(load(mod+IMAGE)+load(mod+RAW_START),raw);
    if !descriptor(mod,raw,source,meta,code) { return error("invalid native Store provider"); }
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let init = wrt::engine_init(eng,wtype::config_all_phase3());
    if !wtype::err_is_ok(init) { return error("invalid native Store config"); }
    let from = wrt::intern_module_types(eng,source);
    if !wtype::err_is_ok(from) { return error("invalid native Store provider types"); }
    let to = wrt::intern_module_types(eng,m);
    if !wtype::err_is_ok(to) { return error("invalid native Store types"); }
    let ctx = load(slot+FRAME)+(wwasi::CTX as u64);
    let table = load(ctx+160);
    for imp in m.imports {
        if wdec::mod_slice(m,imp.module_span) != group { return error("unknown import group"); }
        let name = wdec::mod_slice(m,imp.name_span);
        var found = false;
        for ex in source.exports {
            if wdec::mod_slice(source,ex.name) != name { continue; }
            if imp.kind == wdec::ImportKindTag.Global {
                if ex.kind != wtype::ExternalKind.Global { return error("incompatible import type"); }
                let ty,valid = wdec::mod_global_type(source,ex.index);
                if !valid || ty.mutable != imp.global_type.mutable || ty.value.kind != imp.global_type.value.kind {
                    return error("incompatible import type");
                }
                let off = meta.global_offsets[ex.index] as u64;
                let width: u64 = if ex.index >= source.imported_globals && ty.value.kind == wtype::ValKind.V128 { 16 } else { 8 };
                if off < 240 || off+width > meta.ctx_bytes { return error("invalid native Store global"); }
                // Follow re-exports to the original cell so writes stay visible.
                refs.push(if ex.index < source.imported_globals { load(ctx+off) } else { ctx+off });
                found = true;
                break;
            }
            if ex.kind != wtype::ExternalKind.Func { return error("incompatible import type"); }
            let actual = wrt::CanonicalTypeId { eng.engine_id,eng.canonical_ids[meta.func_types[ex.index]] };
            let wanted = wrt::CanonicalTypeId { eng.engine_id,eng.canonical_ids[source.subtypes.len+imp.type_idx] };
            let ok,err = wrt::canonical_subtype(eng,actual,wanted,false,waot::MAX_SUBTYPE_DEPTH);
            if !wtype::err_is_ok(err) || !ok { return error("incompatible import type"); }
            refs.push(load(table+8*(ex.index as u64)));
            found = true;
            break;
        }
        if !found { return error("unknown import"); }
    }
    return 0;
}

// Keep memory zero in the fixed frame. The ABI 5 descriptor array
// aliases it at index zero and owns each additional private mapping.
fn extra_memories(slot: u64, frame: u64, m: const wdec::Module&, meta: const waot::StoreMeta&) -> u64 {
    let count = m.memories.len as u64;
    // Keep the host page shift after each 32-byte ABI descriptor.
    let extra = alloc(8+8*count+40*(count-1));
    if extra == 0 { return error("failed to allocate memory descriptors"); }
    save(slot+EXTRA_MEMORIES,extra);
    save(extra,count);
    let table = extra+8;
    save(table,frame+(wwasi::MEM_DESC as u64));
    save(frame+(wwasi::CTX as u64)+168,table);
    for i in 1..count {
        let mt = m.memories[i];
        let pages = mt.limits.min;
        if pages > ((4294967296 as u64)>>mt.page_size_log2) || pages > meta.memory_max[i] {
            return error("unsupported native memory layout");
        }
        let base = reserve(0,RESERVATION,0,0x22,-1,0);
        if base <= 0 { return error("failed to reserve linear memory"); }
        let desc = table+8*count+40*(i-1);
        save(table+8*i,desc);
        save(desc,base as u64);
        save(desc+32,mt.page_size_log2 as u64);
        let size = pages<<mt.page_size_log2;
        if size > 0 && protect(base as u64,size,3) != 0 { return error("failed to allocate linear memory"); }
        save(desc+8,size);
        save(desc+16,meta.memory_max[i]);
        save(desc+24,(mt.shared as u64)|(((mt.index_type == wtype::IndexType.I64) as u64)<<1));
    }
    return 0;
}

fn initialize_slot(s: u64, mod: u64, slot: u64, linker: u64, published: bool&,
    provider: u64, group: const u8[:]) -> u64 {
    var m = wdec::Module {};
    var meta = waot::StoreMeta {};
    var code = waot::StoreCode {};
    var raw: u8[>..] = [];
    // map_module already checked the full ELF. store_descriptor reads
    // only its read-only segment and bounds-checks addresses against RX.
    let elf = waot::StoreElf { ro_end: load(mod+MOD_RO) as i64,
        rx: load(mod+MOD_RX) as i64, end: load(mod+MOD_END) as i64, .. };
    raw.resize(elf.ro_end,0);
    copy_in(load(mod+CODE),raw);
    var desc: u8[96] = [0;96];
    copy_in(mod+DESCRIPTOR,desc);
    if !waot::store_descriptor(raw,elf,load(mod+CODE),desc,m,meta,code) {
        return error("invalid native Store descriptor");
    }
    if m.imports.len > 0 && linker == 0 && provider == 0 { return error(str("import count mismatch: expected ",m.imports.len,", got 0")); }
    if m.imported_funcs+m.imported_globals != m.imports.len || !wwasi::native_tables_supported(m,meta,provider != 0,false,linker != 0) || m.memories.len > 65 || meta.ctx_bytes > 67108864 ||
        (meta.continuations && provider != 0) {
        return error("unsupported native Store features");
    }
    let key = load(s+WORKER_KEY);
    if key != 0 {
        if m.memories.len != 1 || m.memories[0].shared || m.memories[0].page_size_log2 != 16 {
            return error("keyed worker requires one private memory with standard pages");
        }
        if m.memories[0].limits.min > (load(s+WORKER_BYTES)>>16) {
            return error("initial memory exceeds worker memory limit");
        }
        save(slot+SLOT_KEY,key);
    }
    save(slot+CANON_COUNT,meta.canon_count);
    var state = wrt::Store {};
    // The general C Store follows the ABI 5 semi-space limit. The
    // worker constructor retains its existing allocation budget.
    if key == 0 { state.limits.max_gc_bytes = wwasi::GC_HEAP_BYTES; }
    var refs: u64[>..] = [];
    if provider != 0 {
        let invalid = link_provider(m,provider,group,refs);
        if invalid != 0 { return invalid; }
    } else if m.imports.len > 0 {
        let bindings = alloc(8+8*(m.imports.len as u64));
        if bindings == 0 { return error("failed to allocate callback table"); }
        save(slot+BINDINGS,bindings);
        let invalid = resolve_imports(linker,m,state,bindings);
        if invalid != 0 { return invalid; }
    }
    // Imports are already owned by their providers. Reserve definitions
    // after resolving imports and release them on any pre-publication error.
    let eng = load(s+STORE_ENGINE);
    if load(eng+POOL) != 0 {
        let e = reserve_slots(engine_pool(eng),module_resources(mod));
        if e != 0 { return e; }
        save(slot+HAS_RESOURCES,1);
    }
    var memory: i64 = 0;
    if m.memories.len > 0 {
        let mt = m.memories[0];
        let pages = mt.limits.min;
        if pages > ((4294967296 as u64)>>mt.page_size_log2) || pages > meta.memory_max[0] {
            return error("unsupported native memory layout");
        }
        memory = acquire_memory(load(s+STORE_ENGINE));
        if memory <= 0 { return error("failed to reserve linear memory"); }
        save(slot+MEMORY,memory as u64);
        save(slot+MEM_SHIFT,mt.page_size_log2 as u64);
        let size = pages<<mt.page_size_log2;
        if size > 0 && commit_memory(memory as u64,size,key) != 0 { return error("failed to allocate linear memory"); }
        state.mems.push(wrt::MemInst { ty: mt,cur_pages: pages,byte_len: size,.. });
    }
    let bounds = wwasi::native_bounds(m,meta);
    let frame = alloc(bounds.size as u64);
    if frame == 0 { return error("failed to allocate native Store frame"); }
    save(slot+FRAME,frame);
    var layout: u8[>..] = [];
    layout.resize(bounds.floor,0);
    var msg: u8[>..] = [];
    var heap: i64 = 0;
    if meta.gc {
        heap = reserve(0,wwasi::GC_RESERVE as u64,3,0x4022,-1,0);
        if heap <= 0 { return error("failed to reserve native managed heap"); }
        save(slot+MANAGED_HEAP,heap as u64);
    }
    if !wwasi::native_layout(m,meta,code,state,memory,layout,msg,frame as i64,refs,false,0,heap) { return error(msg); }
    copy_out(frame,layout[..bounds.floor]);
    if key != 0 {
        let pages = load(s+WORKER_BYTES)>>16;
        if pages < load(frame+MEM_MAX) { save(frame+MEM_MAX,pages); }
    }
    if meta.continuations && !init_fibers(slot+FIBERS,m,meta,code,frame+(wwasi::CTX as u64)) {
        return error("failed to initialize continuation storage");
    }
    if m.memories.len > 1 {
        let failed = extra_memories(slot,frame,m,meta);
        if failed != 0 { return failed; }
    }
    save(frame+(wwasi::CTX as u64)+216,eng+INTERRUPT);
    // The guest can publish effects in its start function. A trap from
    // this point retains the slot, its bindings and its allocation.
    save(slot+PRIOR,load(s+INSTANCES));
    save(s+INSTANCES,slot);
    published = true;
    return invoke(s,slot,code.init,0,0,0,!m.has_start);
}

export fn wtime_instance_new(s: u64, mod: u64, err: u64) -> u64 {
    return instantiate(s,mod,err,0);
}

export fn wtime_linker_instantiate(linker: u64, s: u64, mod: u64, err: u64) -> u64 {
    if linker == 0 { return fail(err,"null wtime_linker_t handle"); }
    return instantiate(s,mod,err,linker);
}

fn instantiate(s: u64, mod: u64, err: u64, linker: u64, provider: u64 = 0, group: const u8[:] = "") -> u64 {
    if err != 0 { save(err,0); }
    if s == 0 { return fail(err,"null wtime_store_t handle"); }
    if mod == 0 { return fail(err,"null wtime_module_t handle"); }
    if load(s+STORE_ENGINE) != load(mod+MOD_ENGINE) { return fail(err,"module and store belong to different engines"); }
    if linker != 0 && load(linker+LINK_ENGINE) != load(s+STORE_ENGINE) {
        return fail(err,"linker and store belong to different engines");
    }
    if provider != 0 && (linker != 0 || load(provider) != load(s+STORE_ID)) {
        return fail(err,"invalid native Store provider");
    }
    if !worker_ready(s) { return fail(err,"worker protection key unavailable"); }
    if load(s+WORKER_KEY) != 0 && load(s+INSTANCES) != 0 {
        return fail(err,"keyed worker already has an instance");
    }
    let admission = acquire_instance(s);
    if admission != 0 { return propagate(err,admission); }
    let slot = alloc(SLOT_SIZE);
    let handle = alloc(16);
    if slot == 0 || handle == 0 {
        release_instance(load(s+STORE_ENGINE));
        release(slot);
        release(handle);
        return fail(err,"failed to allocate instance");
    }
    retain_module(mod);
    save(slot+MODULE,mod);
    var published = false;
    let e = initialize_slot(s,mod,slot,linker,published,provider,group);
    if e != 0 {
        if !published {
            release_instance(load(s+STORE_ENGINE));
            drop_slot(slot,load(s+STORE_ENGINE),s);
        }
        release(handle);
        return propagate(err,e);
    }
    save(handle,load(s+STORE_ID));
    save(handle+8,slot);
    return handle;
}

fn check_instance(s: u64, instance: u64) -> u64 {
    if s == 0 { return error("null wtime_store_t handle"); }
    if instance == 0 { return error("null wtime_instance_t handle"); }
    let owner = load(instance);
    let current = load(s+STORE_ID);
    if owner != current {
        // Match the error returned by Rust's catch_unwind boundary.
        return error(str("internal wtime panic: assertion \x60left == right\x60 failed: Instance belongs to another Store\n  left: ",
            current,"\n right: ",owner));
    }
    if !worker_ready(s) { return error("worker protection key unavailable"); }
    return 0;
}

fn transfer(s: u64, instance: u64, ptr: u64, offset: u64, buf: u64, n: u64, write: bool) -> u64 {
    let invalid = check_instance(s,instance);
    if invalid != 0 { return invalid; }
    if n > 0x7fffffffffffffff {
        let field = if write { "in_buf" } else { "out_buf" };
        return error(str("length ",n," passed for '",field,"' exceeds maximum supported count (9223372036854775807)"));
    }
    if n != 0 && buf == 0 {
        if write { return error(str("null buffer passed for 'in_buf' with len=",n)); }
        return error(str("null out_buf pointer passed with len=",n));
    }
    var name: u8[>..] = [];
    if ptr == 0 { name.append("memory"); }
    else {
        let e = read_string(ptr,"memory_name",name);
        if e != 0 { return e; }
    }
    let slot = load(instance+8);
    let ex = lookup_export(load(slot+MODULE),name,false);
    if ex == 0 { return error(str("exported memory '",name,"' not found")); }
    if write && n == 0 { return 0; }
    let table = load(load(slot+FRAME)+(wwasi::CTX as u64)+168);
    let desc = load(table+8*load(ex+24));
    let size = load(desc+8);
    if offset > size || n > size-offset { return error("out of bounds memory access"); }
    if n == 0 { return 0; }
    let p = load(desc)+offset;
    if write { native_copy(p,buf,n); }
    else { native_copy(buf,p,n); }
    return 0;
}

export fn wtime_instance_memory_read(s: u64, instance: u64, ptr: u64, offset: u64, buf: u64, n: u64) -> u64 {
    return transfer(s,instance,ptr,offset,buf,n,false);
}

export fn wtime_instance_memory_write(s: u64, instance: u64, ptr: u64, offset: u64, buf: u64, n: u64) -> u64 {
    return transfer(s,instance,ptr,offset,buf,n,true);
}

export fn wtime_instance_call_i32_i32_to_i32(s: u64, instance: u64, ptr: u64,
    a: u32, b: u32, out: u64) -> u64 {
    let invalid = check_instance(s,instance);
    if invalid != 0 { return invalid; }
    if out == 0 { return error("null result_out pointer"); }
    var name: u8[>..] = [];
    let e = read_string(ptr,"export_name",name);
    if e != 0 { return e; }
    let slot = load(instance+8);
    let ex = lookup_export(load(slot+MODULE),name,true);
    if ex == 0 { return error(str("failed to find function export \x60",name,"\x60")); }
    if load(ex+32) != 2 || load(ex+40) != 1 { return error("typed function arity mismatch"); }
    var sig: u8[3] = [0;3];
    copy_in(ex+48+(name.len as u64),sig);
    if sig[0] != 0 || sig[1] != 0 || sig[2] != 0 { return error("typed function value type mismatch"); }
    var words: u8[24] = [0;24];
    wwasi::put64(words,0,a);
    wwasi::put64(words,8,b);
    let base = address(words);
    let trap = invoke(s,slot,load(ex+16),load(ex+24),base,base+16,false);
    if trap == 0 { save32(out,load(base+16) as! u32); }
    return trap;
}

fn check_val_len(n: u64, name: const u8[:]) -> u64 {
    if n > 0x7fffffffffffffff/16 {
        return error(str("length ",n," passed for '",name,"' exceeds maximum supported count (576460752303423487)"));
    }
    // Check both the public value array and the reference host's
    // expanded 32-byte value representation before inspecting pointers.
    if n > 0x7fffffffffffffff/32 {
        return error(str("length ",n," passed for '",name,"' exceeds maximum supported count (288230376151711743)"));
    }
    return 0;
}

export fn wtime_instance_call(s: u64, instance: u64, ptr: u64, params: u64, np: u64, results: u64, nr: u64) -> u64 {
    let invalid = check_instance(s,instance);
    if invalid != 0 { return invalid; }
    let ep = check_val_len(np,"params");
    if ep != 0 { return ep; }
    let er = check_val_len(nr,"results");
    if er != 0 { return er; }
    if np != 0 && params == 0 { return error(str("null params pointer passed with num_params=",np)); }
    if nr != 0 && results == 0 { return error(str("null results pointer passed with num_results=",nr)); }
    var name: u8[>..] = [];
    let e = read_string(ptr,"export_name",name);
    if e != 0 { return e; }
    let slot = load(instance+8);
    let ex = lookup_export(load(slot+MODULE),name,true);
    if ex == 0 { return error(str("export function '",name,"' not found")); }
    if np != load(ex+32) {
        return error(str("export function '",name,"' expects ",load(ex+32)," parameter(s), got ",np));
    }
    if nr != load(ex+40) {
        return error(str("export function '",name,"' returns ",load(ex+40)," result(s), got ",nr));
    }
    var sig: u8[>..] = [];
    sig.resize((np+nr) as i64,0);
    copy_in(ex+48+(name.len as u64),sig);
    var words: u8[>..] = [];
    // A native call can trap before returning an unsupported C value.
    // Allocate the full ABI buffer even for results the C API rejects.
    var size = 8*(sig.len+1);
    for kind in sig[(np as i64)..] { if kind == 4 { size += 8; } }
    words.resize(size,0);
    for i in (np as i64) {
        let p = params+16*(i as u64);
        let tag = load(p)&255;
        if tag > 3 { return error(str("unsupported wtime_val_t kind ",tag)); }
        if tag != sig[i] { return error("host value does not match the Wasm type"); }
        let bits = load(p+8);
        wwasi::put64(words,8*i,if tag == 0 || tag == 2 { bits&0xffffffff } else { bits });
    }
    let base = address(words);
    let trap = invoke(s,slot,load(ex+16),load(ex+24),base,base+8*np,false);
    if trap != 0 { return trap; }
    for i in (nr as i64) {
        let dest = results+16*(i as u64);
        let kind = sig[(np as i64)+i];
        if kind > 3 { return error("unsupported non-scalar WebAssembly return value in C API"); }
        save(dest,kind);
        save(dest+8,load(base+8*(np+(i as u64))));
    }
    return 0;
}
