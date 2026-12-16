namespace wcapi;

import std;
import binary;
import decode.module;
import aot.store_metadata;
import aot.store_elf;
import wasi.store_cont;
import c_api.native;
import c_api.layout;
import c_api.handles;

// A C Store outlives the Goose activation that created it. Keep the
// scheduler's flat arrays in private, slot-owned storage between calls.
// These images contain native pointers and never enter a public snapshot.
let FIBER_STATE: u64 = 56;
let FIBER_READY: u64 = 1;
let FIBER_PARKED: u64 = 2;

fn fiber_bytes(fs: const wwasi::FiberStore&, bytes: u8[>..]&) {
    bytes.resize(64,0);
    wwasi::put64(bytes,8,fs.free_head);
    for handle in fs.handles {
        if handle.key == 0 { continue; }
        if handle.inner >= 0 {
            wwasi::put64(bytes,FIBER_STATE as i64,FIBER_PARKED);
            break;
        }
        wwasi::put64(bytes,FIBER_STATE as i64,FIBER_READY);
    }
    to_bytes(fs.stacks,bytes);
    wwasi::put64(bytes,16,bytes.len as u64);
    to_bytes(fs.handles,bytes);
    wwasi::put64(bytes,24,bytes.len as u64);
    to_bytes(fs.types,bytes);
    wwasi::put64(bytes,32,bytes.len as u64);
    to_bytes(fs.tags,bytes);
    wwasi::put64(bytes,40,bytes.len as u64);
    to_bytes(fs.offsets,bytes);
    wwasi::put64(bytes,48,bytes.len as u64);
    bytes.append(fs.bound);
    wwasi::put64(bytes,0,bytes.len as u64);
}

fn fiber_image(ptr: u64, fs: const wwasi::FiberStore&) -> bool {
    var bytes: u8[>..] = [];
    fiber_bytes(fs,bytes);
    let next = alloc(bytes.len as u64);
    if next == 0 { return false; }
    copy_out(next,bytes);
    release(load(ptr));
    save(ptr,next);
    return true;
}

fn empty_fibers<Drive>() -> i64 {
    var types: wwasi::FiberType[>..] = [];
    var tags: wwasi::FiberTag[>..] = [];
    var offsets: i32[>..] = [];
    var stacks: wwasi::Fiber[>..] = [];
    var handles: wwasi::FiberHandle[>..] = [];
    var free_head: u64 = 0;
    var bound: u8[>..] = [];
    var frame_offsets: i64[>..] = [];
    var pool = wwasi::FiberPool {};
    var fs = wwasi::FiberStore { types,tags,offsets,stacks,handles,free_head,bound,pool,frame_offsets,null };
    return Drive(fs);
}

fn init_fibers(ptr: u64, m: const wdec::Module&, meta: const waot::StoreMeta&, code: const waot::StoreCode&, ctx: u64) -> bool {
    fn init(fs: wwasi::FiberStore&) -> i64 {
        return if wwasi::fiber_link(fs,m,meta,code,ctx) && fiber_image(ptr,fs) { 0 } else { 1 };
    }
    return empty_fibers(init) == 0;
}

fn read_stack_pool(eng: u64, pool: wwasi::FiberPool&) {
    pool.bytes = load(eng+CONT_STACK) as! i64;
    if load(eng+POOL) != 0 { pool.limit = load(eng+POOL_LIMIT) as i64; }
    pool.active = load(eng+ACTIVE_STACKS) as i64;
    pool.head = load(eng+WARM_STACKS);
    pool.warm = load(eng+WARM_STACK_COUNT) as i64;
}

fn write_stack_pool(eng: u64, pool: const wwasi::FiberPool&) {
    save(eng+ACTIVE_STACKS,pool.active as u64);
    save(eng+WARM_STACKS,pool.head);
    save(eng+WARM_STACK_COUNT,pool.warm as u64);
}

fn drop_fibers(image: u64, eng: u64) {
    if image == 0 { return; }
    var bytes: u8[>..] = [];
    bytes.resize((load(image+16)-64) as i64,0);
    copy_in(image+64,bytes);
    let stacks,ok = from_bytes<wwasi::Fiber[>..]>(bytes);
    if ok {
        var pool = wwasi::FiberPool {};
        read_stack_pool(eng,pool);
        for stack in stacks {
            if stack.owns_mapping { wwasi::fiber_release(pool,stack); }
        }
        write_stack_pool(eng,pool);
    }
    release(image);
}

fn read_fibers<Drive>(image: u64) -> i64 {
    if image == 0 { return empty_fibers(Drive); }
    var data: u8[>..] = [];
    data.resize(load(image) as i64,0);
    copy_in(image,data);
    var free_head = load(image+8);
    let handles_at = load(image+16) as i64;
    let types_at = load(image+24) as i64;
    let tags_at = load(image+32) as i64;
    let offsets_at = load(image+40) as i64;
    let bound_at = load(image+48) as i64;
    var stacks,ok1 = from_bytes<wwasi::Fiber[>..]>(data[64..handles_at]);
    var handles,ok2 = from_bytes<wwasi::FiberHandle[>..]>(data[handles_at..types_at]);
    var types,ok3 = from_bytes<wwasi::FiberType[>..]>(data[types_at..tags_at]);
    var tags,ok4 = from_bytes<wwasi::FiberTag[>..]>(data[tags_at..offsets_at]);
    var offsets,ok5 = from_bytes<i32[>..]>(data[offsets_at..bound_at]);
    if !ok1 || !ok2 || !ok3 || !ok4 || !ok5 { return 1; }
    var bound: u8[>..] = [];
    bound.append(data[bound_at..]);
    var frame_offsets: i64[>..] = [];
    var pool = wwasi::FiberPool {};
    var fs = wwasi::FiberStore { types,tags,offsets,stacks,handles,free_head,bound,pool,frame_offsets,null };
    return Drive(fs);
}

fn with_fibers<Drive>(ptr: u64, eng: u64) -> i64 {
    let image = load(ptr);
    if image == 0 { return empty_fibers(Drive); }
    fn persist(fs: wwasi::FiberStore&) -> i64 {
        let status = Drive(fs);
        if fiber_image(ptr,fs) { return status; }
        release(image);
        save(ptr,0);
        read_stack_pool(eng,fs.pool);
        wwasi::release_fibers(fs);
        write_stack_pool(eng,fs.pool);
        return 12;
    }
    return read_fibers(image,persist);
}
