import std;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.host;
import runtime.memory_views;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print("memory views: ",label); exit(1); }
}

fn ok(e: wtype::Error) -> bool { return wtype::err_is_ok(e); }

fn memory(s: wrt::Store&, v: wrt::MemoryViews&, shared: bool, start: u64, max: u64) -> wrt::HostHandle {
    let h,e = wrt::create_view_memory(s,v,wtype::MemoryType { shared: shared, limits: wtype::Limits { start,true,max }, .. });
    check(ok(e),"reserve");
    return h;
}

fn shared(s: wrt::Store&, v: wrt::MemoryViews&) {
    let guest = memory(s,v,true,1,2);
    let arena = memory(s,v,true,4,4);
    let page: u64 = 65536;
    fn cell(h: wrt::HostHandle, offset: u64, b: u8) -> i64 {
        return wrt::view_exchange_byte(s,h,offset,b);
    }
    check(cell(arena,page-1,9) == 0 && cell(arena,page,23) == 0 && cell(arena,2*page,17) == 0 && cell(guest,0,42) == 0,"initial cells");
    let _,bad = wrt::map_fixed_view(s,v,guest,arena,1,page);
    let _,same = wrt::map_fixed_view(s,v,guest,guest,0,page);
    let _,bounds = wrt::map_fixed_view(s,v,guest,arena,4*page,page);
    check(!ok(bad) && !ok(same) && !ok(bounds),"reject unaligned, identical and out of range mappings");
    let alias,e = wrt::map_fixed_view(s,v,guest,arena,page,page);
    check(ok(e),"map shared");
    let _,duplicate = wrt::map_fixed_view(s,v,guest,arena,page,page);
    check(!ok(duplicate) && cell(arena,page,18) == 42 && cell(guest,0,27) == 18,"mutual alias and exclusion");
    let gen = wrt::view_generation(s,guest);
    let _,failed = wrt::mem_grow(s,guest.addr,2);
    check(!failed && wrt::view_generation(s,guest) == gen,"failed growth retains generation");
    let _,zero = wrt::mem_grow(s,guest.addr,0);
    let _,grew = wrt::mem_grow(s,guest.addr,1);
    check(zero && grew && wrt::view_generation(s,guest) == gen+2,"successful growth advances generation");
    check(cell(arena,page,33) == 27 && cell(arena,2*page,0) == 17,"extent unaffected by growth");
    check(ok(wrt::restore_view(v,alias)) && !ok(wrt::restore_view(v,alias)),"restore once");
    check(cell(arena,page,0) == 23 && cell(arena,page-1,0) == 9 && cell(guest,0,0) == 33,"restore original cells");
}

fn private_view(s: wrt::Store&, v: wrt::MemoryViews&) -> wrt::FixedBuffer {
    let guest = memory(s,v,false,1,2);
    let arena = memory(s,v,true,2,2);
    let page: u64 = 65536;
    let fixed,ef = wrt::private_buffer_view(s,v,guest);
    let alias,e = wrt::map_private_view(s,v,fixed,arena,page);
    check(ok(ef) && ok(e),"map private");
    check(ok(wrt::store_write_memory(s,guest,0,[7])) && wrt::view_exchange_byte(s,arena,page,9) == 7,"private write");
    var bytes: u8[>..] = [];
    check(ok(wrt::store_read_memory(s,guest,0,1,bytes)) && bytes[0] == 9,"private read");
    let _,failed = wrt::mem_grow(s,guest.addr,2);
    check(!failed && wrt::view_byte_length(v,fixed) == 65536,"failed private growth");
    let old,zero = wrt::mem_grow(s,guest.addr,0);
    check(zero && old == 1 && wrt::view_byte_length(v,fixed) == -1,"detach private view");
    check(ok(wrt::restore_view(v,alias)) && wrt::mem_read_u8(s,arena.addr,page) == 0,"restore private arena");
    let _,detached = wrt::map_private_view(s,v,fixed,arena,page);
    check(!ok(detached),"cannot remap detached view");
    let prior,grew = wrt::mem_grow(s,guest.addr,1);
    let new_view,en = wrt::private_buffer_view(s,v,guest);
    check(grew && prior == 1 && ok(en) && wrt::view_byte_length(v,new_view) == 131072,"new private extent");
    let _,alias_ok = wrt::map_private_view(s,v,new_view,arena,0);
    check(ok(alias_ok) && ok(wrt::mem_store_u32(s,arena.addr,page-2,0x76543210)),"cross page store");
    let word,ew = wrt::mem_load_u32(s,guest.addr,page-2);
    check(ok(ew) && word == 0x76543210,"cross page load");
    return new_view;
}

fn main() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    var views = wrt::MemoryViews {};
    let e = wrt::with_view_store(eng,views) { s,v => shared(s,v) };
    check(ok(e) && ok(wrt::close_memory_views(views)),"shared teardown");
    var fixed = wrt::FixedBuffer {};
    let ep = wrt::with_view_store(eng,views) { s,v => fixed = private_view(s,v); };
    check(ok(ep) && wrt::view_byte_length(views,fixed) == 131072,"retained after Store drop");
    check(ok(wrt::close_memory_views(views)) && wrt::view_byte_length(views,fixed) == -1,"final teardown");
}
