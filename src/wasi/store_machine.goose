namespace wwasi;

import std;
import binary;
import types.types;
import types.error;
import decode.module;
import runtime.store;
import runtime.view_io;
import aot.serialized;
import aot.store_metadata;
import aot.store_layout;
import aot.store_elf;
import wasi.native;
import wasi.store_cont;
import wasi.store_collect;
import wasi.store_target;

fn store_mapping_length(size: i64, elf: waot::StoreElf) -> i64 {
    return if elf.text_gap == 0 { size } else { elf.end };
}

fn map_store_image(raw: const u8[:], elf: waot::StoreElf, desc: u8[:]) -> i64 {
    // The exported ARM64 file layout leaves virtual gaps between
    // segments. Only the read-only region and text are live at runtime.
    if elf.text_gap == 0 { return native_store_image(raw,desc,elf.rx,elf.end,elf.entry); }
    var mapped: u8[>..] = [];
    mapped.append(raw[..elf.ro_end]);
    mapped.resize(elf.rx,0);
    mapped.append(raw[elf.rx-elf.text_gap..elf.end-elf.text_gap]);
    // Serialized ARM64 text keeps its 4 KiB file alignment, even when
    // the kernel requires 16 KiB (Apple Silicon) or up to 64 KiB (Linux).
    // Extend the protection range into zero padding only. Keep the actual
    // text, descriptor offsets and entry point fixed for both producers.
    let page: i64 = if STORE_TARGET == waot::StoreTarget.MacA64 { 16384 } else { 65536 };
    let first = elf.rx & ~(page-1);
    if first < elf.ro_end { return -22; }
    return native_store_image(mapped,desc,first,elf.end,elf.entry);
}

// A command and an HTTP handler each run in a single-use process.
// Its deadline watcher shares one native interrupt word across all
// Store frames. A negative descriptor selects timer-only operation.
fn watch_native_store(fd: i64, timeout: i64) -> i64 {
    var watch: u8[>..] = [];
    binary::write_i64le(watch,fd);
    binary::write_i64le(watch,timeout);
    return native_request_worker(-1,watch);
}

// The frame is allocated once, before any address is published. The
// runner's memory64 mapping never moves. No Store callbacks can resize it.
// 0..248 StoreState, 248..344 stack switch, 344..352 failed callback PC,
// 352..384 StoreMemDesc,
// 384..392 memory descriptor pointer, 392..396 interrupt word,
// 400..432 zero memory descriptor for the synthetic host contexts,
// 432..440 wait queue pointer, 440..464 lock, head and tail,
// 464..488 exception slab head, next record and allocation limit,
// 488..504 continuation payload address and word count,
// 504..512 optional interrupt pointer for blocking atomic waits.
let MEM_DESC: i64 = 352;
let STORE_MIRROR_MAX: u64 = 268435456;

fn put32(frame: u8[:], at: i64, v: u32) {
    for k in 4 { frame[at+k] = (v >> (8*k)) as! u8; }
}

fn store_hex(out: u8[>..]&, value: u64) {
    var width: i64 = 1;
    var n = value;
    while n >= 16 { width += 1; n >>= 4; }
    wtype::append_hex_padded(out,value,width);
}

// ABI 5 status 255 carries the exception identity without a backtrace.
fn append_native_exception(out: u8[>..]&, ptr: u64) {
    out.append(native_trap(255));
    out.append(" (0x");
    store_hex(out,ptr);
    out.push(')');
}

fn native_params(m: const wdec::Module&, at: i64, n: i64, sig: wtype::Span, allow_funcs: bool = false) -> bool {
    if n != sig.end-sig.start { return false; }
    for i in n {
        let kind = m.val_types[at+i].kind;
        let code = m.bytes[sig.start+i];
        if kind == wtype::ValKind.I32 && code == 0 { continue; }
        if kind == wtype::ValKind.I64 && code == 1 { continue; }
        if kind == wtype::ValKind.F32 && code == 2 { continue; }
        if kind == wtype::ValKind.F64 && code == 3 { continue; }
        if kind == wtype::ValKind.V128 && code == 4 { continue; }
        if allow_funcs && code == 1 && kind == wtype::ValKind.Ref &&
            waot::store_function_ref(m,m.val_types[at+i].ref_type.heap) { continue; }
        return false;
    }
    return true;
}

// ABI 5 packs each vector into two consecutive words without padding.
fn native_value_bytes(types: const wtype::ValType[:]) -> i64 {
    var bytes = types.len*8;
    for ty in types { if ty.kind == wtype::ValKind.V128 { bytes += 8; } }
    return bytes;
}

fn write_native_value(dst: u8[:], at: i64, v: wtype::Value) -> i64 {
    put64(dst,at,v.lo);
    if v.kind != wtype::ValKind.V128 { return 8; }
    put64(dst,at+8,v.hi);
    return 16;
}

fn read_native_value(src: const u8[:], at: i64, kind: wtype::ValKind) -> wtype::Value {
    let lo = binary::u64le(src,at);
    if kind == wtype::ValKind.V128 { return wtype::val_v128(lo,binary::u64le(src,at+8)); }
    return native_value(kind,lo);
}

// Trampolines pass raw scalar bits. Keep the Wasm kind when returning
// to the canonical ABI or calling another native core instance.
fn native_value(kind: wtype::ValKind, bits: u64) -> wtype::Value {
    if kind == wtype::ValKind.I32 { return wtype::val_u32(bits as! u32); }
    if kind == wtype::ValKind.F32 { return wtype::val_f32_bits(bits as! u32); }
    if kind == wtype::ValKind.F64 { return wtype::val_f64_bits(bits); }
    return wtype::val_u64(bits);
}

fn native_host_slot(m: const wdec::Module&, meta: const waot::StoreMeta&, ty: wtype::SubTypeRec,
    s: const wrt::Store&, host: wrt::FuncInst) -> i64 {
    if !host.is_host || (host.host_kind != wrt::HOST_WASI && host.host_kind != wrt::HOST_COMPONENT &&
        host.host_kind != wrt::HOST_NATIVE && host.host_kind != wrt::HOST_GOOSE) ||
        ty.len1 != host.host_params_len || ty.len2 != host.host_results_len { return -1; }
    for i in ty.len1 {
        if m.val_types[ty.start1+i].kind != s.host_val_types[host.host_params_start+i].kind { return -1; }
    }
    for i in ty.len2 {
        if m.val_types[ty.start2+i].kind != s.host_val_types[host.host_results_start+i].kind { return -1; }
    }
    for sig, i in meta.host_sigs {
        if native_params(m,ty.start1,ty.len1,sig.params) && native_params(m,ty.start2,ty.len2,sig.results) { return i; }
    }
    return -1;
}

struct FrameBounds {
    canon: i64,
    refs: i64,
    funcs: i64,
    hosts: i64,
    memories: i64,
    tables: i64,
    tags: i64,
    elements: i64,
    tail: i64,
    floor: i64,
    size: i64,
}

// Keep each descriptor and its reserved slots at a stable address for
// the lifetime of the Store, including when another module imports it.
fn native_tables_supported(m: const wdec::Module&, meta: const waot::StoreMeta&, linked: bool = false, shared: bool = false, scalar_callbacks: bool = false) -> bool {
    if m.tables.len != meta.table_caps.len || m.tables.len+m.imported_tables > 100 { return false; }
    if meta.elem_bytes > 16777216 || (meta.elem_bytes != 0 && !meta.gc) { return false; }
    if !shared && m.imported_globals > 0 && (!linked || !waot::store_global_imports_only(m)) { return false; }
    if meta.gc {
        // WASI and C callbacks take scalars. Native component peers share
        // their heap, while separate C API instances do not.
        if !shared && !scalar_callbacks && m.imports.len > m.imported_globals && (!linked || !waot::store_declarations_only(m)) { return false; }
        for ty,i in m.subtypes {
            if waot::store_type_depth(m.subtypes,i) < 0 { return false; }
            if ty.comp_kind != wtype::CompositeKind.Func && ty.comp_kind != wtype::CompositeKind.Cont && !waot::store_object_type(ty.comp_kind) { return false; }
        }
        // Global reference slots must remain within the context so the
        // collector can update them after moving reachable objects.
        for i in m.globals.len {
            // Rust can fold constants and place private mutable globals
            // outside the exposed context layout.
            if meta.global_offsets[m.imported_globals+i] == 0xffffffff {
                for ex in m.exports {
                    if ex.kind == wtype::ExternalKind.Global && ex.index == m.imported_globals+i { return false; }
                }
                continue;
            }
            if (meta.global_offsets[m.imported_globals+i] as u64)+8 > meta.ctx_bytes { return false; }
        }
    }
    var total: u64 = 0;
    for t,i in m.tables {
        let kind = t.ty.element.heap.kind;
        let tag = waot::store_heap_tag(kind);
        if tag == 255 || (tag >= 3 && !meta.gc && !waot::store_function_ref(m,t.ty.element.heap) &&
            !waot::store_cont_ref(m,t.ty.element.heap)) { return false; }
        total += meta.table_caps[i];
        if total > 10000000 { return false; }
    }
    return true;
}

// Reserve virtual addresses separately from the native stack. Twice
// the maximum plus padding always fits one contiguous heap within an
// 8 GiB compressed-reference window, even across a window boundary.
let GC_INITIAL: i64 = 4194304;
let GC_RESERVE: i64 = 2*GC_HEAP_BYTES+4096;

fn native_gc_extra(m: const wdec::Module&) -> i64 {
    var bytes: i64 = 0;
    for i in m.subtypes.len {
        let depth = waot::store_type_depth(m.subtypes,i);
        if depth >= waot::DISPLAY_LEN { bytes += 4*(depth+1); }
    }
    return bytes;
}

fn native_tail_bytes(m: const wdec::Module&) -> i64 {
    var spill: i64 = 0;
    for ty in m.subtypes {
        if ty.comp_kind == wtype::CompositeKind.Func && ty.len1 > 6 && ty.len1-6 > spill { spill = ty.len1-6; }
    }
    return 16*spill;
}

// ABI 5 code can use aligned SSE memory operands in the module
// context. Compute padding only after the arena has reached its final size.
fn native_frame_padding(storage: u8[:]) -> i64 {
    let base = native_store_frame(storage);
    return if base > 0 { (-base)&15 } else { 0 };
}

fn native_bounds(m: const wdec::Module&, meta: const waot::StoreMeta&, shared: bool = false,
                 peer_tail: i64 = 0) -> FrameBounds {
    let local = native_tail_bytes(m);
    let canon = (CTX+(meta.ctx_bytes as! i64)+7)& -8;
    var end = canon+4*(meta.canon_count as i64);
    if meta.gc {
        // A component shares descriptors and a heap, but every image
        // addresses its own canonical map, header words and segments.
        end += 4*(meta.canon_count as i64);
        if !shared { end += 64*(meta.canon_count as i64)+native_gc_extra(m); }
    }
    let refs = (end+7)& -8;
    let funcs = refs+8*meta.func_types.len;
    let hosts = funcs+24*meta.func_types.len;
    let memories = hosts+32*m.imports.len;
    let tables = memories+8*meta.memory_max.len+32*m.memories.len;
    var limit = tables+8*(m.imported_tables+m.tables.len)+24*m.tables.len;
    for cap in meta.table_caps { limit += 8*(cap as i64); }
    let tags = limit;
    limit += 4*(m.imported_tags+m.tags.len);
    let elements = (limit+15)& -16;
    let tail = elements+(((meta.elem_bytes as i64)+15)& -16);
    let floor = tail+(if local > peer_tail { local } else { peer_tail })+waot::STORE_CALL_BYTES;
    return FrameBounds { canon,refs,funcs,hosts,memories,tables,tags,elements,tail,floor,floor+STACK_BYTES+16 };
}

fn native_gc_space(f: u8[:], address: u64, budget: i64) {
    let cap = (if budget < GC_HEAP_BYTES { budget } else { GC_HEAP_BYTES }) as u64;
    let initial = if cap < (GC_INITIAL as u64) { cap } else { GC_INITIAL as u64 };
    // Compressed reference zero is reserved for null. A nonzero
    // pointer is encoded as the low 32 bits of address >> 1.
    let mask: u64 = 0x1ffffffff;
    var start = (address+15)&0xfffffffffffffff8;
    if (start&mask) == 0 { start += 8; }
    if (start&mask)+cap > mask {
        start = (start|mask)+9;
    }
    put64(f,0,start);
    put64(f,8,start+initial);
    put64(f,16,start&0xfffffffe00000000);
    // any.convert_extern checks this span relative to the compressed
    // reference base. Allocation is still bounded by the limit at +8.
    put64(f,24,(start&mask)+cap);
    put64(f,48,cap);
}

// The compiled image indexes header words by local slot. The header's
// identity and its ancestor display belong to the whole Store.
fn native_gc_descriptors(m: const wdec::Module&, ids: const u32[:], f: u8[:],
    base: u64, overflow: i64) -> i64 {
    var next = overflow;
    for ty,i in m.subtypes {
        let kind: u32 = if ty.comp_kind == wtype::CompositeKind.Array { 2 } else { 0 };
        let at = 64*(ids[i] as i64);
        let depth = waot::store_type_depth(m.subtypes,i);
        f[at] = if ty.comp_kind == wtype::CompositeKind.Struct { 1 }
            else if ty.comp_kind == wtype::CompositeKind.Cont { 3 } else { kind as u8 };
        f[at+2] = if ty.final_ { 1 } else { 0 };
        put32(f,at+8,depth as u32);
        for j in waot::DISPLAY_LEN { put32(f,at+16+4*j,0xffffffff); }
        var ancestor = i;
        for j in depth+1 {
            let d = depth-j;
            if d < waot::DISPLAY_LEN { put32(f,at+16+4*d,ids[ancestor]); }
            if depth >= waot::DISPLAY_LEN { put32(f,next+4*d,ids[ancestor]); }
            ancestor = m.subtypes[ancestor].supertype;
        }
        if depth >= waot::DISPLAY_LEN {
            put64(f,at+56,base+(next as u64));
            next += 4*(depth+1);
        }
    }
    return next;
}

fn native_type_map(m: const wdec::Module&, meta: const waot::StoreMeta&, ids: const u32[:],
    f: u8[:], bounds: FrameBounds) {
    let headers = bounds.canon+4*(meta.canon_count as i64);
    for ty,i in m.subtypes {
        let slot = meta.canon[i];
        put32(f,bounds.canon+4*slot,ids[i]);
        if meta.gc {
            let kind: u32 = if ty.comp_kind == wtype::CompositeKind.Array { 2 } else { 0 };
            put32(f,headers+4*slot,(ids[i]<<3)|kind);
        }
    }
}

let SHORT_STACK: i64 = 131072;

fn native_layout(m: const wdec::Module&, meta: const waot::StoreMeta&, code: const waot::StoreCode&,
    s: const wrt::Store&, memory: i64, f: u8[:], error: u8[>..]&, external_frame: i64 = 0,
    linked: const u64[:] = [], shared: bool = false, peer_tail: i64 = 0, heap: i64 = 0, short_stack: bool = false) -> bool {
    if shared && linked.len != m.imported_funcs+m.imported_globals {
        error.append("invalid native component links");
        return false;
    }
    if !shared && (linked.len > 0 || m.imported_globals > 0) && (linked.len != m.imports.len ||
        (!waot::store_declarations_only(m) && !waot::store_global_imports_only(m))) {
        error.append("unsupported direct Store links");
        return false;
    }
    if meta.ctx_bytes < 240 || meta.ctx_bytes > 67108864 || meta.canon_count > m.subtypes.len {
        error.append("invalid native Store context size");
        return false;
    }
    let bounds = native_bounds(m,meta,shared,peer_tail);
    let canon = bounds.canon;
    let refs = bounds.refs;
    let funcs = bounds.funcs;
    let hosts = bounds.hosts;
    let tail = bounds.tail;
    let floor = bounds.floor;
    // External callers own a full native frame and copy just this
    // initialized prefix. The private guest stack occupies the rest.
    let required = if short_stack { floor+SHORT_STACK+16 } else { bounds.size };
    if f.len < floor || (external_frame == 0 && f.len < required) {
        error.append("native Store frame too large");
        return false;
    }
    let size = if external_frame != 0 { bounds.size } else { f.len };
    let addr = if external_frame != 0 { external_frame } else { native_store_frame(f) };
    if addr <= 0 { error.append("native Store frame unavailable"); return false; }
    let base = addr as u64;
    let ctx = base+(CTX as u64);
    put64(f,288,(base+(size as u64))&0xfffffffffffffff0);
    put64(f,304,ctx);
    put64(f,432,base+440);
    put64(f,CTX,memory as u64);
    put64(f,CTX+24,base+(MEM_DESC as u64));
    put64(f,CTX+40,base+(floor as u64));
    put64(f,CTX+144,base);
    if meta.gc {
        let elements = base+(bounds.elements as u64);
        if meta.elem_bytes > 0 {
            put64(f,CTX+184,elements);
            put64(f,CTX+192,meta.elem_bytes);
        }
        if !shared {
            if heap <= 0 || s.limits.max_gc_bytes <= 0 {
                error.append("failed to reserve native managed heap");
                return false;
            }
            native_gc_space(f,heap as u64,s.limits.max_gc_bytes);
            let at = canon+8*(meta.canon_count as i64);
            let descs = base+(at as u64);
            put64(f,112,descs);
            let _ = native_gc_descriptors(m,meta.canon,f[at..],descs,64*(meta.canon_count as i64));
        }
    }
    put64(f,CTX+152,base+(canon as u64));
    put64(f,CTX+160,base+(refs as u64));
    put64(f,CTX+168,base+384);
    put64(f,CTX+216,base+392);
    if wdec::mod_total_tags(m) != 0 {
        put64(f,CTX+176,base+(bounds.tags as u64));
        if !shared {
            for i in m.tags.len { put32(f,bounds.tags+4*i,i as u32); }
        }
    }
    for i in m.imported_globals {
        let off = meta.global_offsets[i] as i64;
        let cell = linked[m.imported_funcs+i];
        if off < 240 || off+8 > (meta.ctx_bytes as i64) || cell == 0 {
            error.append("invalid native Store global slot");
            return false;
        }
        put64(f,CTX+off,cell);
    }
    let count = m.imported_tables+m.tables.len;
    if count > 0 {
        put64(f,CTX+200,base+(bounds.tables as u64));
        var at = bounds.tables+8*count;
        for table,i in m.tables {
            let cap = meta.table_caps[i];
            put64(f,bounds.tables+8*(m.imported_tables+i),base+(at as u64));
            put64(f,at,base+((at+24) as u64));
            put32(f,at+8,table.ty.limits.min as u32);
            put32(f,at+12,cap);
            put64(f,at+16,cap);
            at += 24+8*(cap as i64);
        }
    }
    if bounds.tail+waot::STORE_CALL_BYTES < bounds.floor { put64(f,216,base+(tail as u64)); }
    if memory != 0 {
        put64(f,MEM_DESC,memory as u64);
        put64(f,MEM_DESC+8,s.mems[0].byte_len);
        put64(f,MEM_DESC+16,meta.memory_max[0]);
        // StoreMemDesc flags are bit 0 for shared and bit 1 for memory64.
        let mt = s.mems[0].ty;
        put64(f,MEM_DESC+24,(mt.shared as u64)|(((mt.index_type == wtype::IndexType.I64) as u64)<<1));
        put64(f,384,base+(MEM_DESC as u64));
    }
    native_type_map(m,meta,meta.canon,f,bounds);
    var imports: i64[>..] = [];
    for imp, i in m.imports { if imp.kind == wdec::ImportKindTag.Func { imports.push(i); } }
    if imports.len != m.imported_funcs { return false; }
    var batch = wrt::LinkBatch { remaining: imports.len, .. };
    for ty, i in meta.func_types {
        let at = funcs+24*i;
        put64(f,refs+8*i,base+(at as u64));
        put32(f,at+16,meta.canon[ty]);
        if i >= m.imported_funcs {
            put64(f,at,code.defs[i-m.imported_funcs]);
            put64(f,at+8,ctx);
            put32(f,at+20,0xffffffff);
        } else if linked.len > 0 && linked[i] != 0 {
            put64(f,refs+8*i,linked[i]);
        } else {
            let imp = m.imports[imports[i]];
            let group = wdec::mod_slice(m,imp.module_span);
            let name = wdec::mod_slice(m,imp.name_span);
            let ext, found = wrt::store_lookup_link(s,group,name,batch);
            if !found || ext.kind != wtype::ExternalKind.Func {
                format(error,"unknown import \x60",group,"::",name,"\x60");
                return false;
            }
            let slot = native_host_slot(m,meta,m.subtypes[ty],s,s.funcs[ext.addr]);
            if slot < 0 {
                format(error,"incompatible function import #",i," (\x60",group,"::",name,"\x60)");
                return false;
            }
            let host = hosts+32*i;
            put64(f,at,code.hosts[slot]);
            put64(f,at+8,base+(host as u64));
            put32(f,at+20,ext.addr);
            put64(f,host+8,ext.addr);
            put64(f,host+16,base);
            put64(f,host+24,base+400);
        }
    }
    return true;
}

// One record per definition, in Store address order. Imports and
// re-exports alias its descriptor in the owning frame. The frames are
// reserved together and never move while any module can observe them.
struct NativeMemory {
    base: i64,
    // A negative offset selects the command group's shared descriptor
    // in the metadata page immediately below the linear memory.
    descriptor: i64,
    // A nonzero owner holds the reservation until the key scope ends.
    owner: u64,
    can_recycle: bool,
    capacity: u64,
}

// The embedding can share this pool across Stores on one host thread.
// Count definitions only. Imported handles already have a live owner.
struct NativeCounts {
    instances: i64 = 0,
    memories: i64 = 0,
    tables: i64 = 0,
}

struct PooledStore {
    id: u64,
    users: i64,
}

root struct NativePool {
    stores: PooledStore[>..<] = [],
    warm_heaps: i64[>..<] = [],
    gc_heap_keep_resident: i64 = 0,
    total_gc_heaps: i64 = 1000,
    stacks: FiberPool = FiberPool { limit: 1000, .. },
    limits: NativeCounts = NativeCounts { 1000,1000,1000 },
    active: NativeCounts = NativeCounts {},
    max_warm: i64 = 100,
    warm: i64[>..<] = [],
}

// Rust charges the Store on the first instantiation attempt, before
// resolving imports. Further core instances share that charge. Component
// instances bound to the same Store release it on the last teardown.
fn acquire_native_store(pool: NativePool&?, id: u64, held: u64&, message: u8[>..]&) {
    if pool == null { return; }
    if held != 0 {
        if held != id { message.append("native instance belongs to another Store"); }
        return;
    }
    for entry,i in pool.stores {
        if entry.id == id {
            pool.stores[i].users += 1;
            held = id;
            return;
        }
    }
    if pool.stores.len >= pool.total_gc_heaps {
        format(message,"maximum concurrent stores limit of ",pool.total_gc_heaps," reached");
        return;
    }
    pool.stores.push(PooledStore { id,1 });
    held = id;
}

fn release_native_store(pool: NativePool&?, held: u64&) {
    if pool == null || held == 0 { return; }
    for entry,i in pool.stores {
        if entry.id != held { continue; }
        if entry.users > 1 {
            pool.stores[i].users -= 1;
        } else {
            let last = pool.stores.pop();
            if i < pool.stores.len { pool.stores[i] = last; }
        }
        held = 0;
        return;
    }
}

fn take_native_heap(pool: NativePool&?) -> i64 {
    if pool {
        if pool.warm_heaps.len != 0 { return pool.warm_heaps.pop(); }
    }
    return native_store_heap(GC_RESERVE);
}

fn release_native_heap(pool: NativePool&?, base: i64) {
    if pool {
        if pool.warm_heaps.len < pool.max_warm && pool.warm_heaps.len < pool.total_gc_heaps &&
            scrub_mapping(base,GC_RESERVE,pool.gc_heap_keep_resident,false) {
            pool.warm_heaps.push(base);
            return;
        }
    }
    let _ = native_store_release(base,GC_RESERVE);
}

fn check_capacity(pool: NativePool&?, memories: i64, tables: i64, message: u8[>..]&) {
    if pool == null { return; }
    if pool.active.instances >= pool.limits.instances {
        format(message,"maximum concurrent core instances limit of ",pool.limits.instances," reached");
    } else if memories > pool.limits.memories-pool.active.memories {
        format(message,"maximum concurrent memories limit of ",pool.limits.memories," reached");
    } else if tables > pool.limits.tables-pool.active.tables {
        format(message,"maximum concurrent tables limit of ",pool.limits.tables," reached");
    }
}

fn charge_native_slots(pool: NativePool&?, held: NativeCounts&, memories: i64, tables: i64) {
    if pool {
        pool.active.instances += 1;
        pool.active.memories += memories;
        pool.active.tables += tables;
        held.instances += 1;
        held.memories += memories;
        held.tables += tables;
    }
}

fn return_native_slots(pool: NativePool&?, held: NativeCounts&) {
    if pool {
        pool.active.instances -= held.instances;
        pool.active.memories -= held.memories;
        pool.active.tables -= held.tables;
        held = NativeCounts {};
    }
}

fn drain_native_pool(pool: NativePool&) {
    let _ = take_warm_stack(pool.stacks,0);
    while pool.warm_heaps.len != 0 { let _ = native_store_release(pool.warm_heaps.pop(),GC_RESERVE); }
    while pool.warm.len != 0 { let _ = native_store_release(pool.warm.pop(),4328521728); }
}

fn release_memories(memories: NativeMemory[>..]&, pool: NativePool&? = null) {
    for mem in memories {
        if mem.descriptor < 0 || mem.owner != 0 { continue; }
        if pool {
            if mem.can_recycle && pool.warm.len < pool.max_warm && pool.warm.len < pool.limits.memories &&
                native_store_recycle(mem.base) == 0 {
                pool.warm.push(mem.base);
                continue;
            }
        }
        let _ = native_store_release(mem.base,(mem.capacity as i64)+33554432);
    }
    memories.clear();
}

fn native_key_ready(s: const wrt::Store&) -> bool {
    if s.private_key == 0 { return !s.keyed_worker; }
    if s.private_key < 1 || s.private_key > 15 { return false; }
    if wrt::view_io(15,0,0,0) != s.key_thread { return false; }
    let host = wrt::view_io(21,0,0,0);
    return host >= 0 && (host & (3 | (3 << (2*s.private_key)))) == 0;
}

fn commit_native_memory(s: const wrt::Store&, base: i64, size: i64, shared: bool) -> i64 {
    if s.private_key == 0 || shared { return native_store_memory(base,size); }
    return wrt::view_io(26,base,size,s.private_key);
}

fn map_memories(m: const wdec::Module&, meta: const waot::StoreMeta&, s: wrt::Store&,
    f: u8[:], begin: i64, bounds: FrameBounds, memories: NativeMemory[>..]&, indices: u32[>..]&,
    pool: NativePool&? = null, direct: bool = false) -> const u8[:] {
    if !native_key_ready(s) { return "expected native Store key on owner thread"; }
    let count = meta.memory_max.len;
    if indices.len != m.imported_memories || count != indices.len+m.memories.len || count > 65 ||
        memories.len != s.mems.len { return "invalid native memory directory"; }
    if count == 0 { return ""; }
    let first = memories.len;
    let used = s.total_mem_bytes;
    let keyed = s.keyed_bases.len;
    let error = map_definitions(m,meta,s,f,begin,bounds,memories,indices,pool,direct);
    if error.len != 0 {
        // No initializer has run yet. Reclaim every reservation from this
        // attempt, including the Store slot if the OS reservation failed.
        for mem in memories[first..] {
            if mem.owner == 0 { let _ = native_store_release(mem.base,(mem.capacity as i64)+33554432); }
        }
        while s.keyed_bases.len > keyed {
            if wrt::view_io(27,s.keyed_bases[s.keyed_bases.len-1],0,0) != 0 { break; }
            let _ = s.keyed_bases.pop();
        }
        memories.resize(first,NativeMemory { 0,0,0,false,0 });
        indices.resize(m.imported_memories,0);
        s.mems.resize(first,wrt::MemInst {});
        s.total_mem_bytes = used;
        if first == 0 { s.fast_mem0.clear(); }
    }
    return error;
}

fn map_definitions(m: const wdec::Module&, meta: const waot::StoreMeta&, s: wrt::Store&,
    f: u8[:], begin: i64, bounds: FrameBounds, memories: NativeMemory[>..]&, indices: u32[>..]&,
    pool: NativePool&?, direct: bool) -> const u8[:] {
    let count = meta.memory_max.len;
    let base = binary::u64le(f,CTX+144);
    let at = bounds.memories;
    put64(f,CTX+168,base+(at as u64));
    for mt,i in m.memories {
        let max = meta.memory_max[m.imported_memories+i];
        // The direct Goose host owns an unshared mapping with no mirror.
        // Ordinary Store instances retain their fixed 4 GiB reservation.
        var capacity: u64 = 4294967296;
        if direct && mt.index_type == wtype::IndexType.I64 {
            if mt.shared || mt.page_size_log2 != 16 || s.private_key != 0 { return "unsupported direct memory"; }
            if mt.limits.max > 65536 { capacity = min(mt.limits.max,1048576 as u64)<<16; }
        }
        let limit = if direct { capacity } else { STORE_MIRROR_MAX };
        if mt.limits.min > (limit>>mt.page_size_log2) || mt.limits.min > max {
            return "unsupported native memory layout";
        }
        let addr,err = wrt::mem_alloc(s,mt,direct);
        if !wtype::err_is_ok(err) { return "failed to allocate native memory"; }
        let size = s.mems[addr].byte_len;
        if !direct && addr == 0 {
            // A one-byte page can grow to a partial word. Mirror it in chunks.
            s.mems[0].is_flat0 = mt.page_size_log2 == 16;
            if s.mems[0].is_flat0 { s.fast_mem0.resize((size>>2) as i64,0); }
            else { s.fast_mem0.clear(); }
        }
        let can_recycle = !direct && s.private_key == 0 && !mt.shared;
        var reservation: i64 = 0;
        if pool {
            if can_recycle && pool.warm.len != 0 { reservation = pool.warm.pop(); }
        }
        let memory = if capacity > 4294967296 { wrt::view_io(30,0,size as i64,capacity as i64) }
            else { commit_native_memory(s,reservation,size as i64,mt.shared) };
        if memory <= 0 && reservation > 0 { let _ = native_store_release(reservation,4328521728); }
        if memory <= 0 { return "failed to reserve native linear memory"; }
        let desc = at+8*count+32*i;
        put64(f,desc,memory as u64);
        put64(f,desc+8,size);
        put64(f,desc+16,max);
        put64(f,desc+24,(mt.shared as u64)|(((mt.index_type == wtype::IndexType.I64) as u64)<<1));
        let owned = s.private_key != 0 && !mt.shared;
        if owned { s.keyed_bases.push(memory); }
        memories.push(NativeMemory { memory,begin+desc,if owned { s.store_id } else { 0 },can_recycle,capacity });
        indices.push(addr);
    }
    for addr,i in indices {
        let memory = memories[addr];
        let ptr = if memory.descriptor < 0 { (memory.base-4096) as u64 }
            else { base-(begin as u64)+(memory.descriptor as u64) };
        put64(f,at+8*i,ptr);
        if i == 0 {
            put64(f,CTX,memory.base as u64);
            put64(f,CTX+24,ptr);
        }
    }
    return "";
}

// Mirror at host boundaries, including after a trapping initializer.
// A write to an imported memory can be observed by a later invocation.
fn sync_memories(s: wrt::Store&, memories: const NativeMemory[:], write: i64) -> bool {
    if !native_key_ready(s) { return false; }
    for mem,i in memories {
        if mem.owner != 0 && (mem.owner != s.store_id || s.private_key == 0) { return false; }
        if mem.descriptor < 0 {
            // WASI accesses this mapping directly. Copying a mirror back
            // after a host call would overwrite another thread's stores.
            if !wrt::sync_view_length(s,i as u32) { return false; }
            continue;
        }
        if mem.base > 0 && s.mems[i].view_base == mem.base { continue; }
        if s.mems[i].is_flat0 {
            if native_store_sync(s.fast_mem0,mem.base,write) != 0 { return false; }
        } else {
            let size = s.mems[i].byte_len;
            for j in ((size+65535)>>16) {
                let at = wrt::mem_ensure_chunk(s,i as u32,j);
                let offset = j<<16;
                let n = if size-offset < 65536 { (size-offset) as i64 } else { 65536 };
                if native_store_sync_page(s.mem_chunks[at..at+n],mem.base+(offset as i64),write) != 0 { return false; }
            }
        }
    }
    return true;
}

fn acquire_async_root(pool: NativePool&?, poll: NativePoll&) -> wtype::Error {
    if poll.waiting || poll.charged { return wtype::err_new(wtype::ErrorKind.Host,"native poll already active"); }
    if pool {
        let denied = claim_stack(pool.stacks);
        if denied == -2 { return wtype::err_new(wtype::ErrorKind.Host,"native stack pool unavailable"); }
        if denied >= 0 {
            return wtype::err_new(wtype::ErrorKind.ResourceLimit,str("maximum concurrent stacks limit of ",denied," reached"));
        }
        poll.charged = true;
    }
    return wtype::err_ok();
}

fn release_async_roots(pool: NativePool&?, count: i64) {
    if pool { for _ in count { unclaim_stack(pool.stacks); } }
}

// A cooperative component call can yield at a host boundary. Keep indices
// and machine addresses only. The Store and native stack stay live, but
// none of the Goose slices borrowed by the callback outlive the poll.
struct NativePoll {
    charged: bool = false,
    enabled: bool = false,
    waiting: bool = false,
    fault_pc: u64 = 0,
    saved_stop: u64 = 0,
    saved_chain: u64 = 0,
    // Zero disables slicing. A pending debit distinguishes a yield
    // before a guest block from a suspended host call.
    fuel_interval: u64 = 0,
    pending_debit: u64 = 0,
    address: u32 = 0,
    root: i64 = -1,
    current: i64 = -1,
    host: i64 = 0,
    top: i64 = 0,
    floor: u64 = 0,
    output: u64 = 0,
    child: bool = false,
}

// Decode only synchronous faults in registered guest text. A failure
// in the bridge itself must not be reported as a guest instruction.
fn native_fault(trace: const NativeTrace&, frame: const u8[:], poll: NativePoll&) -> i64 {
    let pc = binary::u64le(frame,344);
    for image in trace.images {
        if pc < image.first || pc >= image.last { continue; }
        poll.fault_pc = pc;
        let sig = binary::u64le(frame,264);
        if sig == 4 { return 1; }
        if sig == 8 { return 5; }
        if sig != 7 && sig != 11 { break; }
        let address = binary::u64le(frame,272);
        if address < 4096 { return 1; }
        let sp = binary::u64le(frame,280);
        let floor = binary::u64le(frame,CTX+40);
        if (address < floor && floor-address <= 262144) ||
            (if sp >= address { sp-address } else { address-sp }) <= 4096 { return 8; }
        return 2;
    }
    return 0x7fff0006;
}

// Keep the remainder outside the guest frame. Return it before any host
// call, trap or suspension, including when a single block costs more
// than a quantum. Internal switches (growth, GC, continuations) share
// the same slice.
fn begin_slice(f: u8[:], interval: u64, debit: u64) -> u64 {
    let total = binary::u64le(f,232);
    let target = if interval < debit { debit } else { interval };
    let slice: u64 = if target > 0x7fffffffffffffff { 0x7fffffffffffffff } else { target };
    if total <= slice { return 0; }
    put64(f,232,slice);
    return total-slice;
}

fn end_slice(f: u8[:], reserve: u64) {
    if reserve != 0 { put64(f,232,binary::u64le(f,232)+reserve); }
}

fn native_callback_begin(frames: u8[>..]&, begin: i64, end: i64, s: wrt::Store&, memories: const NativeMemory[:],
    expected_kind: u32) -> bool, u64, i64, u64, u64, bool {
    let f = frames[begin..end];
    let addr = binary::u64le(f,264);
    if addr >= (s.funcs.len as u64) { return false,0,0,0,0,false; }
    let func = s.funcs[addr as i64];
    // Native core instances can import earlier instances' core exports.
    // The component dispatcher enters the callee on its own native frame.
    let peer = expected_kind == wrt::HOST_COMPONENT && func.host_kind == wrt::HOST_NATIVE;
    if !func.is_host || (!peer && func.host_kind != expected_kind) { return false,0,0,0,0,false; }
    let base = binary::u64le(f,CTX+144);
    let floor = binary::u64le(f,CTX+40);
    let ceiling = binary::u64le(f,288);
    let child = floor < base || floor-base >= (f.len as u64);
    let input = binary::u64le(f,272);
    let output = binary::u64le(f,280);
    // Keep only a fixed-size transfer window live across a recursive
    // callback. The child stack may contain many more than 64 values.
    var buffer: u8[512] = [0;512];
    let args = (input-base) as! i64;
    let results = (output-base) as! i64;
    let input_bytes = native_value_bytes(s.host_val_types[func.host_params_start..func.host_params_start+func.host_params_len]);
    let output_bytes = native_value_bytes(s.host_val_types[func.host_results_start..func.host_results_start+func.host_results_len]);
    if child {
        if input < floor || input > ceiling || output < floor || output > ceiling ||
            ceiling-input < (input_bytes as u64) || ceiling-output < (output_bytes as u64) { return false,0,0,0,0,false; }
    } else if !binary::range_ok(f,args,input_bytes) || !binary::range_ok(f,results,output_bytes) { return false,0,0,0,0,false; }
    if !sync_memories(s,memories,0) { return false,0,0,0,0,false; }
    let top = s.stack.len;
    var consumed: i64 = 0;
    var window = -buffer.len;
    for i in func.host_params_len {
        let kind = s.host_val_types[func.host_params_start+i].kind;
        let size: i64 = if kind == wtype::ValKind.V128 { 16 } else { 8 };
        // Restart the window at this value if a vector would straddle it.
        if child && consumed+size > window+buffer.len {
            window = consumed;
            let left = input_bytes-consumed;
            let n = if left < buffer.len { left } else { buffer.len };
            if native_store_sync_page(buffer[..n],(input as i64)+consumed,0) != 0 {
                s.stack.resize(top,wtype::Value {});
                return false,0,0,0,0,false;
            }
        }
        let v = if child { read_native_value(buffer,consumed-window,kind) }
            else { read_native_value(f,args+consumed,kind) };
        s.stack.push(v);
        consumed += size;
    }
    if s.budget.has_fuel { s.budget.fuel = binary::u64le(f,232); }
    // Only the active host call may publish a throw. The ABI uses a
    // separate pointer from the pending record retained by the embedding.
    put64(f,128,0);
    return true,addr,top,floor,output,child;
}

fn native_callback_end(frames: u8[>..]&, begin: i64, end: i64, s: wrt::Store&, memories: const NativeMemory[:],
    addr: u64, top: i64, floor: u64, output: u64, child: bool, err: wtype::Error,
    failure: wtype::Error&, poll: NativePoll&) -> bool {
    if poll.enabled && s.pause_after_host {
        s.pause_after_host = false;
        if wtype::err_is_ok(err) {
            poll.waiting = true;
            poll.host = addr as i64;
            poll.top = top;
            poll.floor = floor;
            poll.output = output;
            poll.child = child;
            return true;
        }
    }
    if !wtype::err_is_ok(err) { failure = err; }
    return finish_native_callback(frames[begin..end],s,memories,s.funcs[addr as i64],top,floor,output,child,err);
}

fn native_callback<H>(frames: u8[>..]&, begin: i64, end: i64, s: wrt::Store&, memories: const NativeMemory[:], expected_kind: u32,
    failure: wtype::Error&, poll: NativePoll&) -> bool {
    let ok, addr, top, floor, output, child = native_callback_begin(frames,begin,end,s,memories,expected_kind);
    if !ok { return false; }
    let func = s.funcs[addr as i64];
    let err = H(func.host_kind,func.host_id);
    return native_callback_end(frames,begin,end,s,memories,addr,top,floor,output,child,err,failure,poll);
}

fn finish_native_callback(current: u8[:], s: wrt::Store&, memories: const NativeMemory[:], func: wrt::FuncInst,
    top: i64, floor: u64, output: u64, child: bool, err: wtype::Error) -> bool {
    if s.budget.has_fuel { put64(current,232,s.budget.fuel); }
    if child { put64(current,CTX+40,floor); }
    if !wtype::err_is_ok(err) {
        s.stack.resize(top,wtype::Value {});
        put64(current,128,0);
        return false;
    }
    if binary::u64le(current,128) != 0 {
        // Throwing bypasses the normal result slots.
        s.stack.resize(top,wtype::Value {});
        put64(current,336,255);
        return sync_memories(s,memories,1);
    }
    if s.stack.len != top+func.host_results_len {
        s.stack.resize(top,wtype::Value {});
        return false;
    }
    for i in func.host_results_len {
        if s.stack[top+i].kind != s.host_val_types[func.host_results_start+i].kind {
            s.stack.resize(top,wtype::Value {});
            return false;
        }
    }
    put64(current,336,0);
    var written: i64 = 0;
    if child {
        var buffer: u8[512] = [0;512];
        let output_bytes = native_value_bytes(s.host_val_types[func.host_results_start..func.host_results_start+func.host_results_len]);
        var used: i64 = 0;
        for v in s.stack[top..] {
            used += write_native_value(buffer,used,v);
            if used+16 > buffer.len || written+used == output_bytes {
                if native_store_sync_page(buffer[..used],(output as i64)+written,1) != 0 { return false; }
                written += used;
                used = 0;
            }
        }
    } else {
        let results = (output-binary::u64le(current,CTX+144)) as! i64;
        for v in s.stack[top..] { written += write_native_value(current,results+written,v); }
    }
    s.stack.resize(top,wtype::Value {});
    return sync_memories(s,memories,1);
}

fn native_grow(frames: u8[:], begin: i64, s: wrt::Store&, memories: const NativeMemory[:]) -> u64 {
    let delta = binary::u64le(frames,begin+272);
    let fail: u64 = 0xffffffffffffffff;
    let base = binary::u64le(frames,begin+CTX+144)-(begin as u64);
    let target = binary::u64le(frames,begin+264);
    // A cross-module call can ask the active stack to grow any of
    // the Store's memories. Always use the defining module's limits.
    for mem,i in memories {
        if mem.descriptor < 0 {
            if target != (mem.base-4096) as u64 { continue; }
            let shift = s.mems[i].ty.page_size_log2;
            let max = wrt::view_atomic(mem.base-4096,16,8,0,0,0);
            loop {
                if !wrt::sync_memory_usage(s) { return fail; }
                let old = s.mems[i].cur_pages;
                let bytes = s.mems[i].byte_len;
                if old > max || delta > max-old || delta > ((4294967296-bytes)>>shift) { return fail; }
                let size = (old+delta)<<shift;
                if size > s.limits.max_memory_bytes || size-bytes > s.limits.max_store_memory_bytes-s.total_mem_bytes ||
                    old+delta > s.limits.max_memory_pages { return fail; }
                let seen = wrt::view_io(25,mem.base,size as i64,bytes as i64);
                if seen < 0 { return fail; }
                if seen as u64 == bytes { return old; }
            }
        }
        if target != base+(mem.descriptor as u64) { continue; }
        let old = s.mems[i].cur_pages;
        let max = binary::u64le(frames,mem.descriptor+16);
        let declared = s.mems[i].ty.limits;
        let shift = s.mems[i].ty.page_size_log2;
        let limit: u64 = if s.mems[i].view_base == mem.base { mem.capacity } else { STORE_MIRROR_MAX };
        if old > max || delta > max-old || delta > (limit>>shift)-old ||
            (declared.has_max && old+delta > declared.max) { return fail; }
        let size = (old+delta)<<shift;
        let total = s.total_mem_bytes+(delta<<shift);
        if size > s.limits.max_memory_bytes || total > s.limits.max_store_memory_bytes ||
            (shift == 16 && old+delta > s.limits.max_memory_pages) { return fail; }
        let mapped = if mem.capacity > 4294967296 { wrt::view_io(30,mem.base,size as i64,mem.capacity as i64) }
            else { commit_native_memory(s,mem.base,size as i64,s.mems[i].ty.shared) };
        if mapped != mem.base { return fail; }
        if s.mems[i].is_flat0 { s.fast_mem0.resize((size>>2) as i64,0); }
        else if s.mems[i].view_base == 0 { wrt::extend_sparse_tail(s,i as u32,size); }
        s.mems[i].cur_pages = old+delta;
        s.mems[i].byte_len = size;
        s.total_mem_bytes = total;
        put64(frames,mem.descriptor+8,size);
        return old;
    }
    return fail;
}

// Capture the ABI 5 chain before the host trampoline restores it. A
// parked segment begins with a return address. Advance by the
// exact frame size. On unmapped x64 stacks accept only call return sites
// in the current Store, within Rust's 4096-byte scan bound.
fn native_call_site(pc: u64, first: u64) -> bool {
    if pc < first+2 { return false; }
    var bytes: u8[5] = [0;5];
    if waot::store_arch(STORE_TARGET) == "aarch64" {
        if pc < first+4 || (pc&3) != 0 || !heap_copy(bytes[..4],pc-4,0) { return false; }
        let ins = binary::u32le(bytes,0);
        return (ins&0xfc000000) == 0x94000000 || (ins&0xfffffc1f) == 0xd63f0000; // BL or BLR
    }
    let n: i64 = if pc >= first+5 { 5 } else { 2 };
    if !heap_copy(bytes[..n],pc-(n as u64),0) { return false; }
    return (n == 5 && bytes[0] == 0xe8) || (bytes[n-2] == 0xff && (bytes[n-1]&0xf8) == 0xd0);
}

fn callback_segment(t: NativeTrace&, data: const u8[:], sp: i64, stop: i64, pcs: NativeCallers&, scan_leaf: bool = false) {
    var saved: i64[5] = [0;5];
    var slots: i64[>..] = [];
    var cur = sp;
    var bound = if scan_leaf && stop-sp > 4096 { sp+4096 } else { stop };
    var scanning = scan_leaf;
    while cur+8 <= bound && pcs.len < 64 {
        let pc = binary::u64le(data,cur);
        var next: i64 = -1;
        var found = false;
        for img in t.images {
            if pc < img.first || pc >= img.last { continue; }
            slots.clear();
            next = trace_frame(t.maps[img.start..img.end],(pc-img.first) as u32,cur,stop,saved,slots);
            found = !scanning || next > cur || (img.start == img.end && native_call_site(pc,img.first));
            break;
        }
        if found { pcs.addresses[pcs.len] = pc; pcs.len += 1; }
        if next > cur {
            cur = next;
            scanning = false;
            bound = stop;
        } else {
            if !scanning {
                if !found { break; }
                if stop-cur > 4096 { bound = cur+4096; }
                scanning = true;
            }
            cur += 8;
        }
    }
}

// A callback publishes paused segments in a linked list. The active
// leaf at a signal can be between safepoints. A parked parent instead
// supplies the exact return slot in word zero of its suspension payload.
fn capture_segment(t: NativeTrace&, data: const u8[:], base: u64, stack: Fiber,
    fault_sp: u64, parent: bool, pcs: NativeCallers&) {
    let floor = stack.floor;
    let top = stack.top;
    if floor < base || top < floor || top-base > (data.len as u64) { return; }
    var sp = fault_sp;
    if parent && stack.payload >= floor && stack.payload < top && top-stack.payload >= 8 {
        sp = binary::u64le(data,(stack.payload-base) as i64);
    }
    let stop = stack.state[0];
    if sp != 0 && sp >= floor && sp < stop && stop <= top && stop-sp <= 16777216 {
        callback_segment(t,data,((sp-base) as i64+7)& -8,(stop-base) as i64,pcs,!parent);
    }
    var node = stack.state[1];
    for i in 64 {
        if node < floor || node >= top || top-node < 24 || pcs.len == 64 { break; }
        let at = (node-base) as i64;
        let end = binary::u64le(data,at+8);
        let slot = binary::u64le(data,at+16);
        if slot >= floor && slot < end && end <= top {
            callback_segment(t,data,(slot-base) as i64,(end-base) as i64,pcs);
        }
        node = binary::u64le(data,at);
    }
}

// Read only joined or suspended stacks. Child mappings do not belong
// to the root frame arena. Validate them against the live fiber slot,
// then copy the used tail before unwind can return it to the pool.
fn capture_callers(t: NativeTrace&, f: const u8[:], current: i64, fs: FiberStore, pc: u64 = 0, trap: i64 = 0, suspended: bool = false) {
    var pcs = t.callers;
    if pcs {
        pcs.len = 0;
        var sp: u64 = 0;
        if pc != 0 {
            pcs.addresses[0] = pc;
            pcs.len = 1;
            if trap == 8 { return; } // Stack overflow has no reliable caller slots.
            sp = binary::u64le(f,280);
        }
        let base = binary::u64le(f,CTX+144);
        var stack = fiber_park(f);
        var id = current;
        if suspended && id >= 0 && id < fs.stacks.len { stack.payload = fs.stacks[id].payload; }
        var scratch: u8[>..] = [];
        for depth in 64 {
            if pcs.len == 64 { break; }
            if id < 0 || id >= fs.stacks.len || !fs.stacks[id].owns_mapping {
                capture_segment(t,f,base,stack,sp,suspended || depth != 0,pcs);
                break;
            }
            let owner = fs.stacks[id];
            if stack.top != owner.top || stack.floor != owner.floor { break; }
            let low = if sp != 0 { sp } else { stack.saved };
            if low < owner.floor || low >= owner.top || owner.top-low > 16777216 { break; }
            scratch.resize((owner.top-low) as i64,0);
            if !heap_copy(scratch,low,0) { break; }
            stack.floor = low;
            capture_segment(t,scratch,low,stack,sp,suspended || depth != 0,pcs);
            id = owner.parent;
            if id < 0 || id >= fs.stacks.len { break; }
            stack = fs.stacks[id];
            sp = 0;
        }
    }
}

fn transition_with_trace(trace: NativeTrace&, fibers: FiberStore&, frames: u8[>..]&, begin: i64, end: i64,
    root: i64&, current: i64&, result: i64) -> i64 {
    let resume = fiber_transition(fibers,frames,begin,end,root,current,result);
    // The first payload word still points at the guest return
    // slot here. Resuming the failed request destroys that frame.
    if result == -3 && resume == 1 && (binary::u64le(frames,begin+336)&0xffffffff) != 0 {
        capture_callers(trace,frames[begin..end],current,fibers,0,0,true);
    }
    return resume;
}

fn native_call<GetFibers,H>(frames: u8[>..]&, begin: i64, end: i64, s: wrt::Store&, memories: const NativeMemory[:], entry: u64, func: u64, kind: u32, trace: NativeTrace&) -> i64 {
    var failure = wtype::err_ok();
    var poll = NativePoll {};
    return native_call_with_error(frames,begin,end,s,memories,entry,func,kind,trace,failure,poll,GetFibers,H);
}

fn native_call_enter(frames: u8[>..]&, begin: i64, end: i64, s: wrt::Store&,
    memories: const NativeMemory[:], entry: u64, func: u64, mode: i64, sliced: bool,
    failure: wtype::Error&, poll: NativePoll&) -> i64, u64, bool, bool {
    var reserve: u64 = 0;
    if poll.waiting {
        poll.waiting = false;
        let f = frames[begin..end];
        let debit = poll.pending_debit;
        if debit != 0 {
            poll.pending_debit = 0;
            put64(f,232,s.budget.fuel);
            if !sliced || s.cancelled || !wtype::err_is_ok(failure) {
                put64(f,336,0x7fff0002);
            } else if s.budget.fuel < debit {
                put64(f,336,0x7fff0004);
            } else if !sync_memories(s,memories,1) {
                put64(f,336,0x7fff0005);
            } else { put64(f,336,0); }
        } else if !finish_native_callback(f,s,memories,s.funcs[poll.host],poll.top,poll.floor,poll.output,poll.child,failure) {
            return 0,0,true,false;
        }
        if sliced { reserve = begin_slice(f,poll.fuel_interval,debit); }
        return native_store_enter(f,mode|1),reserve,false,true;
    }
    // Leaf functions in Rust-produced images can omit the entry poll.
    // A suspended call must still go through its resume/unwind path.
    if s.native_epoch_node != 0 && wrt::view_atomic(s.native_epoch_node as i64,0,4,0,0,0) != 0 {
        return 0x7fff0002,0,false,false;
    }
    if !sync_memories(s,memories,1) { return 0x7fff0005,0,false,false; }
    // Preserve the outer activation across yields. A signal bypasses
    // the epilogue that normally restores these two Store fields.
    if s.native_signal_recovery {
        poll.saved_stop = binary::u64le(frames,begin+64);
        poll.saved_chain = binary::u64le(frames,begin+72);
    }
    put64(frames[begin..end],296,entry);
    put64(frames[begin..end],312,func);
    put64(frames[begin..end],344,0);
    if sliced {
        // The Store's u64 budget can exceed the guest's signed slot.
        put64(frames[begin..end],232,s.budget.fuel);
        reserve = begin_slice(frames[begin..end],poll.fuel_interval,0);
    }
    return native_store_enter(frames[begin..end],mode),reserve,false,true;
}

fn native_call_fuel_step(f: u8[:], s: wrt::Store&, memories: const NativeMemory[:],
    reserve: u64, poll: NativePoll&) {
    end_slice(f,reserve);
    s.budget.fuel = binary::u64le(f,232);
    let cost = binary::u64le(f,280);
    if cost == 0 || !sync_memories(s,memories,0) { put64(f,336,0x7fff0005); }
    else if s.cancelled { put64(f,336,0x7fff0002); }
    else if cost > s.budget.fuel { put64(f,336,0x7fff0004); }
    else {
        poll.pending_debit = cost;
        poll.waiting = true;
    }
}

fn native_call_exit(frames: u8[>..]&, begin: i64, end: i64, s: wrt::Store&,
    memories: const NativeMemory[:], reserve: u64, result: i64) -> i64 {
    end_slice(frames[begin..end],reserve);
    if !sync_memories(s,memories,0) { return 0x7fff0005; }
    return result;
}

fn native_call_with_error<GetFibers,H>(frames: u8[>..]&, begin: i64, end: i64, s: wrt::Store&,
    memories: const NativeMemory[:], entry: u64, func: u64, kind: u32, trace: NativeTrace&, failure: wtype::Error&, poll: NativePoll&) -> i64 {
    if !native_key_ready(s) { return 0x7fff0005; }
    // Private runner ABI. The low bit remains the fiber resume flag.
    let sliced = poll.enabled && poll.fuel_interval != 0 && s.budget.has_fuel;
    poll.fault_pc = 0;
    let mode = (s.private_key<<1) | (if s.keyed_worker { 32 } else { 0 }) |
        (if sliced { 64 } else { 0 }) | (if s.native_signal_recovery { 128 } else { 0 });
    var root = poll.root;
    var current = poll.current;
    var result, reserve, trace_fail, cont = native_call_enter(frames,begin,end,s,memories,entry,func,mode,sliced,failure,poll);
    if trace_fail {
        let f = frames[begin..end];
        capture_callers(trace,f,current,GetFibers());
        put64(f,336,0x7fff0001);
        if sliced { reserve = begin_slice(f,poll.fuel_interval,0); }
        result = native_store_enter(f,mode|1);
    } else if !cont {
        return result;
    }
    loop {
        if result == 0x7fff0007 && s.native_signal_recovery {
            let frame = frames[begin..end];
            result = native_fault(trace,frame,poll);
            if poll.fault_pc != 0 { capture_callers(trace,frame,current,GetFibers(),poll.fault_pc,result); }
            if current == root {
                put64(frame,64,poll.saved_stop);
                put64(frame,72,poll.saved_chain);
            }
        }
        if result >= 0 && current == root { break; }
        if result == -3 || result >= 0 {
            var fibers = GetFibers();
            let resume = transition_with_trace(trace,fibers,frames,begin,end,root,current,result);
            result = native_store_enter(frames[begin..end],mode|resume);
            continue;
        }
        if result == -5 && sliced {
            native_call_fuel_step(frames[begin..end],s,memories,reserve,poll);
            reserve = 0;
        } else if result == -4 {
            var fibers = GetFibers();
            let status = collect_native(trace,frames[..],begin,fibers);
            put64(frames[begin..end],336,status);
        } else if result == -2 {
            let previous = native_grow(frames,begin,s,memories);
            if kind == wrt::HOST_GOOSE && previous == 0xffffffffffffffff {
                result = 0x7fff0005;
                break;
            }
            put64(frames[begin..end],336,previous);
        } else if result != -1 { break; }
        else {
            end_slice(frames[begin..end],reserve);
            if !native_callback(frames,begin,end,s,memories,kind,failure,poll,H) {
                let f = frames[begin..end];
                capture_callers(trace,f,current,GetFibers());
                put64(f,336,0x7fff0001);
            }
            if sliced && !poll.waiting { reserve = begin_slice(frames[begin..end],poll.fuel_interval,0); }
        }
        if poll.waiting {
            poll.root = root;
            poll.current = current;
            return -1;
        }
        result = native_store_enter(frames[begin..end],mode|1);
    }
    if root >= 0 {
        var fibers = GetFibers();
        fibers.stacks[root] = Fiber {};
        poll.root = -1;
        poll.current = -1;
    }
    return native_call_exit(frames,begin,end,s,memories,reserve,result);
}

fn release_exceptions(f: u8[:]) {
    var head = binary::u64le(f,464);
    while head != 0 {
        var next: u32[2] = [0,0];
        let _ = native_store_sync(next,head as i64,0);
        let _ = native_store_release(head as i64,65536);
        head = (next[0] as u64)|((next[1] as u64)<<32);
    }
    put64(f,464,0);
    put64(f,472,0);
    put64(f,480,0);
}

// Preserve the native trap identity separately from the rendered message
// (which may also include a backtrace). Host transport failures stay errors.
fn native_error(status: i64, message: const u8[:]) -> wtype::Error {
    var code = wtype::TrapCode.Other;
    if status == 1 { code = wtype::TrapCode.Unreachable; }
    else if status == 2 { code = wtype::TrapCode.MemoryOutOfBounds; }
    else if status == 3 { code = wtype::TrapCode.TableOutOfBounds; }
    else if status == 4 { code = wtype::TrapCode.IndirectCallTypeMismatch; }
    else if status == 5 { code = wtype::TrapCode.IntegerDivisionByZero; }
    else if status == 6 { code = wtype::TrapCode.IntegerOverflow; }
    else if status == 7 { code = wtype::TrapCode.InvalidConversionToInteger; }
    else if status == 13 { code = wtype::TrapCode.UnalignedAtomic; }
    else if status == 0x7fff0002 { code = wtype::TrapCode.Interrupt; }
    else if status == (FIBER_NULL as i64) { code = wtype::TrapCode.NullReference; }
    else if status != 8 && status != 9 && status != 11 && status != 12 &&
        status != 0x7fff0004 &&
        status != (FIBER_CONSUMED as i64) && status != (FIBER_UNHANDLED as i64) {
        return wtype::err_new(wtype::ErrorKind.Host,message);
    }
    return wtype::err_trap(code,message);
}

fn native_trap(status: i64) -> const u8[:] {
    if status == (FIBER_NULL as i64) { return "null reference"; }
    if status == (FIBER_CONSUMED as i64) { return "continuation already consumed"; }
    if status == (FIBER_UNHANDLED as i64) { return "unhandled exception"; }
    if status == 255 { return "uncaught wasm exception"; }
    if status == 0x7fff0005 { return "native memory sync failed"; }
    if status == 0x7fff0006 { return "native worker failed"; }
    if status == 0x7fff0002 { return "execution interrupted"; }
    if status == 0x7fff0004 { return "out of fuel"; }
    if status == 1 { return "unreachable"; }
    if status == 2 { return "out of bounds memory access"; }
    if status == 3 { return "out of bounds table access"; }
    if status == 4 { return "indirect call type mismatch"; }
    if status == 5 { return "integer divide by zero"; }
    if status == 6 { return "integer overflow"; }
    if status == 7 { return "invalid conversion to integer"; }
    if status == 8 { return "call stack exhausted"; }
    if status == 9 || status == 11 || status == 12 { return "allocation too large"; }
    if status == 13 { return "unaligned atomic"; }
    return "native Store call failed";
}
