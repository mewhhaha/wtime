namespace wrt;

import std;
import types.error;
import types.types;
import runtime.store;
import runtime.host;
import runtime.view_io;

// A reservation belongs to the enclosing host lifetime, so a private
// buffer can be queried after the Store callback returns. Only the
// trusted Linux host linker supplies the mapping operations. Serialize
// operations on views, including guest access, for the full lifetime.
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
    owner: u64 = 0,
    running: bool = false,
    regions: Reservation[>..] = [],
    aliases: ViewMapping[>..] = [],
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
    let base = view_io(0,0,(ty.limits.min as i64)*65536,0);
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
    if !view_memory(s,h) || !s.mems[h.addr].ty.shared || offset >= s.mems[h.addr].byte_len { return -1; }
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
    if !views.running || views.owner != s.store_id || !view_memory(s,arena) || !s.mems[arena.addr].ty.shared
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
    if !view_memory(s,source) || !s.mems[source.addr].ty.shared || length > s.mems[source.addr].byte_len {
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
    if alias.store != views.owner || alias.index < 0 || alias.index >= views.aliases.len || !views.aliases[alias.index].active {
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
    views.owner = 0;
    return wtype::err_ok();
}

// A shared capability is valid within its owner's view scope. Imported
// Stores run one at a time. Join a worker and synchronize any growth
// before using the owner again.
struct ShareableMemory {
    owner: HostHandle = HostHandle {},
}

fn share_memory(s: Store&, views: MemoryViews&, h: HostHandle) -> ShareableMemory,wtype::Error {
    if !views.running || views.owner != s.store_id || !handle_valid(s,h,wtype::ExternalKind.Memory,s.mems.len) {
        return ShareableMemory {},wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle");
    }
    let mem = s.mems[h.addr];
    if !mem.ty.shared { return ShareableMemory {},wtype::err_new(wtype::ErrorKind.Host,"memory is not shared"); }
    if mem.view_base != 0 { return ShareableMemory { h },wtype::err_ok(); }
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
        for key,i in s.mem_keys {
            if s.mem_used[i] == 0 || (key >> 44) != h.addr { continue; }
            let start = ((key & 0x0FFFFFFFFFFF) << MEM_CHUNK_SHIFT) as i64;
            let left = (mem.byte_len as i64)-start;
            if left <= 0 { continue; }
            let length = if left < MEM_CHUNK_SIZE { left } else { MEM_CHUNK_SIZE };
            for j in length {
                let b = s.mem_chunks[s.mem_vals[i]+j];
                if b != 0 { let _ = view_io(4,base,start+j,b); }
            }
        }
    }
    views.regions.push(Reservation { h.addr,base });
    s.mems[h.addr].view_base = base;
    return ShareableMemory { h },wtype::err_ok();
}

fn sync_shared_memory(s: Store&, views: const MemoryViews&, memory: ShareableMemory) -> wtype::Error {
    let h = memory.owner;
    if !views.running || views.owner != s.store_id || !view_memory(s,h) || !s.mems[h.addr].ty.shared {
        return wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle");
    }
    let mem = s.mems[h.addr];
    let length = view_io(9,mem.view_base,0,0);
    if length < 0 || (length as u64) < mem.byte_len {
        return wtype::err_new(wtype::ErrorKind.Host,"invalid shared memory length");
    }
    if (length as u64) > mem.byte_len {
        let pages = (length as u64) >> mem.ty.page_size_log2;
        let _,grew = mem_grow(s,h.addr,pages-mem.cur_pages);
        if !grew { return wtype::err_new(wtype::ErrorKind.ResourceLimit,"store memory budget exceeded"); }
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
    Run(other,handle(other,wtype::ExternalKind.Memory,addr));
    return sync_shared_memory(s,views,memory);
}
