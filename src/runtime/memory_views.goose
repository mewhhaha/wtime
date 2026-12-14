namespace wrt;

import std;
import types.error;
import types.types;
import types.features;
import runtime.engine;
import runtime.store;
import runtime.host;
import runtime.view_io;

// A reservation belongs to the enclosing host lifetime, so a private
// buffer can be queried after the Store callback returns. Only the
// trusted Linux host linker supplies the mapping operations.
// Remapping a region requires all borrowing workers to have joined.
struct Reservation {
    addr: u32,
    base: i64,
}

struct ViewMapping {
    dst: i64,
    length: i64,
    saved: i64,
    active: bool,
}

root struct MemoryViews {
    private_key: i64 = 0,
    owner: u64 = 0,
    running: bool = false,
    regions: Reservation[>..] = [],
    aliases: ViewMapping[>..] = [],
    workers: i64[>..] = [],
    active_workers: i64 = 0,
}

struct FixedBuffer {
    store: u64 = 0,
    index: i64 = 0,
    generation: i64 = 0,
    length: i64 = 0,
}

struct MemoryAlias {
    store: u64 = 0,
    index: i64 = 0,
}

fn with_view_store<Run>(eng: const Engine&, views: MemoryViews&) -> wtype::Error {
    if views.owner != 0 { return wtype::err_new(wtype::ErrorKind.Host,"memory views already bound"); }
    var s = Store {};
    store_init(s,eng);
    views.owner = s.store_id;
    views.running = true;
    Run(s,views);
    views.running = false;
    return wtype::err_ok();
}

fn create_view_memory(s: Store&, views: MemoryViews&, ty: wtype::MemoryType) -> HostHandle,wtype::Error {
    if !views.running || views.owner != s.store_id || ty.page_size_log2 != 16
        || ty.index_type != wtype::IndexType.I32 || ty.limits.min > 65536
        || (ty.limits.has_max && ty.limits.max > 65536) {
        return HostHandle {},wtype::err_new(wtype::ErrorKind.Host,"expected local memory32 with 64 KiB pages");
    }
    let base = view_io(0,0,(ty.limits.min as i64)*65536,if ty.shared { 0 } else { views.private_key });
    if base <= 0 { return HostHandle {},wtype::err_new(wtype::ErrorKind.Host,"Linux view reservation unavailable"); }
    let h,e = store_create_memory(s,ty);
    if !wtype::err_is_ok(e) { let _ = view_io(8,base,0,0); return h,e; }
    views.regions.push(Reservation { h.addr,base });
    if s.mems[h.addr].is_flat0 { s.fast_mem0.clear(); }
    s.mems[h.addr].is_flat0 = false;
    s.mems[h.addr].view_base = base;
    return h,e;
}

fn view_memory(s: const Store&, h: HostHandle) -> bool {
    return handle_valid(s,h,wtype::ExternalKind.Memory,s.mems.len) && s.mems[h.addr].view_base != 0;
}

fn view_generation(s: const Store&, h: HostHandle) -> i64 {
    if !view_memory(s,h) { return -1; }
    return view_io(2,s.mems[h.addr].view_base,0,0);
}

fn view_exchange_byte(s: Store&, h: HostHandle, offset: u64, b: u8) -> i64 {
    if !view_memory(s,h) || !s.mems[h.addr].ty.shared || offset >= mem_byte_length(s,h.addr) { return -1; }
    return view_io(5,s.mems[h.addr].view_base,offset as i64,b);
}

fn private_buffer_view(s: const Store&, views: const MemoryViews&, h: HostHandle) -> FixedBuffer,wtype::Error {
    if views.owner == s.store_id && view_memory(s,h) && !s.mems[h.addr].ty.shared {
        for region,i in views.regions {
            if h.addr == region.addr && region.base == s.mems[h.addr].view_base {
                return FixedBuffer { s.store_id,i,view_generation(s,h),s.mems[h.addr].byte_len as i64 },wtype::err_ok();
            }
        }
    }
    return FixedBuffer {},wtype::err_new(wtype::ErrorKind.Host,"expected private view memory");
}

fn view_byte_length(views: const MemoryViews&, fixed: FixedBuffer) -> i64 {
    if fixed.store == 0 || fixed.store != views.owner || fixed.index < 0 || fixed.index >= views.regions.len { return -1; }
    let base = views.regions[fixed.index].base;
    if view_io(2,base,0,0) != fixed.generation { return -1; }
    return fixed.length;
}

// Keep offsets checked in the Store before handing an exact destination
// interval to the OS. An existing alias owns that interval until restore.
fn install_view(s: const Store&, views: MemoryViews&, base: i64, arena: HostHandle,
                offset: u64, len: u64) -> MemoryAlias,wtype::Error {
    if views.active_workers != 0 || !views.running || views.owner != s.store_id || !view_memory(s,arena) || !s.mems[arena.addr].ty.shared
        || base == s.mems[arena.addr].view_base || (offset&65535) != 0 || (len&65535) != 0
        || !mem_check_range(s,arena.addr,offset,len) {
        return MemoryAlias {},wtype::err_new(wtype::ErrorKind.Host,"invalid arena extent for Wasm memory view");
    }
    let dst = s.mems[arena.addr].view_base+(offset as i64);
    let n = len as i64;
    var saved: i64 = 0;
    if n > 0 {
        for m in views.aliases {
            if m.active && m.length > 0 && dst < m.dst+m.length && m.dst < dst+n {
                return MemoryAlias {},wtype::err_new(wtype::ErrorKind.Host,"arena range already reserved");
            }
        }
        saved = view_io(6,base,n,dst);
        if saved <= 0 { return MemoryAlias {},wtype::err_new(wtype::ErrorKind.Host,"cannot alias memory pages"); }
    }
    let alias = MemoryAlias { s.store_id,views.aliases.len };
    views.aliases.push(ViewMapping { dst,n,saved,true });
    return alias,wtype::err_ok();
}

fn map_fixed_view(s: const Store&, views: MemoryViews&, source: HostHandle, arena: HostHandle,
                  offset: u64, length: u64) -> MemoryAlias,wtype::Error {
    if !view_memory(s,source) || !s.mems[source.addr].ty.shared || length > mem_byte_length(s,source.addr) {
        return MemoryAlias {},wtype::err_new(wtype::ErrorKind.Host,"invalid shared memory view range");
    }
    return install_view(s,views,s.mems[source.addr].view_base,arena,offset,length);
}

fn map_private_view(s: const Store&, views: MemoryViews&, fixed: FixedBuffer, arena: HostHandle,
                    offset: u64) -> MemoryAlias,wtype::Error {
    let len = view_byte_length(views,fixed);
    if len < 0 { return MemoryAlias {},wtype::err_new(wtype::ErrorKind.Host,"private memory view is detached"); }
    let base = views.regions[fixed.index].base;
    return install_view(s,views,base,arena,offset,len as u64);
}

fn restore_view(views: MemoryViews&, alias: MemoryAlias) -> wtype::Error {
    if views.active_workers != 0 || alias.store != views.owner || alias.index < 0 || alias.index >= views.aliases.len || !views.aliases[alias.index].active {
        return wtype::err_new(wtype::ErrorKind.Host,"foreign or expired memory alias");
    }
    let m = views.aliases[alias.index];
    if m.length != 0 && view_io(7,m.saved,m.length,m.dst) != 0 {
        return wtype::err_new(wtype::ErrorKind.Host,"could not restore reserved arena pages");
    }
    views.aliases[alias.index].active = false;
    return wtype::err_ok();
}

fn close_memory_views(views: MemoryViews&) -> wtype::Error {
    if views.running { return wtype::err_new(wtype::ErrorKind.Host,"memory view Store is still running"); }
    for control,i in views.workers {
        if control != 0 { let _ = cancel_memory_worker(views,MemoryWorker { views.owner,i }); }
    }
    for i in views.workers.len {
        if views.workers[i] != 0 { let _ = join_memory_worker(views,MemoryWorker { views.owner,i }); }
    }
    views.workers.clear();
    for i in views.aliases.len {
        if views.aliases[i].active {
            let e = restore_view(views,MemoryAlias { views.owner,i });
            if !wtype::err_is_ok(e) { return e; }
        }
    }
    views.aliases.clear();
    while views.regions.len > 0 {
        let r = views.regions[views.regions.len-1];
        if view_io(8,r.base,0,0) != 0 { return wtype::err_new(wtype::ErrorKind.Host,"memory view release failed"); }
        let _ = views.regions.pop();
    }
    views.private_key = 0;
    views.owner = 0;
    return wtype::err_ok();
}

// A shared capability is valid within its owner's view scope. Bounds
// checks read the published length even while workers are growing it.
struct ShareableMemory {
    owner: HostHandle = HostHandle {},
}

fn enable_shared_view(s: Store&, h: HostHandle) -> ShareableMemory,wtype::Error {
    let mem = s.mems[h.addr];
    if !mem.concurrent {
        if !sync_memory_usage(s) { return ShareableMemory {},wtype::err_new(wtype::ErrorKind.ResourceLimit,"store memory budget exceeded"); }
        let room = s.limits.max_store_memory_bytes - (s.total_mem_bytes - mem.byte_len);
        let limit: u64 = if room > 4294967296 { 4294967296 } else { room };
        if view_io(10,mem.view_base,limit as i64,0) != 0 {
            return ShareableMemory {},wtype::err_new(wtype::ErrorKind.Host,"cannot activate shared memory");
        }
        let shape: i64 = (mem.ty.page_size_log2 as i64) + (if mem.ty.index_type == wtype::IndexType.I64 { 256 } else { 0 });
        let _ = view_io(16,mem.view_base,0,s.engine_id as! i64);
        let _ = view_io(16,mem.view_base,1,s.store_id as! i64);
        let _ = view_io(16,mem.view_base,2,mem.ty.limits.max as! i64);
        let _ = view_io(16,mem.view_base,3,shape);
        let _ = view_io(16,mem.view_base,4,h.addr);
        s.mems[h.addr].concurrent = true;
        s.has_concurrent_memory = true;
    }
    let original = view_io(17,mem.view_base,4,0) as u32;
    return ShareableMemory { handle(s,wtype::ExternalKind.Memory,original) },wtype::err_ok();
}

fn share_memory(s: Store&, views: MemoryViews&, h: HostHandle) -> ShareableMemory,wtype::Error {
    if !views.running || views.owner != s.store_id || !handle_valid(s,h,wtype::ExternalKind.Memory,s.mems.len) {
        return ShareableMemory {},wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle");
    }
    let mem = s.mems[h.addr];
    if !mem.ty.shared { return ShareableMemory {},wtype::err_new(wtype::ErrorKind.Host,"memory is not shared"); }
    if mem.view_base != 0 { return enable_shared_view(s,h); }
    if mem.byte_len > 4294967296 {
        return ShareableMemory {},wtype::err_new(wtype::ErrorKind.ResourceLimit,"shared view exceeds 4 GiB");
    }
    let base = view_io(0,0,mem.byte_len as i64,0);
    if base <= 0 { return ShareableMemory {},wtype::err_new(wtype::ErrorKind.Host,"Linux view reservation unavailable"); }

    // Migrate the current bytes only once. Sparse memory can have very
    // few committed chunks even when its logical size reaches 4 GiB.
    if mem.is_flat0 {
        for word,i in s.fast_mem0 {
            if word == 0 { continue; }
            for j in 4 { let _ = view_io(4,base,i*4+j,(word >> ((8*j) as u32)) & 255); }
        }
        s.fast_mem0.clear();
        s.mems[h.addr].is_flat0 = false;
    } else {
        for page in s.mem_pages {
            if page.addr != h.addr { continue; }
            let start = (page.index << MEM_CHUNK_SHIFT) as i64;
            let left = (mem.byte_len as i64)-start;
            if left <= 0 { continue; }
            let length = if left < MEM_CHUNK_SIZE { left } else { MEM_CHUNK_SIZE };
            for j in length {
                let b = s.mem_chunks[page.start+j];
                if b != 0 { let _ = view_io(4,base,start+j,b); }
            }
        }
    }
    views.regions.push(Reservation { h.addr,base });
    s.mems[h.addr].view_base = base;
    return enable_shared_view(s,h);
}

fn sync_shared_memory(s: Store&, views: const MemoryViews&, memory: ShareableMemory) -> wtype::Error {
    let h = memory.owner;
    if !views.running || views.owner != s.store_id || !view_memory(s,h) || !s.mems[h.addr].ty.shared {
        return wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle");
    }
    if !s.mems[h.addr].concurrent || !sync_view_length(s,h.addr) {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit,"store memory budget exceeded");
    }
    return wtype::err_ok();
}

// Construct the importing Store inside the callback scope. It cannot
// retain a raw mapping after the owner has released its reservations.
fn with_imported_memory<Run>(eng: const Engine&, s: Store&, views: const MemoryViews&, memory: ShareableMemory) -> wtype::Error {
    if eng.engine_id != s.engine_id { return wtype::err_new(wtype::ErrorKind.Host,"shared memory engine mismatch"); }
    let sync = sync_shared_memory(s,views,memory);
    if !wtype::err_is_ok(sync) { return sync; }
    let source = s.mems[memory.owner.addr];
    var other = Store {};
    store_init(other,eng);
    // A worker must not grow the region past the owner's remaining budget.
    let budget = reserve_objects(other,1);
    if !wtype::err_is_ok(budget) { return budget; }
    other.limits.max_store_memory_bytes = s.limits.max_store_memory_bytes - (s.total_mem_bytes-source.byte_len);
    var ty = source.ty;
    ty.limits.min = source.cur_pages;
    let addr,err = mem_alloc(other,ty);
    if !wtype::err_is_ok(err) { return err; }
    other.fast_mem0.clear();
    other.mems[addr].is_flat0 = false;
    other.mems[addr].view_base = source.view_base;
    other.mems[addr].concurrent = true;
    other.has_concurrent_memory = true;
    Run(other,handle(other,wtype::ExternalKind.Memory,addr));
    return sync_shared_memory(s,views,memory);
}

struct MemoryWorker {
    store: u64 = 0,
    index: i64 = -1,
}

// A live worker owns a borrow on the mappings until its kernel TID is
// cleared. Keep the raw control address out of the copyable handle.
fn spawn_memory_worker(s: Store&, views: MemoryViews&, job: i64, lane: i64,
                       first: ShareableMemory, second: ShareableMemory = ShareableMemory {}) -> MemoryWorker,wtype::Error {
    let e = sync_shared_memory(s,views,first);
    if !wtype::err_is_ok(e) { return MemoryWorker {},e; }
    var extra: i64 = 0;
    if second.owner.store != 0 {
        let other = sync_shared_memory(s,views,second);
        if !wtype::err_is_ok(other) { return MemoryWorker {},other; }
        extra = s.mems[second.owner.addr].view_base;
    }
    let control = view_spawn(job,lane,s.mems[first.owner.addr].view_base,extra);
    if control <= 0 { return MemoryWorker {},wtype::err_new(wtype::ErrorKind.Host,"cannot start memory worker"); }
    let token = MemoryWorker { views.owner,views.workers.len };
    views.workers.push(control);
    views.active_workers += 1;
    return token,wtype::err_ok();
}

fn worker_control(views: const MemoryViews&, token: MemoryWorker) -> i64 {
    if token.store != views.owner || token.index < 0 || token.index >= views.workers.len { return 0; }
    return views.workers[token.index];
}

fn cancel_memory_worker(views: const MemoryViews&, token: MemoryWorker) -> bool {
    let control = worker_control(views,token);
    return control > 0 && view_io(14,control,0,0) == 0;
}

fn join_memory_worker(views: MemoryViews&, token: MemoryWorker) -> i64 {
    let control = worker_control(views,token);
    if control <= 0 { return -1; }
    let result = view_join(control);
    views.workers[token.index] = 0;
    views.active_workers -= 1;
    return result;
}

// Call first in main after goosew has initialized the worker's regions.
// The worker gets an independent Engine pool and a disjoint Store ID range.
fn dispatch_memory_worker<Run>() -> bool {
    if view_io(13,0,0,0) != 1 { return false; }
    next_runtime_id = (view_io(15,0,0,0) as u64) << 32;
    let result = Run(view_io(13,0,1,0),view_io(13,0,2,0));
    let _ = view_io(13,0,5,result);
    return true;
}

fn init_memory_worker(eng: Engine&, s: Store&, cfg: wtype::Config) -> wtype::Error {
    let base = view_io(13,0,3,0);
    if base <= 0 { return wtype::err_new(wtype::ErrorKind.Host,"expected a memory worker"); }
    let e = engine_init(eng,cfg);
    if !wtype::err_is_ok(e) { return e; }
    eng.engine_id = view_io(17,base,0,0) as! u64;
    store_init(s,eng);
    s.memory_worker = true;
    return wtype::err_ok();
}

fn import_worker_memory(s: Store&, slot: i64) -> HostHandle,wtype::Error {
    if slot < 0 || slot > 1 { return HostHandle {},wtype::err_new(wtype::ErrorKind.Host,"invalid worker slot"); }
    return import_mapping(s,view_io(13,0,3+slot,0));
}

fn import_mapping(s: Store&, base: i64) -> HostHandle,wtype::Error {
    if base <= 0 || (view_io(17,base,0,0) as! u64) != s.engine_id {
        return HostHandle {},wtype::err_new(wtype::ErrorKind.Host,"missing memory or mismatched engine");
    }
    let shape = view_io(17,base,3,0);
    let shift = (shape&255) as u8;
    let pages = (view_io(9,base,0,0) as u64) >> shift;
    let ty = wtype::MemoryType {
        limits: wtype::Limits { pages,true,view_io(17,base,2,0) as! u64 }, shared: true,
        index_type: if shape >= 256 { wtype::IndexType.I64 } else { wtype::IndexType.I32 },
        page_size_log2: shift,
    };
    let budget = reserve_objects(s,1);
    if !wtype::err_is_ok(budget) { return HostHandle {},budget; }
    for existing in s.mems {
        if existing.view_base == base {
            var alias = existing;
            alias.ty = ty;
            alias.generation = s.slot_generation;
            let index = s.mems.len as u32;
            s.mems.push(alias);
            return handle(s,wtype::ExternalKind.Memory,index),wtype::err_ok();
        }
    }
    let addr,err = mem_alloc(s,ty);
    if !wtype::err_is_ok(err) { return HostHandle {},err; }
    if s.mems[addr].is_flat0 { s.fast_mem0.clear(); }
    s.mems[addr].is_flat0 = false;
    s.mems[addr].view_base = base;
    s.mems[addr].concurrent = true;
    s.has_concurrent_memory = true;
    return handle(s,wtype::ExternalKind.Memory,addr),wtype::err_ok();
}

// A repeated import has a distinct handle but uses the first handle's
// byte budget. The region remains owned by MemoryViews in either case.
fn import_shared_memory(s: Store&, views: const MemoryViews&, memory: ShareableMemory) -> HostHandle,wtype::Error {
    let e = sync_shared_memory(s,views,memory);
    if !wtype::err_is_ok(e) { return HostHandle {},e; }
    return import_mapping(s,s.mems[memory.owner.addr].view_base);
}

// MemoryViews owns the mappings beyond the creating Store's callback.
// Bind a new Store for the duration of the borrow, keeping close and
// alias restoration unavailable until the callback has returned.
fn with_retained_memory<Run>(eng: const Engine&, views: MemoryViews&, memory: ShareableMemory) -> wtype::Error {
    let h = memory.owner;
    if views.running || h.store == 0 || views.owner != h.store || h.kind != wtype::ExternalKind.Memory {
        return wtype::err_new(wtype::ErrorKind.Host,"foreign or expired shared memory");
    }
    for region in views.regions {
        if region.addr != h.addr { continue; }
        var s = Store {};
        store_init(s,eng);
        let local,e = import_mapping(s,region.base);
        if !wtype::err_is_ok(e) { return e; }
        views.running = true;
        Run(s,local);
        views.running = false;
        return wtype::err_ok();
    }
    return wtype::err_new(wtype::ErrorKind.Host,"missing shared memory");
}
