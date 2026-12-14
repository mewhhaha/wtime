namespace wcapi;

import std;
import binary;
import decode.module;
import aot.store_metadata;
import aot.store_elf;
import wasi.store_cont;
import c_api.native;

// A C Store outlives the Goose activation that created it. Keep the
// scheduler's flat arrays in private, slot-owned storage between calls.
// These images contain native pointers and never enter a public snapshot.
fn fiber_image(ptr: u64, fs: const wwasi::FiberStore&) -> bool {
    var bytes: u8[>..] = [];
    bytes.resize(64,0);
    wwasi::put64(bytes,8,fs.generation);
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
    var generation: u64 = 0;
    var bound: u8[>..] = [];
    var fs = wwasi::FiberStore { types,tags,offsets,stacks,handles,generation,bound };
    return Drive(fs);
}

fn init_fibers(ptr: u64, m: const wdec::Module&, meta: const waot::StoreMeta&, code: const waot::StoreCode&, ctx: u64) -> bool {
    fn init(fs: wwasi::FiberStore&) -> i64 {
        return if wwasi::fiber_link(fs,m,meta,code,ctx) && fiber_image(ptr,fs) { 0 } else { 1 };
    }
    return empty_fibers(init) == 0;
}

fn drop_fibers(image: u64) {
    if image == 0 { return; }
    var bytes: u8[>..] = [];
    bytes.resize((load(image+16)-64) as i64,0);
    copy_in(image+64,bytes);
    let stacks,ok = from_bytes<wwasi::Fiber[>..]>(bytes);
    if ok {
        for stack in stacks {
            if stack.floor != 0 { let _ = unmap(stack.floor,wwasi::FIBER_RESERVE as u64); }
        }
    }
    release(image);
}

fn with_fibers<Drive>(ptr: u64) -> i64 {
    let image = load(ptr);
    if image == 0 { return empty_fibers(Drive); }
    var data: u8[>..] = [];
    data.resize(load(image) as i64,0);
    copy_in(image,data);
    var generation = load(image+8);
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
    var fs = wwasi::FiberStore { types,tags,offsets,stacks,handles,generation,bound };
    let status = Drive(fs);
    if !fiber_image(ptr,fs) {
        release(image);
        save(ptr,0);
        wwasi::release_fibers(fs);
        return 12;
    }
    return status;
}
