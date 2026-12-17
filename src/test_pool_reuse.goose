// Port of pooling_reuses_scrubbed_linear_memory_slots_and_enforces_limits.
import std;
import os;
import types.error;
import types.features;
import decode.module;
import runtime.host;
import runtime.store;
import component.linker;
import component.native;
import component.resource;
import component.error;
import aot.serialized;
import wasi.store_machine;
import wasi.native;

fn good(e: wtype::Error) -> bool { return wtype::err_is_ok(e); }

fn reject(kind: u32, addr: u32) -> wtype::Error {
    return wtype::err_new(wtype::ErrorKind.Host,"unexpected callback");
}

fn invoke(s: wrt::Store&, inst: wcomp::ComponentInstance&, group: i64,
    name: const u8[:], arg: i32) -> wtype::Error {
    let at = wcomp::binding_index(inst.bindings,group,name,wcomp::CORE_FUNC,false);
    assert(at >= 0);
    let id = s.funcs[inst.bindings.members[at].index].host_id;
    s.stack.push(wtype::val_i32(arg));
    return wcomp::native_export(s,inst,id,reject);
}

// Inspect the reservation directly. A zeroed host mirror could otherwise
// hide stale guest data by copying over it at the next call boundary.
fn check_page(base: i64, byte: u8) {
    var page: u8[65536] = [0;65536];
    assert(wwasi::native_store_sync_page(page,base,0) == 0);
    for b in page { assert(b == byte); }
}

fn exercise(eng: wrt::Engine&, data: const u8[:], image: waot::ModuleImage, mode: i64) {
    var pool = wwasi::NativePool { limits: wwasi::NativeCounts { 2,2,2 },max_warm: 4,.. };
    var want = "maximum concurrent core instances limit of 2 reached";
    if mode == 1 { pool.limits.memories = 1; want = "maximum concurrent memories limit of 1 reached"; }
    if mode == 2 { pool.limits.tables = 1; want = "maximum concurrent tables limit of 1 reached"; }
    if mode == 3 { pool.limits.instances = 1; want = "maximum concurrent core instances limit of 1 reached"; }
    var a = wrt::Store {};
    var b = wrt::Store {};
    var c = wrt::Store {};
    wrt::store_init(a,eng);
    wrt::store_init(b,eng);
    wrt::store_init(c,eng);
    var la = wcomp::ComponentLinker {};
    var lb = wcomp::ComponentLinker {};
    var lc = wcomp::ComponentLinker {};
    var ta = wcomp::ResourceTable {};
    var tb = wcomp::ResourceTable {};
    var tc = wcomp::ResourceTable {};
    var first = wcomp::ComponentInstance { native_pool: &pool, bindings: la, resources: ta, .. };
    var second = wcomp::ComponentInstance { native_pool: &pool, bindings: lb, resources: tb, .. };
    var last = wcomp::ComponentInstance { native_pool: &pool, bindings: lc, resources: tc, .. };
    let ok = wcomp::ComponentErrorKind.None;
    assert(wcomp::native_modules(eng,first,data,[image],[0]).kind == ok);
    assert(wcomp::native_modules(eng,last,data,[image],[0]).kind == ok);
    let ga = wcomp::new_bag(first.bindings);
    let gc = wcomp::new_bag(last.bindings);
    assert(wcomp::bind_native(eng,a,first,0,ga,reject).kind == ok);
    let base = first.native_memories[0].base;
    if mode == 0 {
        assert(good(invoke(a,first,ga,"grow",1)) && a.stack.pop().lo == 1);
        assert(good(wrt::mem_fill(a,0,0,0xa5,131072)));
        assert(good(invoke(a,first,ga,"load",0)));
        assert((a.stack.pop().lo as! u32) == 0xa5a5a5a5);
        check_page(base,0xa5);
        check_page(base+65536,0xa5);
        assert(wcomp::native_modules(eng,second,data,[image],[0]).kind == ok);
        let gb = wcomp::new_bag(second.bindings);
        assert(wcomp::bind_native(eng,b,second,0,gb,reject).kind == ok);
    }
    let full = wcomp::bind_native(eng,c,last,0,gc,reject);
    assert(full.kind != ok && full.message == want);
    let n: i64 = if mode == 0 { 2 } else { 1 };
    // A failed module admission holds the Store slot until teardown.
    assert(pool.stores.len == n+1);
    assert(pool.active.instances == n && pool.active.memories == n && pool.active.tables == n);
    wcomp::release_native(first);
    assert(pool.warm.len == 1 && pool.active.instances == n-1 &&
        pool.active.memories == n-1 && pool.active.tables == n-1);
    assert(wcomp::bind_native(eng,c,last,0,gc,reject).kind == ok);
    assert(last.native_memories[0].base == base && pool.warm.len == 0);
    check_page(base,0);
    assert(invoke(c,last,gc,"load",65536).trap_code == wtype::TrapCode.MemoryOutOfBounds);
    assert(good(invoke(c,last,gc,"grow",1)) && c.stack.pop().lo == 1);
    check_page(base,0);
    check_page(base+65536,0);
    wcomp::release_native(last);
    wcomp::release_native(second);
    assert(pool.active.instances == 0 && pool.active.memories == 0 && pool.active.tables == 0);
    assert(pool.stores.len == 0);
    wwasi::drain_native_pool(pool);
    assert(pool.warm.len == 0);
}

// Port of store_pool_releases_capacity_at_drop. A Store takes one slot
// across multiple instantiations, even when the module has no managed data.
fn store_slots(eng: wrt::Engine&, data: const u8[:], image: waot::ModuleImage) {
    var pool = wwasi::NativePool { total_gc_heaps: 1, .. };
    var a = wrt::Store {};
    var b = wrt::Store {};
    wrt::store_init(a,eng);
    wrt::store_init(b,eng);
    var la = wcomp::ComponentLinker {};
    var lb = wcomp::ComponentLinker {};
    var ta = wcomp::ResourceTable {};
    var tb = wcomp::ResourceTable {};
    var first = wcomp::ComponentInstance { native_pool: &pool,bindings: la,resources: ta, .. };
    var second = wcomp::ComponentInstance { native_pool: &pool,bindings: lb,resources: tb, .. };
    let ok = wcomp::ComponentErrorKind.None;
    assert(wcomp::native_modules(eng,first,data,[image],[0,0]).kind == ok);
    assert(wcomp::native_modules(eng,second,data,[image],[0]).kind == ok);
    for _ in 2 {
        let group = wcomp::new_bag(first.bindings);
        assert(wcomp::bind_native(eng,a,first,0,group,reject).kind == ok);
    }
    assert(pool.stores.len == 1 && pool.active.instances == 2);
    let group = wcomp::new_bag(second.bindings);
    let full = wcomp::bind_native(eng,b,second,0,group,reject);
    assert(full.kind != ok && full.message == "maximum concurrent stores limit of 1 reached");
    wcomp::release_native(first);
    assert(pool.stores.len == 0);
    assert(wcomp::bind_native(eng,b,second,0,group,reject).kind == ok);
    wcomp::release_native(second);
    assert(pool.stores.len == 0);
    wwasi::drain_native_pool(pool);
}

fn main() {
    var m = wdec::Module {};
    var eng = wrt::Engine { pool: m, .. };
    assert(good(wrt::engine_init(eng,wtype::config_all_phase3())));
    eng.pool_limits.enabled = true;
    eng.pool_limits.max_memory_size = 262144;
    var data: u8[>..] = [];
    var version: u8[>..] = [];
    waot::store_version(waot::StoreProfile {},version);
    var image = waot::ModuleImage {};
    assert(read_file(args()[1],data) && waot::module_envelope(data,version,image).len == 0);
    if args().len > 2 {
        store_slots(eng,data,image);
        print("One pooled Store admitted two modules and released capacity on drop");
        return;
    }
    for i in 4 { exercise(eng,data,image,i); }
    print("Native pooled reservations passed address reuse, scrubbing, growth and independent limits");
}
