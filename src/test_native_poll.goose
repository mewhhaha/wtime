// Port the cancellation and stack lifetime checks in stack_switching.rs.
// The Python driver extracts the original metered module from the Rust test.
import std;
import wasi.store_target;
import os;
import wasi.store_machine;
import wasi.store_collect;
import aot.serialized;
import component.resource;
import component.native;
import component.linker;
import component.error;
import types.error;
import types.features;
import decode.module;
import runtime.store;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print("native poll: ",label); exit(1); }
}

fn ok(e: wtype::Error) -> bool { return wtype::err_is_ok(e); }

fn main() {
    var module = wdec::Module {};
    var eng = wrt::Engine { pool: module, .. };
    check(ok(wrt::engine_init(eng,wtype::config_all_phase3())),"engine");
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    s.budget.has_fuel = true;
    s.budget.fuel = 1000000;
    var raw: u8[>..] = [];
    var version: u8[>..] = [];
    var image = waot::ModuleImage {};
    waot::store_version(waot::StoreProfile { fuel: true, .. },version,false,[],wwasi::STORE_TARGET);
    let argv = args();
    s.native_signal_recovery = argv.len > 2 && argv[2] == "--recover";
    check(read_file(argv[1],raw) && waot::module_envelope(raw,version,image).len == 0,"read native module");
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var pool = wwasi::NativePool {};
    pool.stacks.limit = 3;
    pool.stacks.keep_resident = 65535;
    pool.gc_heap_keep_resident = 4097;
    pool.max_warm = 1;
    var inst = wcomp::ComponentInstance { native_pool: &pool, bindings: bindings,resources: table, .. };
    inst.fiber_pool.limit = 4;
    inst.fiber_pool.bytes = 131072;
    let mapped = wcomp::native_modules(eng,inst,raw,[image],[0]);
    check(mapped.kind == wcomp::ComponentErrorKind.None,"native mapping");
    check(ok(wrt::store_add_host_func(eng,s,"env","wait_forever",wrt::HOST_COMPONENT,1,[],[wtype::vt_i32()])),"import");
    var callbacks: i64 = 0;
    fn wait(kind: u32, id: u32) -> wtype::Error {
        check(kind == wrt::HOST_COMPONENT && id == 1,"unexpected import");
        callbacks += 1;
        s.pause_after_host = true;
        return wtype::err_ok();
    }
    let group = wcomp::new_bag(inst.bindings);
    let bound = wcomp::bind_native(eng,s,inst,0,group,wait);
    check(bound.kind == wcomp::ComponentErrorKind.None,"bind");
    fn lookup(name: const u8[:]) -> u32 {
        let at = wcomp::binding_index(inst.bindings,group,name,wcomp::CORE_FUNC,false);
        check(at >= 0,"export");
        return s.funcs[inst.bindings.members[at].index].host_id;
    }
    let spin = lookup("run_spin");
    if argv.len > 2 && argv[argv.len-1] == "--spin" {
        // Compare an unsliced call to the same loop under repeated
        // refills, including a one-unit slice.
        let previous = inst.native_active;
        s.budget.fuel = 1000000;
        s.stack.push(wtype::val_i32(100));
        check(ok(wcomp::native_export(s,inst,spin,wait)) && s.stack.pop() == wtype::val_i32(100),"unsliced result");
        let cost = 1000000-s.budget.fuel;
        check(cost == 101,"metered loop");
        for pass in 4 {
            s.budget.fuel = if pass == 1 { cost-1 } else { cost };
            var poll = wwasi::NativePoll { enabled: true,fuel_interval: if pass == 3 { 1 } else { 40 }, .. };
            s.stack.push(wtype::val_i32(100));
            var err = wcomp::start_native_export(s,inst,spin,poll,wait);
            var yields: i64 = 0;
            while poll.waiting {
                yields += 1;
                check(yields < 200 && poll.pending_debit != 0 && ok(err),"loop pause");
                if pass == 2 { wrt::store_cancel(s); }
                err = wcomp::drive_native_export(s,inst,spin,0,previous,[],poll,wtype::err_ok(),wait);
            }
            let expected_yields = if pass == 3 { 100 } else if pass == 2 { 1 } else { 2 };
            check(yields == expected_yields && inst.native_depth == 0 && pool.stacks.active == 0,"sliced loop yield");
            if pass == 2 {
                check(!ok(err) && starts_with(err.msg,"execution interrupted"),"loop cancellation");
                wrt::store_reset_cancellation(s);
            } else if pass == 1 {
                check(!ok(err) && find(err.msg,"out of fuel") >= 0,"loop exhaustion");
            } else {
                check(ok(err) && s.stack.pop() == wtype::val_i32(100) && s.budget.fuel == 0,"exact loop fuel");
            }
            check(s.stack.len == 0,"loop stack restored");
        }
        wcomp::release_native(inst);
        wwasi::drain_native_pool(pool);
        print("Loop refills, exhaustion, cancellation and reuse passed");
        return;
    }
    let nested = lookup("nested_wait");
    // A second Store must compete with the suspended first Store.
    var other = wrt::Store {};
    wrt::store_init(other,eng);
    other.budget.has_fuel = true;
    other.budget.fuel = 1000000;
    var link = wcomp::ComponentLinker {};
    var resources = wcomp::ResourceTable {};
    var peer = wcomp::ComponentInstance { native_pool: &pool,bindings: link,resources: resources, .. };
    peer.fiber_pool.bytes = inst.fiber_pool.bytes;
    check(wcomp::native_modules(eng,peer,raw,[image],[0]).kind == wcomp::ComponentErrorKind.None,"peer mapping");
    check(ok(wrt::store_add_host_func(eng,other,"env","wait_forever",wrt::HOST_COMPONENT,1,[],[wtype::vt_i32()])),"peer import");
    let bag = wcomp::new_bag(peer.bindings);
    check(wcomp::bind_native(eng,other,peer,0,bag,wait).kind == wcomp::ComponentErrorKind.None,"peer bind");
    let member = wcomp::binding_index(peer.bindings,bag,"run_spin",wcomp::CORE_FUNC,false);
    check(member >= 0,"peer export");
    let worker = other.funcs[peer.bindings.members[member].index].host_id;
    fn run_peer() -> wtype::Error {
        other.stack.push(wtype::val_i32(42));
        return wcomp::native_export(other,peer,worker,wait);
    }
    let previous = inst.native_active;
    var poll = wwasi::NativePoll { enabled: true,fuel_interval: 200, .. };
    for pass in 4 {
        s.budget.fuel = 1000000;
        let n: i32 = if pass == 0 { 2000 } else if pass == 2 { 100000 } else { 500 };
        let id = if pass == 1 { nested } else { spin };
        if id == spin { s.stack.push(wtype::val_i32(n)); }
        var err = wcomp::start_native_export(s,inst,id,poll,wait);
        check(ok(err) && poll.waiting,"first yield");
        if pass == 1 || pass == 2 {
            check(inst.native_depth == 1 && inst.fiber_pool.active == (if pass == 1 { 2 } else { 1 }),"parked stack count");
            check((poll.pending_debit == 0) == (pass == 1) && callbacks == 1,"reason for pause");
            if pass == 1 {
                let denied = run_peer();
                check(denied.kind == wtype::ErrorKind.ResourceLimit &&
                    denied.msg == "maximum concurrent stacks limit of 3 reached","shared stack limit");
                check(pool.stacks.active == 3 && peer.fiber_pool.active == 0,"denied stack uncharged");
            }
            wrt::store_cancel(s);
            let failure = if pass == 1 { wtype::err_new(wtype::ErrorKind.Host,"cancelled import") } else { wtype::err_ok() };
            err = wcomp::drive_native_export(s,inst,id,0,previous,[],poll,failure,wait);
            let expected = if pass == 1 { "cancelled import" } else { "execution interrupted" };
            check(!ok(err) && starts_with(err.msg,expected),"cancel");
            if pass == 1 {
                // Three distinct mappings have already unwound. Only
                // the recorded PCs should be needed to resolve names.
                let bt = wcomp::native_callback_backtrace(inst);
                let inner = find(bt,"func[3]");
                let outer = find(bt,"func[4]");
                let root = find(bt,"func[5] `nested_wait`");
                check(inst.native_callers.len == 3 && inner >= 0 && inner < outer && outer < root,
                    "nested host failure backtrace");
            } else { check(inst.native_callers.len == 0,"stale cancelled import backtrace"); }
            wrt::store_reset_cancellation(s);
            check(pool.stacks.active == 0,"cancel returned pool slots");
            check(ok(run_peer()) && other.stack.pop() == wtype::val_i32(42),"peer reuse");
        } else {
            var yields: i64 = 0;
            while poll.waiting {
                yields += 1;
                check(yields < 5000 && poll.pending_debit != 0,"unexpected pause");
                if yields <= 2 { check(ok(wcomp::collect_native_caller(inst,poll)),"trace parked continuation"); }
                err = wcomp::drive_native_export(s,inst,id,0,previous,[],poll,wtype::err_ok(),wait);
                check(ok(err),"resume");
            }
            check(yields >= (if pass == 0 { 5 } else { 1 }) && s.stack.pop() == wtype::val_i32(n),"spin result");
        }
        check(!poll.waiting && inst.native_depth == 0 && inst.fiber_pool.active == 0 && s.stack.len == 0,"release stacks");
    }
    check(callbacks == 1,"callback replay");
    check(pool.stacks.active == 0,"finished stack count");
    inst.fiber_pool.limit = 1;
    let local = wcomp::start_native_export(s,inst,nested,poll,wait);
    check(local.kind == wtype::ErrorKind.ResourceLimit &&
        local.msg == "maximum concurrent stacks limit of 1 reached","local stack limit");
    check(pool.stacks.active == 0 && inst.fiber_pool.active == 0 && !poll.waiting,"failed nested start");
    inst.fiber_pool.limit = 4;
    check(ok(wcomp::start_native_export(s,inst,nested,poll,wait)) && poll.waiting,"park before drop");
    check(pool.stacks.active == 3 && pool.stacks.warm == 0,"both mappings active");
    // Dirty both retained and discarded heap pages immediately before
    // teardown. Verify the mapping itself before a new guest can write it.
    let heap = inst.native_heap;
    check(heap > 0 && pool.stores.len == 2,"managed heap and Store count");
    var bytes: u8[>..] = [];
    bytes.resize(65536,0xa5);
    check(wwasi::heap_copy(bytes,heap as u64,1),"dirty heap");
    check(wwasi::heap_copy(bytes,(heap+wwasi::GC_RESERVE-bytes.len) as u64,1),"dirty heap tail");
    wcomp::release_native(inst);
    check(pool.warm_heaps.len == 1 && pool.stores.len == 1,"heap returned");
    let reused = wwasi::take_native_heap(&pool);
    check(reused == heap && pool.warm_heaps.len == 0,"heap reused");
    for addr in [heap,heap+wwasi::GC_RESERVE-bytes.len] {
        check(wwasi::heap_copy(bytes,addr as u64,0),"read returned heap");
        for byte in bytes { check(byte == 0,"heap scrub"); }
    }
    wwasi::release_native_heap(&pool,reused);
    check(pool.stacks.active == 0 && pool.stacks.warm == 2,"abandoned stacks returned");
    let head = pool.stacks.head;
    bytes.resize(inst.fiber_pool.bytes+wwasi::FIBER_BUFFERS,0);
    check(wwasi::heap_copy(bytes,head,0),"read warm stack");
    for byte in bytes[16..] { check(byte == 0,"stack scrub"); }
    check(ok(run_peer()) && other.stack.pop() == wtype::val_i32(42),"peer after drop");
    check(head != 0 && pool.stacks.head == head && pool.stacks.warm == 2,"mapping reuse");
    wcomp::release_native(peer);
    check(pool.stores.len == 0 && pool.warm_heaps.len == 1,"warm heap cap");
    wwasi::drain_native_pool(pool);
    check(pool.warm_heaps.len == 0,"heap drain");
    check(pool.stacks.warm == 0 && pool.stacks.head == 0 && pool.stacks.active == 0,"pool drain");
    print("Shared and local stack limits, failed admission, drop and cross-Store reuse passed");
    print("Native continuation fuel yields, nested import cancellation, stack reclamation and Store reuse passed");
}
