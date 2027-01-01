namespace wwasi;

import std;
import binary;
import types.types;
import decode.module;
import aot.store_metadata;
import aot.store_layout;
import aot.store_elf;
import wasi.native;

let CTX: i64 = 512;
let STACK_BYTES: i64 = 4194304;

fn put64(frame: u8[:], at: i64, v: u64) {
    for k in 8 { frame[at+k] = (v >> (8*k)) as! u8; }
}

// The Store ABI passes packed machine words across a suspension. Each
// context has its own continuation type indices, but tags are Store-wide.
struct FiberType {
    ctx: u64,
    index: u32,
    entry: u64,
    args: i64,
    results: i64,
    refs: wtype::Span,
}

struct FiberTag {
    words: i64,
    offsets: i64,
    bytes: i64,
}

struct Fiber {
    // Parked entry frames borrow their stack. Only children own a mapping.
    owns_mapping: bool = false,
    parent: i64 = -1,
    floor: u64 = 0,
    top: u64 = 0,
    saved: u64 = 0,
    payload: u64 = 0,
    words: i64 = 0,
    handlers: i64 = 0,
    results: i64 = 0,
    state: u64[10] = [0;10],
}

// A handle owns either a fresh function or the entire chain from
// inner to outer, inclusive. Rebinding always invalidates the old handle.
struct FiberHandle {
    key: u64 = 0,
    generation: u32 = 0,
    next_free: u64 = 0,
    residual: i64 = -1, // continuation signature after all binds
    func: u64 = 0,
    sig: i64 = -1,
    inner: i64 = -1,
    outer: i64 = -1,
    bound: wtype::Span = wtype::Span {},
}

// Copy this handle to each worker's local pool. Only the owner closes
// the descriptor after joining all workers. The mappings stay local.
struct StackBudget {
    fd: i64 = -1,
    limit: i64 = -1,
}

fn open_stack_budget(limit: i64) -> StackBudget {
    if limit < 0 || limit > 0xffffffff { return StackBudget { -1,0 }; }
    return StackBudget { native_pool(-1,limit),limit };
}

fn close_stack_budget(budget: StackBudget&) -> bool {
    if budget.fd < 0 || close_native_pool(budget.fd) != 0 { return false; }
    budget.fd = -1;
    return true;
}

// Synchronous entry frames are borrowed. Async roots and separate
// continuation stacks each hold one slot until unwind or teardown.
struct FiberPool {
    budget: StackBudget = StackBudget {},
    failed: bool = false,
    active: i64 = 0,
    denied_limit: i64 = -1,
    limit: i64 = -1,
    bytes: i64 = 2097152,
    max_warm: i64 = 100,
    keep_resident: i64 = 0,
    warm: i64 = 0,
    head: u64 = 0,
}

// A nonnegative result identifies the exhausted limit. A broken
// descriptor must never silently turn a shared pool into a local one.
fn claim_stack(pool: FiberPool&) -> i64 {
    if pool.failed { return -2; }
    if pool.limit >= 0 && pool.active >= pool.limit { return pool.limit; }
    if pool.budget.limit >= 0 {
        if pool.budget.fd < 0 { return -2; }
        let rc = native_pool(pool.budget.fd,0);
        if rc == -11 { return pool.budget.limit; }
        if rc != 0 { pool.failed = true; return -2; }
    }
    pool.active += 1;
    return -1;
}

fn unclaim_stack(pool: FiberPool&) {
    pool.active -= 1;
    if pool.budget.limit >= 0 && native_pool(pool.budget.fd,1) != 0 { pool.failed = true; }
}

struct FiberStore {
    types: FiberType[>..]&,
    tags: FiberTag[>..]&,
    offsets: i32[>..]&,
    stacks: Fiber[>..]&,
    handles: FiberHandle[>..]&,
    free_head: u64&,
    bound: u8[>..]&,
    pool: FiberPool&,
    frame_offsets: i64[>..]&,
    shared: FiberPool&?,
}

fn fiber_words(m: const wdec::Module&, at: i64, n: i64) -> i64 {
    var count = n;
    for i in n { if m.val_types[at+i].kind == wtype::ValKind.V128 { count += 1; } }
    return count;
}

fn fiber_matches(m: const wdec::Module&, at: i64, n: i64, codes: wtype::Span) -> bool {
    if n != codes.end-codes.start { return false; }
    for i in n {
        if m.bytes[codes.start+i] != waot::store_machine_type(waot::store_value_type(m.val_types[at+i])) { return false; }
    }
    return true;
}

fn fiber_tag(fs: FiberStore&, m: const wdec::Module&, ty: wtype::SubTypeRec) {
    let first = fs.offsets.len;
    var offsets: i32[>..] = [];
    let size = waot::store_payload(m,ty,offsets);
    // Expand each vector to two slots after computing ABI alignment.
    for i in ty.len1 {
        let at = offsets[i];
        fs.offsets.push(at);
        if m.val_types[ty.start1+i].kind == wtype::ValKind.V128 { fs.offsets.push(at+8); }
    }
    fs.tags.push(FiberTag { fs.offsets.len-first,first,size });
}

fn fiber_link(fs: FiberStore&, m: const wdec::Module&, meta: const waot::StoreMeta&, code: const waot::StoreCode&, ctx: u64) -> bool {
    for tag in m.tags { fiber_tag(fs,m,m.subtypes[tag.function]); }
    return fiber_link_types(fs,m,meta,code,ctx);
}

fn fiber_link_types(fs: FiberStore&, m: const wdec::Module&, meta: const waot::StoreMeta&, code: const waot::StoreCode&, ctx: u64) -> bool {
    for ty,i in m.subtypes {
        if ty.comp_kind != wtype::CompositeKind.Cont { continue; }
        if ty.cont_func >= m.subtypes.len { return false; }
        let ft = m.subtypes[ty.cont_func];
        if ft.comp_kind != wtype::CompositeKind.Func { return false; }
        var entry: u64 = 0;
        for sig,j in meta.export_sigs {
            if fiber_matches(m,ft.start1,ft.len1,sig.params) && fiber_matches(m,ft.start2,ft.len2,sig.results) {
                entry = code.exports[j];
                break;
            }
        }
        // Bound prefixes use the packed register layout, unlike tags.
        let first = fs.offsets.len;
        var words: i64 = 0;
        for j in ft.start1..ft.start1+ft.len1 {
            let kind = m.val_types[j].kind;
            if kind == wtype::ValKind.Ref { fs.offsets.push((8*words) as i32); }
            words += if kind == wtype::ValKind.V128 { 2 } else { 1 };
        }
        fs.types.push(FiberType { ctx,i as u32,entry,words,fiber_words(m,ft.start2,ft.len2),wtype::Span { first,fs.offsets.len } });
    }
    return true;
}

fn fiber_type(fs: const FiberStore&, ctx: u64, index: u32) -> i64 {
    for sig,i in fs.types { if sig.ctx == ctx && sig.index == index { return i; } }
    return -1;
}

let FIBER_BUFFERS: i64 = 131072+160;
let FIBER_LIMIT: u64 = 0x7fff0013;
let FIBER_NULL: u64 = 0x7fff0010;
let FIBER_CONSUMED: u64 = 0x7fff0011;
let FIBER_UNHANDLED: u64 = 0x7fff0012;

fn fiber_slot(fs: FiberStore&, fiber: Fiber) -> i64 {
    for slot,i in fs.stacks {
        if slot.floor == 0 { fs.stacks[i] = fiber; return i; }
    }
    fs.stacks.push(fiber);
    return fs.stacks.len-1;
}

// Keep the free list in the first two words of the unused mappings.
// All pages, including the argument and result buffers, are scrubbed
// on return. Erase the two bookkeeping words before guest entry.
fn take_warm_stack(pool: FiberPool&, size: i64) -> i64 {
    while pool.head != 0 {
        let base = pool.head as i64;
        var link: u8[16] = [0;16];
        if native_store_sync_page(link,base,0) != 0 { return -1; }
        pool.head = binary::u64le(link,0);
        pool.warm -= 1;
        let stored = binary::u64le(link,8) as i64;
        if stored == size {
            var zero: u8[16] = [0;16];
            if native_store_sync_page(zero,base,1) == 0 { return base; }
        }
        let _ = native_store_release(base,stored);
    }
    return 0;
}

// Discard cold anonymous pages and zero retained pages in place. The
// stack grows down from the transfer buffers. Never retain those buffers.
fn scrub_mapping(base: i64, size: i64, requested: i64, stack: bool) -> bool {
    if requested <= 0 { return native_store_discard(base,size) == 0; }
    let usable = if stack { size-FIBER_BUFFERS } else { size };
    let keep = if requested > (usable& -4096) { usable } else { (requested+4095)& -4096 };
    let start = if stack { usable-keep } else { 0 };
    if start > 0 && native_store_discard(base,start) != 0 { return false; }
    let end = start+keep;
    if end < size && native_store_discard(base+end,size-end) != 0 { return false; }
    var zero: u8[4096] = [0;4096];
    var offset = start;
    while offset < end {
        let n = if end-offset < zero.len { end-offset } else { zero.len };
        if native_store_sync_page(zero[..n],base+offset,1) != 0 { return false; }
        offset += n;
    }
    return true;
}

fn fiber_release(pool: FiberPool&, stack: Fiber) {
    let base = stack.floor as i64;
    let size = ((stack.top-stack.floor) as i64)+FIBER_BUFFERS;
    unclaim_stack(pool);
    if pool.limit >= 0 && pool.warm < pool.limit && pool.warm < pool.max_warm &&
        scrub_mapping(base,size,pool.keep_resident,true) {
        var link: u8[16] = [0;16];
        put64(link,0,pool.head);
        put64(link,8,size as u64);
        if native_store_sync_page(link,base,1) == 0 {
            pool.head = stack.floor;
            pool.warm += 1;
            return;
        }
    }
    let _ = native_store_release(base,size);
}

// Shared pools own the mappings. Each Store also tracks its own live
// count so a stricter local cap still applies when capacity is available.
fn return_stack(fs: FiberStore&, stack: Fiber) {
    var shared = fs.shared;
    if shared {
        unclaim_stack(fs.pool);
        fiber_release(shared,stack);
    } else {
        fiber_release(fs.pool,stack);
    }
}

fn release_fibers(fs: FiberStore&) {
    for stack,i in fs.stacks {
        if stack.owns_mapping { return_stack(fs,stack); fs.stacks[i] = Fiber {}; }
    }
}

// StoreSnapshot V3 records the generation and last type even for
// consumed handles. Reuse slots in LIFO order and retire on overflow.
fn fiber_vacate(fs: FiberStore&, slot: i64) {
    let h = fs.handles[slot];
    fs.handles[slot] = FiberHandle { generation: h.generation,residual: h.residual, .. };
    if h.generation != 0xffffffff {
        fs.handles[slot].next_free = fs.free_head;
        fs.free_head = (slot+1) as u64;
    }
}

fn fiber_insert(fs: FiberStore&, value: FiberHandle) -> u64 {
    var slot = fs.handles.len;
    var generation: u32 = 1;
    if fs.free_head == 0 { fs.handles.push(value); }
    else {
        slot = (fs.free_head as i64)-1;
        fs.free_head = fs.handles[slot].next_free;
        generation = fs.handles[slot].generation+1;
        fs.handles[slot] = value;
    }
    let key = ((generation as u64)<<32)|((slot+1) as u64);
    fs.handles[slot].generation = generation;
    fs.handles[slot].key = key;
    return key;
}

// A bound prefix belongs to exactly one handle. Remove it when consumed,
// so repeatedly binding a live continuation needs space only for live
// arguments. In the common case the prefix is already at the end.
fn fiber_consume(fs: FiberStore&, slot: i64) {
    let span = fs.handles[slot].bound;
    fiber_vacate(fs,slot);
    let n = span.end-span.start;
    if n == 0 { return; }
    if span.end < fs.bound.len {
        for i in span.end..fs.bound.len { fs.bound[i-n] = fs.bound[i]; }
        for item,i in fs.handles {
            if item.bound.start >= span.end {
                fs.handles[i].bound.start -= n;
                fs.handles[i].bound.end -= n;
            }
        }
    }
    fs.bound.resize(fs.bound.len-n,0);
}

// Save only stack-local fields. The heap, exception slabs, fuel and
// interrupt state remain shared across all fibers in this invocation.
let FIBER_FIELDS: i64[10] = [64,72,192,200,208,296,304,312,320,328];

fn fiber_park(f: const u8[:]) -> Fiber {
    var stack = Fiber { floor: binary::u64le(f,CTX+40),top: binary::u64le(f,288),
        saved: binary::u64le(f,256),payload: binary::u64le(f,488),words: binary::u64le(f,496) as! i64, .. };
    for off,i in FIBER_FIELDS { stack.state[i] = binary::u64le(f,off); }
    return stack;
}

fn fiber_restore(frames: u8[:], begin: i64, end: i64, stack: Fiber, response: u64, offsets: const i64[:]) {
    let f = frames[begin..end];
    for off,i in FIBER_FIELDS { put64(f,off,stack.state[i]); }
    put64(f,256,stack.saved);
    put64(f,288,stack.top);
    put64(f,336,response);
    let base = binary::u64le(f,CTX+144);
    // Rebind every published peer which currently uses this stack.
    // Single-module hosts have no peer directory.
    put64(f,CTX+40,stack.floor);
    for pos,i in offsets {
        if i+1 == offsets.len { break; }
        let ctx = pos+CTX;
        if binary::u64le(frames,ctx+144) == base { put64(frames,ctx+40,stack.floor); }
    }
    // A suspended call may have been started by a different module.
    var address: u8[8] = [0;8];
    put64(address,0,base);
    let _ = native_store_sync_page(address,(stack.top-8) as i64,1);
}

fn fiber_data(stack: Fiber, data: u8[>..]&) -> bool {
    if stack.words <= 0 || stack.words > 8192 || stack.payload < stack.floor ||
        stack.payload > stack.top || stack.top-stack.payload < (8*stack.words) as u64 { return false; }
    data.resize(8*stack.words,0);
    return native_store_sync_page(data,stack.payload as i64,0) == 0;
}

fn fiber_reply(stack: Fiber, data: u8[:]) -> bool {
    if data.len == 0 { return true; }
    if data.len > 8*(stack.words-1) { return false; }
    return native_store_sync_page(data,(stack.payload+8) as i64,1) == 0;
}

fn fiber_handle(stack: Fiber, key: u64) -> u64 {
    var out: u8[8] = [0;8];
    put64(out,0,key);
    if !fiber_reply(stack,out) { return 1; }
    return 0;
}

// A fresh continuation enters the ordinary export trampoline on its
// own stack. Both argument and return buffers live past a suspension.
fn fiber_start(fs: FiberStore&, h: FiberHandle, parent: i64, args: u8[:], current: i64&) -> u64 {
    let sig = fs.types[h.sig];
    if sig.entry == 0 || args.len != sig.args*8 || args.len > 65536 || sig.results > 8192 { return 1; }
    var record: u8[24] = [0;24];
    if native_store_sync_page(record,h.func as i64,0) != 0 { return 1; }
    var shared = fs.shared;
    let bytes = fs.pool.bytes;
    if bytes < 0 || bytes > 0x7fffffffffffffff-FIBER_BUFFERS-4095 { return 12; }
    let size = if bytes < 65536 { 65536 } else { (bytes+4095)& -4096 };
    let local = claim_stack(fs.pool);
    if local == -2 { return 1; }
    if local >= 0 {
        fs.pool.denied_limit = local;
        return FIBER_LIMIT;
    }
    var base: i64 = 0;
    if shared {
        let denied = claim_stack(shared);
        if denied != -1 {
            unclaim_stack(fs.pool);
            if denied == -2 { return 1; }
            fs.pool.denied_limit = denied;
            return FIBER_LIMIT;
        }
        base = take_warm_stack(shared,size+FIBER_BUFFERS);
    } else { base = take_warm_stack(fs.pool,size+FIBER_BUFFERS); }
    if base == 0 { base = native_store_heap(size+FIBER_BUFFERS); }
    if base <= 0 {
        unclaim_stack(fs.pool);
        if shared { unclaim_stack(shared); }
        return 12;
    }
    let top = base+size;
    if args.len != 0 && native_store_sync_page(args,top,1) != 0 {
        unclaim_stack(fs.pool);
        if shared { unclaim_stack(shared); }
        let _ = native_store_release(base,size+FIBER_BUFFERS);
        return 1;
    }
    var child = Fiber { owns_mapping: true,parent: parent,floor: base as u64,top: top as u64,results: sig.results, .. };
    child.state[5] = sig.entry;
    child.state[6] = binary::u64le(record,8);
    if binary::u32le(record,20) != 0xffffffff {
        // cont.new can refer directly to a host function. Its 32-byte
        // HostFuncCtx stores the Store pointer at +16. The outer export
        // trampoline can additionally read the module field at +144.
        var ctx: u8[160] = [0;160];
        let _ = native_store_sync_page(ctx[..32],child.state[6] as i64,0);
        put64(ctx,144,binary::u64le(ctx,16));
        let _ = native_store_sync_page(ctx,top+131072,1);
        child.state[6] = (top+131072) as u64;
    }
    child.state[7] = binary::u64le(record,0);
    child.state[8] = top as u64;
    child.state[9] = (top+65536) as u64;
    current = fiber_slot(fs,child);
    return 0;
}

fn fiber_finish(fs: FiberStore&, current: i64&, status: i64) -> u64 {
    let child = fs.stacks[current];
    var result = status as u64;
    if status == 0 && child.results != 0 {
        var values: u8[>..] = [];
        values.resize(8*child.results,0);
        if native_store_sync_page(values,(child.top+65536) as i64,0) != 0 ||
            !fiber_reply(fs.stacks[child.parent],values) { result = 1; }
    }
    return_stack(fs,child);
    fs.stacks[current] = Fiber {};
    current = child.parent;
    return result;
}

// Find the nearest matching prompt. A handler for switch cannot catch
// suspend on the same tag, or vice versa.
fn fiber_prompt(fs: const FiberStore&, inner: i64, tag: u64, swap: bool) -> i64,i64 {
    var outer = inner;
    while fs.stacks[outer].parent >= 0 {
        let parent = fs.stacks[outer].parent;
        let stack = fs.stacks[parent];
        var pair: u8[16] = [0;16];
        for i in stack.handlers {
            let at = stack.payload+24+((16*i) as u64);
            if native_store_sync_page(pair,at as i64,0) != 0 { return -1,-1; }
            if binary::u64le(pair,0) == tag && (binary::u64le(pair,8) != 0) == swap { return outer,i; }
        }
        outer = parent;
    }
    return -1,-1;
}

fn fiber_detach(fs: FiberStore&, inner: i64, outer: i64) -> u64 {
    fs.stacks[outer].parent = -1;
    return fiber_insert(fs,FiberHandle { inner: inner,outer: outer, .. });
}

// Build the same exception object as the native throw helper, including
// 16-byte alignment for vector arguments and Store-wide tag identity.
fn fiber_throw(fs: const FiberStore&, f: u8[:], tag: u64, data: const u8[:]) -> u64 {
    if tag >= (fs.tags.len as u64) { return 1; }
    let ty = fs.tags[tag as i64];
    if data.len < ty.words*8 || ty.bytes > 65520 { return 1; }
    // Follow the allocator of the generated code, store_exn_alloc.
    var ptr = binary::u64le(f,472);
    if ptr != 0 {
        var last: u8[4] = [0;4];
        if native_store_sync_page(last,(ptr+4) as i64,0) != 0 { return 1; }
        let size = binary::u32le(last,0);
        if (size&2) == 0 { ptr += (size&0xfffffff0) as u64; }
    }
    if ptr == 0 || ptr+(ty.bytes as u64) > binary::u64le(f,480) {
        let page = native_store_heap(65536);
        if page <= 0 { return 12; }
        let _ = native_store_sync_page(f[464..472],page,1);
        put64(f,464,page as u64);
        put64(f,480,(page+65536) as u64);
        ptr = (page+16) as u64;
    }
    var record: u8[>..] = [];
    record.resize(ty.bytes,0);
    put64(record,0,tag|((ty.bytes as u64)<<32));
    for i in ty.words { put64(record,fs.offsets[ty.offsets+i],binary::u64le(data,i*8)); }
    if native_store_sync_page(record,ptr as i64,1) != 0 { return 1; }
    put64(f,472,ptr);
    var end: u8[8] = [0;8];
    put64(end,0,ptr+(ty.bytes as u64));
    let _ = native_store_sync_page(end,(binary::u64le(f,464)+8) as i64,1);
    put64(f,128,ptr);
    return 255;
}

// Process one ABI 5 callback. Low bits are the trap code. On a handled
// suspension the high word selects a one-based resume handler.
fn fiber_request(fs: FiberStore&, f: u8[:], current: i64&) -> u64 {
    let caller = fs.stacks[current];
    let ctx = binary::u64le(f,264);
    let op = binary::u64le(f,272);
    let operand = binary::u64le(f,280);
    let first = operand as! u32;
    let second = operand>>32;
    var payload: u8[>..] = [];
    if !fiber_data(caller,payload) { return 1; }
    if op == 5 {
        let outer,index = fiber_prompt(fs,current,operand,false);
        if outer < 0 { return FIBER_UNHANDLED; }
        if operand >= (fs.tags.len as u64) { return 1; }
        let bytes = 8*fs.tags[operand as i64].words;
        if bytes+8 > payload.len { return 1; }
        let parent = fs.stacks[outer].parent;
        let key = fiber_detach(fs,current,outer);
        current = parent;
        var reply: u8[>..] = [];
        reply.append(payload[8..8+bytes]);
        binary::write_u64le(reply,key);
        if !fiber_reply(fs.stacks[parent],reply) { return 1; }
        return (index+1) as u64 << 32;
    }
    if payload.len < 16 { return 1; }
    let raw = binary::u64le(payload,8);
    if raw == 0 { return FIBER_NULL; }
    let sig = fiber_type(fs,ctx,first);
    if sig < 0 { return 1; }
    if op == 0 {
        let key = fiber_insert(fs,FiberHandle { func: raw,sig: sig,residual: sig, .. });
        return fiber_handle(caller,key);
    }
    let slot = (raw&0xffffffff) as i64 - 1;
    if slot < 0 || slot >= fs.handles.len || fs.handles[slot].key != raw { return FIBER_CONSUMED; }
    if fs.handles[slot].residual < 0 { fs.handles[slot].residual = sig; }
    var h = fs.handles[slot];
    let count = fs.types[sig].args;
    if op == 1 {
        let dest = fiber_type(fs,ctx,second as u32);
        if dest < 0 { return 1; }
        let bytes = 8*(count-fs.types[dest].args);
        if bytes < 0 || payload.len < 16+bytes { return 1; }
        // A detached suspension acquires its signature on first bind.
        // Later binds extend that same prefix, keeping its original layout.
        if h.sig < 0 { h.sig = sig; }
        var prefix: u8[>..] = [];
        prefix.append(fs.bound[h.bound.start..h.bound.end]);
        fiber_consume(fs,slot);
        h.residual = dest;
        h.bound.start = fs.bound.len;
        fs.bound.append(prefix);
        fs.bound.append(payload[16..16+bytes]);
        h.bound.end = fs.bound.len;
        return fiber_handle(caller,fiber_insert(fs,h));
    }

    var parent = current;
    var args: u8[>..] = [];
    args.append(fs.bound[h.bound.start..h.bound.end]);
    var status: u64 = 0;
    if op == 6 {
        let outer,_ = fiber_prompt(fs,current,second,true);
        if outer < 0 { return FIBER_UNHANDLED; }
        if count == 0 || payload.len < 8+8*count { return 1; }
        parent = fs.stacks[outer].parent;
        args.append(payload[16..8+8*count]);
        binary::write_u64le(args,fiber_detach(fs,current,outer));
        current = parent;
    } else {
        if payload.len < 24 { return 1; }
        let n = binary::u64le(payload,16);
        if n > ((payload.len-24)/16) as u64 { return 1; }
        let at = 24+16*(n as i64);
        fs.stacks[current].handlers = n as i64;
        if op == 2 {
            if at+count*8 > payload.len { return 1; }
            args.append(payload[at..at+count*8]);
        } else if op == 3 {
            status = fiber_throw(fs,f,second,payload[at..]);
            if status != 255 { return status; }
        } else if op == 4 {
            if at+8 > payload.len { return 1; }
            let ptr = binary::u64le(payload,at);
            if ptr == 0 { return FIBER_NULL; }
            put64(f,128,ptr);
            status = 255;
        } else { return 1; }
    }
    fiber_consume(fs,slot);
    if h.func != 0 {
        // Throwing into an unstarted function skips the function body.
        if status != 0 { return status; }
        return fiber_start(fs,h,parent,args,current);
    }
    if status == 0 && !fiber_reply(fs.stacks[h.inner],args) { return 1; }
    fs.stacks[h.outer].parent = parent;
    current = h.inner;
    return status;
}

// Both the trusted runner and the C embedding library use the same
// transitions. Only the frame header through CTX+151 is needed here.
fn fiber_transition(fibers: FiberStore&, frames: u8[>..]&, begin: i64, end: i64,
    root: i64&, current: i64&, result: i64) -> i64 {
    var response: u64 = 0;
    if result == -3 {
        var parked = fiber_park(frames[begin..end]);
        if current < 0 {
            root = fiber_slot(fibers,parked);
            current = root;
        } else {
            parked.owns_mapping = fibers.stacks[current].owns_mapping;
            parked.parent = fibers.stacks[current].parent;
            parked.results = fibers.stacks[current].results;
            fibers.stacks[current] = parked;
        }
        response = fiber_request(fibers,frames[begin..end],current);
    } else {
        response = fiber_finish(fibers,current,result);
    }
    let next = fibers.stacks[current];
    fiber_restore(frames,begin,end,next,response,fibers.frame_offsets);
    return if next.saved == 0 { 0 } else { 1 };
}

// A detached handle owns a disjoint chain. Repack the live bound
// prefixes in one pass so releasing many handles is linear.
fn fiber_sweep(fs: FiberStore&, marked: const bool[:]) {
    var bound: u8[>..] = [];
    for h,i in fs.handles {
        if h.key == 0 { continue; }
        if marked[i] {
            let span = h.bound;
            fs.handles[i].bound.start = bound.len;
            bound.append(fs.bound[span.start..span.end]);
            fs.handles[i].bound.end = bound.len;
            continue;
        }
        var id = h.inner;
        while id >= 0 {
            let stack = fs.stacks[id];
            return_stack(fs,stack);
            fs.stacks[id] = Fiber {};
            if id == h.outer { break; }
            id = stack.parent;
        }
        fiber_vacate(fs,i);
    }
    fs.bound.clear();
    fs.bound.append(bound);
}
