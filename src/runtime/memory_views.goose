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
