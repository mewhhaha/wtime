namespace wcapi;

import wasi.store_target;
import aot.serialized;

import std;
import binary;
import runtime.digest;
import types.types;
import decode.module;
import aot.store_metadata;
import aot.store_elf;
import c_api.fibers;
import c_api.cont_snapshot;
import c_api.table_snapshot;
import c_api.heap_snapshot;
import c_api.function_snapshot;
import wasi.store_cont;
import wasi.store_machine;
import wasi.store_collect;
import c_api.errors;
import c_api.native;
import c_api.modules;
import c_api.handles;
import c_api.instances;

// StoreSnapshot V3. Stage continuation handles and bound function references
// before publishing the replacement state. Reject unsupported resources early.
let SNAP_LIMIT: i64 = 268435456;
let HEADER: u64 = 256;
let EOF_TEXT = "StoreSnapshot unexpected EOF";
let INVALID_LAYOUT = "StoreSnapshot invalid wire layout";
let UNSUPPORTED = "unsupported StoreSnapshot resources";
let LAYOUT_MISMATCH = "StoreSnapshot module/instance layout does not match destination Store";

fn ordered_slots(s: u64, slots: u64[>..]&) {
    var slot = load(s+INSTANCES);
    while slot != 0 {
        slots.push(slot);
        slot = load(slot+PRIOR);
    }
    for i in slots.len/2 {
        let j = slots.len-1-i;
        let tmp = slots[j];
        slots[j] = slots[i];
        slots[i] = tmp;
    }
}

fn append_native(out: u8[>..]&, ptr: u64, n: u64) {
    let at = out.len;
    out.resize(at+(n as i64),0);
    if n > 0 { copy_in(ptr,out[at..]); }
}

fn snapshot_arch() -> u8 {
    if waot::store_arch(wwasi::STORE_TARGET) == "aarch64" { return 2; }
    return 1;
}

// WTMODFP1 covers machine code and metadata from the checked ABI 5
// descriptor. The producer's text sampling policy changes above 64 KiB.
fn fingerprint(mod: u64, out: u8[>..]&) {
    let desc = mod+DESCRIPTOR;
    var material: u8[>..] = [];
    material.append("WTMODFP1");
    binary::write_u32le(material,5);
    let arch = waot::store_arch(wwasi::STORE_TARGET);
    binary::write_u32le(material,arch.len as u32);
    material.append(arch);
    let start = load(desc+16);
    let len = load(desc+24)-start;
    binary::write_u64le(material,len);
    if len <= 65536 { append_native(material,start,len); }
    else {
        append_native(material,start,16384);
        append_native(material,start+(len-16384)/2,16384);
        append_native(material,start+len-16384,16384);
    }
    let size = load(desc+56);
    binary::write_u64le(material,size);
    append_native(material,load(desc+48),size);
    wrt::sha256(material,out);
}

fn snapshot_handle(data: const u8[:], err: u64, from_wire: bool) -> u64 {
    let n = data.len as u64;
    let handle = alloc(16+n);
    if handle == 0 { return fail(err,"failed to allocate store snapshot"); }
    save(handle,n);
    copy_out(handle+8,data);
    // Keep provenance private. V3 cannot attest to passive element types.
    save(handle+8+n,from_wire as u64);
    return handle;
}

fn all_zero(buf: const u8[:]) -> bool {
    for b in buf { if b != 0 { return false; } }
    return true;
}

// The wire groups private and shared memories separately, each in Store
// order. The first descriptor is inline, subsequent descriptors keep their
// page shift immediately after the fixed ABI fields.
struct SavedMemory {
    desc: u64,
    shift: u64,
    shared: bool,
}

fn memory_order(slots: const u64[:], entries: SavedMemory[>..]&) -> i64 {
    var count: i64 = 0;
    for shared in 2 {
        for slot in slots {
            if load(slot+MEMORY) == 0 { continue; }
            let extra = load(slot+EXTRA_MEMORIES);
            let n = if extra == 0 { 1 } else { load(extra) as i64 };
            for i in n {
                let desc = if i == 0 { load(slot+FRAME)+(wwasi::MEM_DESC as u64) } else { load(extra+8+8*(i as u64)) };
                if (load(desc+24)&1) != (shared as u64) { continue; }
                let shift = if i == 0 { load(slot+MEM_SHIFT) } else { load(desc+32) };
                entries.push(SavedMemory { desc,shift,shared != 0 });
            }
        }
        if shared == 0 { count = entries.len; }
    }
    return count;
}

fn snapshot_resources(slot: u64, restore: bool) -> u64 {
    let image = load(slot+FIBERS);
    let frame = load(slot+FRAME);
    if image != 0 && load(image+FIBER_STATE) == FIBER_PARKED {
        let op = if restore { "restore" } else { "capture" };
        return error(str("cannot ",op," StoreSnapshot while live suspended stack-switching continuation fibers exist"));
    }
    if load(frame+464) != 0 { return error(UNSUPPORTED); }
    return 0;
}

fn snapshot_module(slot: u64, m: wdec::Module&, meta: waot::StoreMeta&, code: waot::StoreCode&) -> bool {
    let mod = load(slot+MODULE);
    var raw: u8[>..] = [];
    raw.resize(load(mod+RAW_SIZE) as i64,0);
    copy_in(load(mod+IMAGE)+load(mod+RAW_START),raw);
    if !descriptor(mod,raw,m,meta,code) { return false; }
    if m.imports.len == 0 { return true; }
    let bindings = load(slot+BINDINGS);
    return bindings != 0 && m.imported_funcs == m.imports.len && load(bindings) == m.imported_funcs;
}

fn has_references(slot: u64) -> bool {
    let frame = load(slot+FRAME);
    return load(slot+BINDINGS) != 0 || load(slot+FIBERS) != 0 || load(frame) != 0 || load(frame+(wwasi::CTX as u64)+200) != 0;
}

// Only live element words are roots. Drop flags live in the saved
// context, so a restore can make a previously dropped segment live again.
fn relocate_elements(heap: const HeapImage&, m: const wdec::Module&, meta: const waot::StoreMeta&,
    incoming: const u8[:], buf: u8[:], offsets: u8[>..]&, from_wire: bool) -> const u8[:] {
    let any = wtype::RefType { true,wtype::heap_abstract(wtype::HeapKind.Any) };
    for r in meta.passive {
        let start = r.start as i64;
        let n = r.count as i64;
        if meta.dropped >= 0 && incoming[meta.dropped-256+(r.segment as i64)] != 0 {
            for j in start..start+8*n { buf[j] = 0; }
            continue;
        }
        if from_wire { return "StoreSnapshot cannot verify serialized passive GC element types"; }
        for j in n {
            let at = start+8*j;
            let word = binary::u64le(buf,at);
            if word == 0 || valid_i31(m,any,word) ||
                ((word>>32) == 0x57544933 && (word&1) != 0) { continue; }
            let ptr = heap_word(heap,m,any,word);
            if ptr == 0 { return BAD_REFERENCE; }
            wwasi::put64(buf,at,ptr);
            binary::write_u32le(offsets,at as u32);
        }
    }
    return "";
}

fn capture_references(slot: u64, owner: u32, type_base: u32, heap: HeapImage&, incoming: u8[:],
    elements: u8[>..]&, offsets: u8[>..]&, heap_funcs: u8[>..]&, global_funcs: u8[>..]&, hosts: u8[>..]&, tables: u8[>..]&, tail: u8[>..]&) -> u64 {
    var m = wdec::Module {};
    var meta = waot::StoreMeta {};
    var code = waot::StoreCode {};
    if !snapshot_module(slot,m,meta,code) { return error(UNSUPPORTED); }
    let ctx = load(slot+FRAME)+(wwasi::CTX as u64);
    var problem: u64 = 0;
    var roots: u64[>..] = [];
    for i in m.imported_funcs { binary::write_u32le(hosts,type_base+meta.canon[meta.func_types[i]]); }
    fn capture(fs: wwasi::FiberStore&) -> i64 {
        if meta.gc {
            let frame = load(slot+FRAME);
            if load(frame) != wwasi::gc_base(load(frame+16),load(frame+24),load(frame+48)) {
                // Snapshot staging uses bounded Goose buffers even when the
                // live native heap can grow beyond the embedding wire limit.
                let start = wwasi::gc_base(load(frame+16),load(frame+24),load(frame+48));
                if load(frame) >= start && load(frame)-start > (SNAP_LIMIT as u64) {
                    problem = error("snapshot exceeds embedding buffer limit");
                    return 0;
                }
                let failed = stage_heap(heap,fs,m,meta,code,frame,"",true);
                if failed.len != 0 { problem = error(failed); return 0; }
                roots.append(heap.handles);
            }
            let failed = relocate_globals(heap,m,meta,incoming,offsets);
            if failed.len != 0 { problem = error(failed); return 0; }
        }
        if meta.elem_bytes != 0 {
            var reloc: u8[>..] = [];
            binary::write_u32le(elements,meta.elem_bytes as u32);
            binary::write_u32le(elements,meta.elem_bytes as u32);
            append_native(elements,load(ctx+184),meta.elem_bytes);
            let invalid = relocate_elements(heap,m,meta,incoming,elements[8..],reloc,false);
            if invalid.len != 0 { problem = error(invalid); return 0; }
            binary::write_u32le(elements,(reloc.len/4) as u32);
            elements.append(reloc);
        }
        if heap.functions.len != 0 &&
            !capture_functions(m,meta,ctx,owner,heap.live,0,heap.functions,heap_funcs) { return 1; }
        var globals: FunctionSlot[>..] = [];
        function_globals(m,meta,globals);
        if !capture_functions(m,meta,ctx,owner,incoming,256,globals,global_funcs) { return 1; }
        let table_error = capture_tables(m,meta,ctx,owner,heap,roots,tables);
        if table_error.len != 0 { problem = error(table_error); return 0; }
        let msg = capture_continuations(fs,m,meta,ctx,owner,type_base,heap,roots,tail);
        if msg.len != 0 { problem = error(msg); }
        return 0;
    }
    if read_fibers(load(slot+FIBERS),capture) != 0 { return error(UNSUPPORTED); }
    return problem;
}

export fn wtime_store_capture_snapshot(s: u64, err: u64) -> u64 {
    if err != 0 { save(err,0); }
    if s == 0 { return fail(err,"null wtime_store_t handle"); }
    if !worker_ready(s) { return fail(err,"worker protection key unavailable"); }
    var slots: u64[>..] = [];
    ordered_slots(s,slots);
    var out: u8[>..] = [];
    out.append("WTSN0001");
    binary::write_u32le(out,3);
    binary::write_u32le(out,5);
    out.push(snapshot_arch());
    var heap = HeapImage {};
    var heap_funcs: u8[>..] = [];
    var hosts: u8[>..] = [];
    var instances: u8[>..] = [];
    binary::write_u32le(instances,slots.len as u32);
    var next_type: u32 = 0;
    var cont: u8[>..] = [];
    var tables: u8[>..] = [];
    binary::write_u32le(tables,0);
    var schedulers: i64 = 0;
    for slot,i in slots {
        let unsupported = snapshot_resources(slot,false);
        if unsupported != 0 { return propagate(err,unsupported); }
        if load(slot+FIBERS) != 0 { schedulers += 1; }
        let mod = load(slot+MODULE);
        let ctx = load(mod+DESCRIPTOR+8);
        let count = load(slot+CANON_COUNT) as u32;
        if instances.len > SNAP_LIMIT || ctx < HEADER || ctx+4*(count as u64)+64 > ((SNAP_LIMIT-instances.len) as u64) {
            return fail(err,"unsupported snapshot context size");
        }
        fingerprint(mod,instances);
        binary::write_u32le(instances,count);
        // Keep modules’ local IDs disjoint. The same range identifies
        // residual signatures in the continuation arena.
        for i in count {
            binary::write_u32le(instances,next_type);
            next_type += 1;
        }
        binary::write_u32le(instances,ctx as u32);
        binary::write_u32le(instances,(ctx-HEADER) as u32);
        let start = instances.len;
        append_native(instances,load(slot+FRAME)+(wwasi::CTX as u64)+HEADER,ctx-HEADER);
        var offsets: u8[>..] = [];
        var global_funcs: u8[>..] = [];
        var elements: u8[>..] = [];
        if has_references(slot) {
            if load(slot+BINDINGS) != 0 && slots.len != 1 { return fail(err,UNSUPPORTED); }
            let e = capture_references(slot,i as u32,next_type-count,heap,instances[start..],elements,offsets,heap_funcs,global_funcs,hosts,tables,cont);
            if e != 0 { return propagate(err,e); }
            if heap.live.len != 0 && slots.len != 1 { return fail(err,UNSUPPORTED); }
        }
        binary::write_u32le(instances,(offsets.len/4) as u32);
        instances.append(offsets);
        if global_funcs.len == 0 { binary::write_u32le(instances,0); }
        else { instances.append(global_funcs); }
        if elements.len == 0 { instances.resize(instances.len+12,0); }
        else { instances.append(elements); }
    }
    binary::write_u64le(out,if heap.live.len == 0 { 0 } else { WIRE_BASE });
    binary::write_u32le(out,heap.live.len as u32);
    out.append(heap.live);
    binary::write_u32le(out,heap.cards.len as u32);
    for card in heap.cards { binary::write_u16le(out,card); }
    binary::write_u32le(out,0); // compressed fields need no wire patches
    if heap_funcs.len == 0 { binary::write_u32le(out,0); }
    else { out.append(heap_funcs); }
    out.append(instances);
    var memories: SavedMemory[>..] = [];
    let private_count = memory_order(slots,memories);
    binary::write_u32le(out,private_count as u32);
    var page: u8[4096] = [0;4096];
    for mem,i in memories {
        if i == private_count { binary::write_u32le(out,(memories.len-private_count) as u32); }
        let base = load(mem.desc);
        let size = load(mem.desc+8);
        binary::write_u64le(out,size);
        let at = out.len;
        binary::write_u32le(out,0);
        var count: u32 = 0;
        var offset: u64 = 0;
        while offset < size {
            if size-offset < 4096 {
                page = [0;4096];
                copy_in(base+offset,page[..(size-offset) as i64]);
            } else { copy_in(base+offset,page); }
            if !all_zero(page) {
                if out.len > SNAP_LIMIT-4104 { return fail(err,"snapshot exceeds embedding buffer limit"); }
                binary::write_u64le(out,offset);
                out.append(page);
                count += 1;
            }
            offset += 4096;
        }
        wwasi::put32(out,at,count);
    }
    if private_count == memories.len { binary::write_u32le(out,0); }
    // Empty standalone globals, weak references, ephemerons, extern arena and roots.
    if out.len > SNAP_LIMIT-92-cont.len-tables.len-hosts.len { return fail(err,"snapshot exceeds embedding buffer limit"); }
    out.append(tables);
    binary::write_u32le(out,0);
    binary::write_u32le(out,(hosts.len/4) as u32);
    out.append(hosts);
    if cont.len == 0 { out.resize(out.len+52,0); }
    else {
        // C instances own independent arenas. A nonempty wire arena must
        // have a single owner until cross-instance continuations can link.
        if schedulers != 1 { return fail(err,UNSUPPORTED); }
        out.resize(out.len+44,0);
        out.append(cont);
    }
    var digest: u8[>..] = [];
    wrt::sha256(out,digest);
    out.append(digest);
    return snapshot_handle(out,err,false);
}

export fn wtime_snapshot_delete(handle: u64) { release(handle); }

export fn wtime_snapshot_heap_bytes(handle: u64) -> u64 {
    if handle == 0 { return 0; }
    // The heap length follows the header and source base address.
    return load(handle+8+25)&0xffffffff;
}

export fn wtime_snapshot_to_bytes(handle: u64, out: u64) -> u64 {
    if out != 0 { save(out,0); save(out+8,0); }
    if handle == 0 { return error("null wtime_snapshot_t handle"); }
    if out == 0 { return error("null bytes_out pointer"); }
    let n = load(handle);
    let copy = alloc(n);
    if copy == 0 { return error("failed to allocate snapshot bytes"); }
    native_copy(copy,handle+8,n);
    save(out,copy);
    save(out+8,n);
    return 0;
}

root struct SnapshotIndex {
    heap_len: i64 = 0,
    heap_funcs: i64 = 0,
    hosts: i64 = 0,
    instances: i64[>..] = [],
    elements: i64[>..] = [],
    from_wire: bool = false,
    private_count: i64 = 0,
    memories: i64[>..] = [],
    tables: TableWire[>..] = [],
    continuations: ContSlot[>..] = [],
    free: u32[>..] = [],
}

fn index_snapshot(data: const u8[:], index: SnapshotIndex&) -> u64 {
    let end = data.len;
    if end < 17 { return error("StoreSnapshot bytes too short"); }
    if data[..8] != "WTSN0001" { return error("invalid StoreSnapshot magic"); }
    let version = binary::u32le(data,8);
    let abi = binary::u32le(data,12);
    if version != 3 { return error(str("unsupported StoreSnapshot wire version ",version," (expected 3)")); }
    if abi != 5 { return error(str("StoreSnapshot ABI version mismatch: got ",abi,", expected 5")); }
    let arch: u8 = snapshot_arch();
    if data[16] != arch { return error(str("StoreSnapshot target architecture mismatch: got ",data[16] as u32,", expected ",arch as u32)); }
    if end < 45 { return error(EOF_TEXT); }
    if (data[17]&7) != 0 { return error(INVALID_LAYOUT); }
    let base = binary::u64le(data,17);
    let len = binary::u32le(data,25) as i64;
    if len > SNAP_LIMIT { return error(UNSUPPORTED); }
    if (len&7) != 0 || (len != 0 && base == 0) || base > 0xffffffffffffffff-(len as u64) { return error(INVALID_LAYOUT); }
    index.heap_len = len;
    if end < 45+len { return error(EOF_TEXT); }
    var at = 33+len+2*(binary::u32le(data,29+len) as i64);
    if end-at < 12 { return error(EOF_TEXT); }
    if len == 0 && at != 33 { return error(BAD_CARDS); }
    if binary::u32le(data,at) != 0 { return error(UNSUPPORTED); }
    index.heap_funcs = at+4;
    at = index_functions(data[..end],at+4,8,len);
    if at < 0 { return error(FUNCTION_OFFSET); }
    if end-at < 4 { return error(EOF_TEXT); }
    let count = binary::u32le(data,at);
    if len != 0 && count != 1 { return error(UNSUPPORTED); }
    at += 4;
    let excess = "StoreSnapshot count exceeds remaining payload";
    if (count as i64)*32 > end-at { return error(excess); }
    for i in count {
        if end-at < 36 { return error(EOF_TEXT); }
        index.instances.push(at);
        at += 36+4*(binary::u32le(data,at+32) as i64);
        if end-at < 8 { return error(EOF_TEXT); }
        let ctx = binary::u32le(data,at) as i64;
        let size = binary::u32le(data,at+4) as i64;
        if ctx != size+(HEADER as i64) { return error(INVALID_LAYOUT); }
        at += 8+size;
        if end-at < 20 { return error(EOF_TEXT); }
        at += 4+4*(binary::u32le(data,at) as i64);
        if end-at < 16 { return error(EOF_TEXT); }
        at = index_functions(data[..end],at,256,ctx);
        if at < 0 { return error(FUNCTION_OFFSET); }
        if end-at < 12 { return error(EOF_TEXT); }
        index.elements.push(at);
        let bytes = binary::u32le(data,at);
        if bytes != binary::u32le(data,at+4) || (bytes&7) != 0 { return error(INVALID_LAYOUT); }
        at += 8+(bytes as i64);
        if end-at < 4 { return error(EOF_TEXT); }
        let count = binary::u32le(data,at) as i64;
        at += 4;
        if 4*count > end-at { return error(EOF_TEXT); }
        var prev: i64 = -1;
        for j in count {
            let off = binary::u32le(data,at);
            if off <= prev || off >= bytes || (off&7) != 0 { return error(FUNCTION_OFFSET); }
            prev = off as i64;
            at += 4;
        }
    }
    for group in 2 {
        if end-at < 4 { return error(EOF_TEXT); }
        let memories = binary::u32le(data,at);
        at += 4;
        if (memories as i64)*12 > end-at { return error(excess); }
        for i in memories {
            if end-at < 12 { return error(EOF_TEXT); }
            index.memories.push(at);
            let len = binary::u64le(data,at);
            let pages = binary::u32le(data,at+8);
            at += 12;
            if (pages as i64)*4104 > end-at { return error(excess); }
            var previous: u64 = 0;
            for j in pages {
                let offset = binary::u64le(data,at);
                if offset >= len || (offset&4095) != 0 || (j != 0 && offset <= previous) ||
                    (len-offset < 4096 && !all_zero(data[at+8+((len-offset) as i64)..at+4104])) {
                    return error("StoreSnapshot invalid relocation or page offset");
                }
                previous = offset;
                at += 4104;
            }
        }
        if group == 0 { index.private_count = index.memories.len; }
    }
    if end-at < 64 { return error(EOF_TEXT); }
    let next, msg = index_tables(data[..end],at,index.tables);
    if msg.len != 0 { return error(msg); }
    if end-next < 60 { return error(EOF_TEXT); }
    if binary::u32le(data,next) != 0 { return error(UNSUPPORTED); }
    index.hosts = next+4;
    at = next+8+4*(binary::u32le(data,index.hosts) as i64);
    if end-at < 52 { return error(EOF_TEXT); }
    if !all_zero(data[at..at+44]) { return error(UNSUPPORTED); }
    let invalid = index_continuations(data[..end],at+44,index.continuations,index.free);
    if invalid.len != 0 { return error(invalid); }
    return 0;
}

export fn wtime_snapshot_from_bytes(ptr: u64, n: u64, err: u64) -> u64 {
    if err != 0 { save(err,0); }
    var data: u8[>..] = [];
    let e = read_slice(ptr,n,"bytes",data);
    if e != 0 { return propagate(err,e); }
    let invalid = validate_snapshot_wire(data);
    if invalid != 0 { return propagate(err,invalid); }
    return snapshot_handle(data,err,true);
}

fn validate_snapshot_wire(data: const u8[:]) -> u64 {
    if data.len == 0 { return error("empty store snapshot buffer"); }
    if data.len < 49 { return error("StoreSnapshot bytes too short"); }
    let end = data.len-32;
    var digest: u8[>..] = [];
    wrt::sha256(data[..end],digest);
    if digest != data[end..] { return error("StoreSnapshot SHA-256 checksum mismatch"); }
    var index = SnapshotIndex {};
    return index_snapshot(data[..end],index);
}

// Resolve every function against the destination instance. Only publish
// the private scheduler image once all modules and memories are checked.
fn prepare_references(slot: u64, owner: u32, data: u8[:], index: const SnapshotIndex&,
    heap: HeapImage&, incoming: u8[:], global_pos: i64, tables: TableRestore&, bytes: u8[>..]&) -> u64 {
    var m = wdec::Module {};
    var meta = waot::StoreMeta {};
    var code = waot::StoreCode {};
    if !snapshot_module(slot,m,meta,code) { return error(UNSUPPORTED); }
    let ctx = load(slot+FRAME)+(wwasi::CTX as u64);
    var problem: u64 = 0;
    let types = index.instances[owner]+36;
    for i in m.imported_funcs {
        let local = meta.canon[meta.func_types[i]];
        if binary::u32le(data,index.hosts+4+4*i) != binary::u32le(data,types+4*local) {
            return error("StoreSnapshot host function signature does not match destination Store");
        }
    }
    fn prepare(fs: wwasi::FiberStore&) -> i64 {
        if !wwasi::fiber_link(fs,m,meta,code,ctx) { return 1; }
        if index.heap_len != 0 {
            if !meta.gc { return 1; }
            let failed = stage_heap(heap,fs,m,meta,code,load(slot+FRAME),data[types..types+4*(meta.canon_count as i64)],false);
            if failed.len != 0 { problem = error(failed); return 0; }
            let cards = 29+index.heap_len;
            if binary::u32le(data,cards) != heap.cards.len { problem = error(BAD_CARDS); return 0; }
            for card,i in heap.cards {
                if binary::u16le(data,cards+4+2*i) != card { problem = error(BAD_CARDS); return 0; }
            }
        }
        var offsets: u8[>..] = [];
        let relocated = relocate_globals(heap,m,meta,incoming,offsets);
        if relocated.len != 0 { problem = error(relocated); return 0; }
        if binary::u32le(data,global_pos) != offsets.len/4 || data[global_pos+4..global_pos+4+offsets.len] != offsets {
            problem = error(INVALID_LAYOUT); return 0;
        }
        var globals: FunctionSlot[>..] = [];
        function_globals(m,meta,globals);
        if !restore_functions(m,meta,ctx,owner,heap.live,0,heap.functions,data,index.heap_funcs) ||
            !restore_functions(m,meta,ctx,owner,incoming,256,globals,data,global_pos+4+offsets.len) {
            problem = error(FUNCTION_MISMATCH); return 0;
        }
        if meta.elem_bytes != 0 {
            let begin = index.elements[owner]+8;
            let stop = begin+(meta.elem_bytes as i64);
            var reloc: u8[>..] = [];
            let invalid = relocate_elements(heap,m,meta,incoming,data[begin..stop],reloc,index.from_wire);
            if invalid.len != 0 { problem = error(invalid); return 0; }
            if binary::u32le(data,stop) != reloc.len/4 || data[stop+4..stop+4+reloc.len] != reloc {
                problem = error(INVALID_LAYOUT); return 0;
            }
        }
        if load(slot+FIBERS) != 0 {
            let msg = restore_continuations(fs,m,meta,ctx,owner,data,index.instances[owner]+36,heap,index.continuations,index.free);
            if msg.len != 0 { problem = error(msg); return 0; }
            fiber_bytes(fs,bytes);
        }
        for key,i in heap.handles {
            let failed = check_cont_word(m,fs,heap.expected[i],key);
            if failed.len != 0 { problem = error(failed); return 0; }
        }
        let invalid = check_reference_globals(fs,m,meta,incoming);
        if invalid.len != 0 { problem = error(invalid); return 0; }
        let msg = prepare_tables(fs,m,meta,ctx,owner,data,heap,index.tables,tables);
        if msg.len != 0 { problem = error(msg); }
        return 0;
    }
    if empty_fibers(prepare) != 0 { return error(UNSUPPORTED); }
    return problem;
}

export fn wtime_store_restore_snapshot(s: u64, handle: u64) -> u64 {
    if s == 0 { return error("null wtime_store_t handle"); }
    if !worker_ready(s) { return error("worker protection key unavailable"); }
    if handle == 0 { return error("null wtime_snapshot_t handle"); }
    var data: u8[>..] = [];
    // The opaque handle owns a private, immutable copy, checksummed at
    // capture or verified on import. Rebuild the layout index and check
    // the destination on every restore, without hashing the payload again.
    append_native(data,handle+8,load(handle)-32);
    var index = SnapshotIndex {};
    index.from_wire = load(handle+8+load(handle)) != 0;
    let e = index_snapshot(data,index);
    if e != 0 { return e; }
    var slots: u64[>..] = [];
    var memories: SavedMemory[>..] = [];
    ordered_slots(s,slots);
    if slots.len != index.instances.len {
        return error(str("StoreSnapshot instance count mismatch: expected ",index.instances.len,", got ",slots.len));
    }
    var heap = HeapImage {};
    heap.src = binary::u64le(data,17);
    heap.live.append(data[29..29+index.heap_len]);
    var tables = TableRestore {};
    var scheduler: u64 = 0;
    var staged: u8[>..] = [];
    // Validate the entire destination layout before mutating any data.
    for slot,i in slots {
        let start = index.instances[i];
        let mod = load(slot+MODULE);
        var digest: u8[>..] = [];
        fingerprint(mod,digest);
        let count = binary::u32le(data,start+32);
        let tail = start+36+4*(count as i64);
        if digest != data[start..start+32] || count != load(slot+CANON_COUNT) ||
            binary::u32le(data,tail) != load(mod+DESCRIPTOR+8) { return error(LAYOUT_MISMATCH); }
        let dest = load(slot+FRAME);
        if (index.heap_len as u64) > load(dest+48) { return error(UNSUPPORTED); }
        let unsupported = snapshot_resources(slot,true);
        if unsupported != 0 { return unsupported; }
        let elem_size = binary::u32le(data,index.elements[i]);
        if elem_size != load(load(slot+FRAME)+(wwasi::CTX as u64)+192) { return error(LAYOUT_MISMATCH); }
        let bindings = load(slot+BINDINGS);
        let host_count = binary::u32le(data,index.hosts);
        if host_count != 0 && slots.len != 1 { return error(UNSUPPORTED); }
        if (if bindings == 0 { 0 } else { load(bindings) }) != host_count { return error(TABLE_COUNT); }
        let image = load(slot+FIBERS);
        let n = binary::u32le(data,tail+4) as i64;
        if has_references(slot) || index.heap_len != 0 || binary::u64le(data,tail+8+n) != 0 {
            let replace = image != 0 && (index.continuations.len != 0 || load(image+FIBER_STATE) != 0);
            if replace && scheduler != 0 { return error(UNSUPPORTED); }
            var bytes: u8[>..] = [];
            let failure = prepare_references(slot,i as u32,data,index,heap,data[tail+8..tail+8+n],tail+8+n,tables,bytes);
            if failure != 0 { return failure; }
            if replace { scheduler = slot+FIBERS; staged.append(bytes); }
        }
    }
    if tables.targets.len != index.tables.len { return error(TABLE_COUNT); }
    if scheduler == 0 && index.continuations.len != 0 { return error(LAYOUT_MISMATCH); }
    if memory_order(slots,memories) != index.private_count || memories.len != index.memories.len {
        return error("StoreSnapshot resource count does not match destination Store");
    }
    for mem,i in memories {
        let size = binary::u64le(data,index.memories[i]);
        let shift = mem.shift;
        let kind = if mem.shared { "shared" } else { "linear" };
        if (size>>shift)<<shift != size {
            return error(str("StoreSnapshot ",kind," memory size is not aligned to destination page size"));
        }
        if mem.shared && size < load(mem.desc+8) {
            return error("StoreSnapshot shared memory is smaller than destination SharedMemory (shared memory cannot shrink)");
        }
        if size > 4294967296 || (size>>shift) > load(mem.desc+16) {
            return error(str("StoreSnapshot ",kind," memory size exceeds destination StoreLimits"));
        }
    }
    // Check every memory before making any growth visible to the guest.
    for mem,i in memories {
        let size = binary::u64le(data,index.memories[i]);
        if size > load(mem.desc+8) && commit_memory(load(mem.desc),size,load(s+WORKER_KEY)) != 0 {
            return error("StoreSnapshot memory size exceeds destination StoreLimits");
        }
    }
    if scheduler != 0 {
        let ptr = alloc(staged.len as u64);
        if ptr == 0 { return error("failed to restore continuation storage"); }
        copy_out(ptr,staged);
        release(load(scheduler));
        save(scheduler,ptr);
    }
    publish_tables(tables);
    for slot,i in slots {
        let frame = load(slot+FRAME);
        if load(frame) != 0 {
            let cap = load(frame+48);
            let base = wwasi::gc_base(load(frame+16),load(frame+24),cap);
            save(frame+8,base+wwasi::gc_capacity(load(frame+8)-base,heap.live.len as u64,cap));
            if heap.live.len != 0 { copy_out(base,heap.live); }
            save(frame,base+(heap.live.len as u64));
        }
        let elems = index.elements[i];
        let size = binary::u32le(data,elems) as i64;
        if size > 0 { copy_out(load(frame+(wwasi::CTX as u64)+184),data[elems+8..elems+8+size]); }
        let start = index.instances[i];
        let tail = start+44+4*(load(slot+CANON_COUNT) as i64);
        let n = binary::u32le(data,tail-4) as i64;
        if n > 0 { copy_out(load(slot+FRAME)+(wwasi::CTX as u64)+HEADER,data[tail..tail+n]); }
    }
    // The C library serializes Store access and owns these anonymous
    // mappings. No other Store can import them through this C interface.
    for mem,i in memories {
        let at = index.memories[i];
        let size = binary::u64le(data,at);
        if size > load(mem.desc+8) { save(mem.desc+8,size); }
        let base = load(mem.desc);
        let pages = binary::u32le(data,at+8);
        // A private anonymous mapping discarded with MADV_DONTNEED
        // reads back as zero, including any pages above the saved size.
        // Fall back to explicit clearing when the kernel declines.
        let len = load(mem.desc+8);
        if len != 0 && advise(base,len,4) != 0 {
            var zero: u8[4096] = [0;4096];
            var cursor: u64 = 0;
            while cursor < len {
                copy_out(base+cursor,zero);
                cursor += 4096;
            }
        }
        for j in pages {
            let page = at+12+4104*j;
            let offset = binary::u64le(data,page);
            copy_out(base+offset,data[page+8..page+4104]);
        }
    }
    return 0;
}
