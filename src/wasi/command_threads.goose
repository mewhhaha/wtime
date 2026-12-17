namespace wwasi;

import std;
import os;
import binary;
import types.error;
import types.types;
import decode.module;
import runtime.store;
import runtime.module_workers;
import runtime.view_io;
import aot.store_metadata;
import wasi.preview1;
import wasi.clock;
import wasi.errors;
import wasi.native;
import wasi.thread_ids;
import wasi.preview1_files;
import wasi.store_machine;

// The process owns the group's pinned block until the last worker joins.
// Bytes 0 and 8 count live children and issued IDs. Bytes 16..40 are the
// native atomic wait queue. The ID lock, array address and capacity use
// bytes 40..64. Imported memory bases follow at offset 64.
const COMMAND_HEADER: i64 = 64;
const COMMAND_JOB: i64 = 0x57415349;

struct CommandLane {
    preview1_only: bool = false,
    group: i64 = 0,
    limit: u64 = 64,
    explicit_limit: bool = false,
    descriptors: i64 = 0,
    image: i64 = 0,
    length: i64 = 0,
    tid: u32 = 0,
    argument: u32 = 0,
    pending: i64 = 0,
}

struct CommandRequest {
    lane: CommandLane,
    limits: wrt::ExecutionLimits,
}

struct CommandFile {
    id: u32,
    file: P1File,
}

fn thread_imports(eng: wrt::Engine&, s: wrt::Store&, m: const wdec::Module&, meta: const waot::StoreMeta&,
    lane: CommandLane, error: u8[>..]&) -> bool {
    if lane.image == 0 && !lane.explicit_limit { return true; }
    error.clear();
    error.append("failed to register wasi:threads imports: ");
    for ex in m.exports {
        if wdec::mod_slice(m,ex.name) != "wasi_thread_start" { continue; }
        if ex.kind != wtype::ExternalKind.Func {
            error.append("export 'wasi_thread_start' must be a function");
            return false;
        }
        let ty = m.subtypes[meta.func_types[ex.index]];
        if ty.len1 != 2 || ty.len2 != 0 || m.val_types[ty.start1].kind != wtype::ValKind.I32 ||
            m.val_types[ty.start1+1].kind != wtype::ValKind.I32 {
            error.append("export 'wasi_thread_start' must have signature (i32, i32) -> ()");
            return false;
        }
        let p: wtype::ValType[1] = [wtype::vt_i32()];
        let e = wrt::store_add_host_func(eng,s,"wasi","thread-spawn",wrt::HOST_WASI,WASI_THREAD_SPAWN,p,p);
        if !wtype::err_is_ok(e) { error.append(e.msg); return false; }
        return true;
    }
    if lane.image == 0 { return true; }
    error.append("wasi-threads module does not export function 'wasi_thread_start'");
    return false;
}

// The dense ID array grows with concurrent workers, independent of the
// user-supplied limit. Protect selection, publication and removal together.
fn command_id_lock(group: i64) {
    while wrt::view_atomic(group,40,8,8,0,1) != 0 { sleep_ms(1); }
}

fn grow_command_ids(group: i64, old: i64, cap: u64) -> i64 {
    let size: u64 = if cap == 0 { 16 } else { cap*2 };
    let next = native_store_heap((size*8) as i64);
    if next <= 0 { return 0; }
    for i in cap as i64 {
        let off = (i as u64)*8;
        let id = wrt::view_atomic(old,off,8,0,0,0);
        let _ = wrt::view_atomic(next,off,8,1,id,0);
    }
    if old > 0 { let _ = native_store_release(old,(cap*8) as i64); }
    let _ = wrt::view_atomic(group,48,8,1,next as u64,0);
    let _ = wrt::view_atomic(group,56,8,1,size,0);
    return next;
}

fn reserve_command_id(group: i64, limit: u64, maximum: u64 = THREAD_ID_MAX) -> u32 {
    command_id_lock(group);
    let live = wrt::view_atomic(group,0,8,0,0,0);
    var ids = wrt::view_atomic(group,48,8,0,0,0) as i64;
    let cap = wrt::view_atomic(group,56,8,0,0,0);
    let full = live >= limit || live >= maximum;
    if !full && live == cap { ids = grow_command_ids(group,ids,cap); }
    var id: u64 = 0;
    if !full && ids > 0 {
        let last = wrt::view_atomic(group,8,8,0,0,0);
        id = choose_thread_id(last,live,maximum) { candidate =>
            var found = false;
            for i in live as i64 {
                if wrt::view_atomic(ids,(i as u64)*8,8,0,0,0) == candidate { found = true; break; }
            }
            found
        };
        if id != 0 {
            let _ = wrt::view_atomic(ids,live*8,8,1,id,0);
            let _ = wrt::view_atomic(group,8,8,1,id,0);
            let _ = wrt::view_atomic(group,0,8,1,live+1,0);
        }
    }
    let _ = wrt::view_atomic(group,40,8,1,0,0);
    return id as u32;
}

fn release_command_id(group: i64, id: u32) {
    command_id_lock(group);
    let live = wrt::view_atomic(group,0,8,0,0,0);
    let ids = wrt::view_atomic(group,48,8,0,0,0) as i64;
    for i in live as i64 {
        let off = (i as u64)*8;
        if wrt::view_atomic(ids,off,8,0,0,0) != id { continue; }
        let tail = wrt::view_atomic(ids,(live-1)*8,8,0,0,0);
        let _ = wrt::view_atomic(ids,off,8,1,tail,0);
        let _ = wrt::view_atomic(group,0,8,1,live-1,0);
        break;
    }
    let _ = wrt::view_atomic(group,40,8,1,0,0);
}

fn group_memory(group: i64, i: u64) -> i64 {
    return wrt::view_atomic(group,(COMMAND_HEADER as u64)+8*i,8,0,0,0) as i64;
}

fn release_group(group: i64, n: u32) {
    let ids = wrt::view_atomic(group,48,8,0,0,0) as i64;
    let cap = wrt::view_atomic(group,56,8,0,0,0);
    if ids > 0 { let _ = native_store_release(ids,(cap*8) as i64); }
    for i in n {
        let base = group_memory(group,i);
        if base > 0 { let _ = wrt::view_io(8,base,0,0); }
    }
}

fn bind_command_memories(m: const wdec::Module&, meta: const waot::StoreMeta&, lane: CommandLane,
    s: wrt::Store&, memories: NativeMemory[>..]&, indices: u32[>..]&) -> bool {
    for imp in m.imports {
        if imp.kind != wdec::ImportKindTag.Memory { continue; }
        let mt = imp.mem_type;
        let i = indices.len as u64;
        if !mt.shared || !mt.limits.has_max || lane.group == 0 || i >= 65 { return false; }
        let addr, err = wrt::mem_alloc(s,mt);
        if !wtype::err_is_ok(err) { return false; }
        var base = group_memory(lane.group,i);
        if lane.tid == 0 {
            let bytes = s.mems[addr].byte_len;
            if bytes > 4294967296 { return false; }
            base = wrt::view_io(0,0,bytes as i64,0);
            if base <= 0 { return false; }
            let _ = wrt::view_atomic(lane.group,(COMMAND_HEADER as u64)+8*i,8,1,base as u64,0);
            var max = meta.memory_max[i as i64];
            if max > mt.limits.max { max = mt.limits.max; }
            let cap = (4294967296 as u64) >> mt.page_size_log2;
            if max > cap { max = cap; }
            let flags: i64 = if mt.index_type == wtype::IndexType.I64 { 3 } else { 1 };
            if wrt::view_io(24,base,max as i64,flags) != 0 { return false; }
        }
        if base <= 0 { return false; }
        if s.mems[addr].is_flat0 { s.fast_mem0.clear(); }
        s.mems[addr].is_flat0 = false;
        s.mems[addr].view_base = base;
        s.mems[addr].concurrent = true;
        s.has_concurrent_memory = true;
        if !wrt::sync_view_length(s,addr) { return false; }
        memories.push(NativeMemory { base,-1,0,false,4294967296 });
        indices.push(addr);
    }
    return true;
}

// Arguments, environment and preopen names are immutable. The guest fd
// table is live across spawns, including close, renumber and cursor changes.
fn command_context(data: u8[>..]&, pos: i64&, s: wrt::Store&, files: Preview1Files&) -> bool {
    return wrt::worker_array(data,pos,s.host_args_bytes) && wrt::worker_array(data,pos,s.host_args_starts)
        && wrt::worker_array(data,pos,s.host_args_lens) && wrt::worker_array(data,pos,s.wasi_env)
        && wrt::worker_array(data,pos,s.wasi_env_starts) && wrt::worker_array(data,pos,files.names);
}

// Linux workers share the OS descriptor table (CLONE_FILES). Only the
// root closes the remaining handles, after all descendants have joined.
// Reserve 128 bytes per permitted descriptor, including its guest number.
// The first two words are the lock and the serialized table length.
const COMMAND_FILES_SIZE: i64 = 32 + 4096*128;

fn publish_files(base: i64, files: Preview1Files&) -> bool {
    var entries: CommandFile[>..] = [];
    files.table.each() { id,f => entries.push(CommandFile { id,f }); };
    var data: u8[>..] = [];
    binary::write_u64le(data,files.next);
    var pos: i64 = -1;
    if !wrt::worker_array(data,pos,entries) || data.len > COMMAND_FILES_SIZE-16 { return false; }
    if !transfer_command_data(data,base+16,1) { return false; }
    let _ = wrt::view_atomic(base,8,8,1,data.len as u64,0);
    return true;
}

fn read_files(base: i64, files: Preview1Files&) -> bool {
    let len = wrt::view_atomic(base,8,8,0,0,0);
    var data: u8[>..] = [];
    if len < 16 || len > ((COMMAND_FILES_SIZE-16) as u64) || !copy_command_input(data,base+16,len as i64) { return false; }
    var entries: CommandFile[>..] = [];
    var pos: i64 = 8;
    if !wrt::worker_array(data,pos,entries) { return false; }
    files.table.clear();
    files.initialized = true;
    files.next = binary::u64le(data,0) as u32;
    for entry in entries { let _ = files.table.insert(entry.id,entry.file); }
    return true;
}

fn dispatch_files(base: i64, files: Preview1Files&, s: wrt::Store&, kind: u32, op: u32) -> wtype::Error {
    if base == 0 || kind != wrt::HOST_WASI || op < WASI_FD_CLOSE ||
        (op > WASI_POLL_ONEOFF && op != WASI_FD_TELL && op < 200) {
        return wasi_dispatch_files(files,s,kind,op);
    }
    // Poll may sleep for a clock subscription. Hold the table lock only
    // while resolving a descriptor, never while waiting for the clock.
    if op == WASI_POLL_ONEOFF && s.wasi_memory >= 0 && s.wasi_memory < s.mems.len {
        return poll_with(s,s.wasi_memory as u32) { ev,id =>
            while wrt::view_atomic(base,0,8,8,0,1) != 0 { sleep_ms(1); }
            var event = ev;
            if read_files(base,files) { event = p1_event(files,s,ev,id); }
            else { event.error = ERRNO_IO; }
            let _ = wrt::view_atomic(base,0,8,1,0,0);
            event
        };
    }
    while wrt::view_atomic(base,0,8,8,0,1) != 0 { sleep_ms(1); }
    if !read_files(base,files) {
        let _ = wrt::view_atomic(base,0,8,1,0,0);
        return wtype::err_new(wtype::ErrorKind.Host,"cannot load WASI descriptors");
    }
    let result = wasi_dispatch_files(files,s,kind,op);
    let ok = publish_files(base,files);
    let _ = wrt::view_atomic(base,0,8,1,0,0);
    if !ok { return wtype::err_new(wtype::ErrorKind.Host,"cannot publish WASI descriptors"); }
    return result;
}

fn copy_command_input(out: u8[>..]&, address: i64, size: i64) -> bool {
    if address <= 0 || size <= 0 { return false; }
    out.resize(size,0);
    return transfer_command_data(out,address,0);
}

fn transfer_command_data(out: u8[:], address: i64, write: i64) -> bool {
    let size = out.len;
    var at: i64 = 0;
    while at < size {
        let n = if size-at > 65536 { 65536 } else { size-at };
        if native_store_sync_page(out[at..at+n],address+at,write) != 0 { return false; }
        at += n;
    }
    return true;
}

fn join_children(children: i64[>..]&, all: bool) {
    var live: i64 = 0;
    for i in children.len {
        let control = children[i];
        if all || wrt::view_atomic(control,0,4,0,0,0) == 0 {
            let _ = wrt::view_join(control);
        } else {
            children[live] = control;
            live += 1;
        }
    }
    children.resize(live,0);
}

fn launch_child(lane: CommandLane, id: u32, arg: u32, limits: wrt::ExecutionLimits, files: Preview1Files&,
    s: wrt::Store&, children: i64[>..]&) -> u32 {
    var child = lane;
    child.tid = id;
    child.argument = arg;
    var packet: u8[>..] = [];
    packet.resize(8,0);
    var requests: CommandRequest[>..] = [];
    requests.push(CommandRequest { child,limits });
    var pos: i64 = -1;
    if !wrt::worker_array(packet,pos,requests) || !command_context(packet,pos,s,files) { return 0xffffffff; }
    let address = native_store_frame(packet);
    if address <= 0 { return 0xffffffff; }
    join_children(children,false);
    let control = wrt::view_spawn(COMMAND_JOB,packet.len,address,0);
    if control <= 0 { return 0xffffffff; }
    // A worker publishes readiness only after successful instantiation.
    // Linux clears its TID on exit even when startup fails.
    while wrt::view_atomic(address,0,8,0,0,0) == 0 {
        if wrt::view_atomic(control,0,4,0,0,0) == 0 { break; }
        sleep_ms(1);
    }
    if wrt::view_atomic(address,0,8,0,0,0) == 0 {
        let _ = wrt::view_join(control);
        return 0xffffffff;
    }
    children.push(control);
    return id;
}

fn command_dispatch(lane: CommandLane, limits: wrt::ExecutionLimits, files: Preview1Files&,
    s: wrt::Store&, children: i64[>..]&, kind: u32, op: u32) -> wtype::Error {
    if kind != wrt::HOST_WASI || op != WASI_THREAD_SPAWN { return dispatch_files(lane.descriptors,files,s,kind,op); }
    let arg = wtype::val_as_u32(s.stack.pop());
    var result: u32 = 0xffffffff;
    if lane.group != 0 && lane.image > 0 {
        let id = reserve_command_id(lane.group,lane.limit);
        if id != 0 {
            result = launch_child(lane,id,arg,limits,files,s,children);
            if result == 0xffffffff { release_command_id(lane.group,id); }
        }
    }
    s.stack.push(wtype::val_u32(result));
    return wtype::err_ok();
}
