// Run dd_v8's actual pure-Wasm hibernation guest on the Goose Store.
// The Rust integration test separately exercises dd's DDPW0001 encoding.
import std;
import os;
import types.error;
import types.features;
import decode.module;
import runtime.store;
import runtime.protection_keys;
import component.linker;
import component.native;
import component.native_snapshot;
import component.resource;
import component.error;
import aot.serialized;
import wasi.store_machine;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print("dd worker: ",label); exit(1); }
}

fn success(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print("dd worker: ",e.msg); exit(1); }
}

fn linked(e: wcomp::ComponentError) {
    if e.kind != wcomp::ComponentErrorKind.None { print("dd worker: ",e.message); exit(1); }
}

fn main() {
    var module = wdec::Module {};
    var eng = wrt::Engine { pool: module, .. };
    success(wrt::engine_init(eng,wtype::config_all_phase3()));
    let argv = args();
    let required = argv.len == 3 && argv[2] == "--require-mpk";
    var raw: u8[>..] = [];
    var version: u8[>..] = [];
    var image = waot::ModuleImage {};
    waot::store_version(waot::StoreProfile { fuel: true, .. },version);
    check(read_file(argv[1],raw) && waot::module_envelope(raw,version,image).len == 0,"metered worker image");
    var snap = wcomp::NativeSnapshot {};
    var pool = wrt::ProtectionKeys {};
    success(wrt::open_protection_keys(eng,pool,if required { 2 } else { 1 },required));
    var peer = wrt::Store {};
    if required { success(wrt::store_init_with_keys(peer,eng,pool)); }
    var phase: i64 = 0;
    fn run(engine: wrt::Engine&, s: wrt::Store&, views: wrt::MemoryViews&, keys: const wrt::ProtectionKeys&) -> wtype::Error {
        check(!required || wrt::store_pkey(s,keys) != 0,"worker key");
        s.native_signal_recovery = true;
        s.budget.has_fuel = true;
        s.budget.fuel = 1000000;
        s.limits.max_memory_bytes = if phase == 1 { 65535 } else if phase == 2 { 65536 } else { 16777216 };
        var bindings = wcomp::ComponentLinker {};
        var table = wcomp::ResourceTable {};
        var inst = wcomp::ComponentInstance { bindings: bindings,resources: table, .. };
        linked(wcomp::native_modules(engine,inst,raw,[image],[0]));
        let group = wcomp::new_bag(inst.bindings);
        success(wrt::store_add_host_func(engine,s,"dd","log",wrt::HOST_COMPONENT,0,[wtype::vt_i32(),wtype::vt_i32()],[]));
        success(wrt::store_add_host_func(engine,s,"dd","now_ms",wrt::HOST_COMPONENT,1,[],[wtype::vt_i64()]));
        var log: u8[>..] = [];
        fn host(kind: u32, addr: u32) -> wtype::Error {
            check(kind == wrt::HOST_COMPONENT,"host call");
            if addr == 0 {
                let size = s.stack.pop().lo;
                let start = s.stack.pop().lo;
                return wrt::mem_read_slice(s,0,start,size,log);
            }
            check(addr == 1,"import");
            s.stack.push(wtype::val_i64(if phase == 0 { 1700000000000 } else { 1700000000123 }));
            return wtype::err_ok();
        }
        if phase == 4 {
            // Use the same one-shot interrupt source as wtime-run. Allow
            // enough fuel for the deadline thread to stop the busy loop.
            let word = wwasi::watch_native_store(-1,250000000);
            check(word > 0,"start interrupt thread");
            s.budget.interrupt_word = word as u64;
            s.budget.fuel = 0x7fffffffffffffff;
        }
        if phase == 0 || phase >= 3 {
            linked(wcomp::bind_native(engine,s,inst,0,group,host));
        } else {
            let restored = wcomp::instantiate_native_prepared(engine,s,inst,group,snap);
            if phase == 1 {
                check(restored.kind != wcomp::ComponentErrorKind.None && restored.message == "failed to allocate native memory" &&
                    s.mems.len == 0 && s.total_mem_bytes == 0,"restore over memory limit");
                wcomp::release_native(inst);
                return wtype::err_ok();
            }
            linked(restored);
        }
        fn lookup(name: const u8[:]) -> u32 {
            let at = wcomp::binding_index(inst.bindings,group,name,wcomp::CORE_FUNC,false);
            check(at >= 0,"export");
            return s.funcs[inst.bindings.members[at].index].host_id;
        }
        let alloc = lookup("dd_alloc");
        let handle = lookup("dd_handle");
        let dealloc = lookup("dd_dealloc");
        fn request(body: const u8[:], expected: const u8[:]) {
            let size = wtype::val_i32(body.len as i32);
            s.stack.push(size);
            success(wcomp::native_export(s,inst,alloc,host));
            let ptr = s.stack.pop();
            success(wrt::mem_write_slice(s,0,ptr.lo,body));
            s.stack.push(ptr);
            s.stack.push(size);
            log.clear();
            if phase == 4 {
                let ended = wcomp::native_export(s,inst,handle,host);
                check(ended.msg == "execution interrupted" && inst.native_depth == 0 &&
                    s.stack.len == 0 && log.len == 0,"deadline termination");
                // The guest increments memory[0..4] on each iteration.
                // A deadline that expired before guest entry is not a pass.
                var counter: u8[>..] = [];
                success(wrt::mem_read_slice(s,0,0,4,counter));
                check((counter[0]|counter[1]|counter[2]|counter[3]) != 0,"deadline before spin");
                return;
            }
            if body == "SPIN" {
                let previous = inst.native_active;
                var poll = wwasi::NativePoll { enabled: true,fuel_interval: 200, .. };
                success(wcomp::start_native_export(s,inst,handle,poll,host));
                check(poll.pending_debit != 0 && poll.waiting,"spin must yield");
                wrt::store_cancel(s);
                let trapped = wcomp::drive_native_export(s,inst,handle,0,previous,[],poll,wtype::err_ok(),host);
                check(starts_with(trapped.msg,"execution interrupted") && !poll.waiting && inst.native_depth == 0 &&
                    s.stack.len == 0 && log.len == 0,"spin cancellation");
                return;
            }
            success(wcomp::native_export(s,inst,handle,host));
            let packed = s.stack.pop().lo;
            var response: u8[>..] = [];
            success(wrt::mem_read_slice(s,0,packed&0xffffffff,packed>>32,response));
            check(response[..] == expected && log[..] == body,"response and log");
            s.stack.push(ptr);
            s.stack.push(size);
            success(wcomp::native_export(s,inst,dealloc,host));
        }
        if phase == 2 {
            if required {
                // A prepared Store skips the module initializer. Its guest
                // code still needs the same signal attribution as a new one.
                let address = inst.native_memories[0].base;
                check(wrt::view_io(26,address,65536,wrt::store_pkey(peer,keys)) == address,"peer key");
                s.stack.push(wtype::val_i32(256));
                s.stack.push(wtype::val_i32(1));
                var poll = wwasi::NativePoll { enabled: true, .. };
                let trapped = wcomp::start_native_export(s,inst,handle,poll,host);
                check(wrt::view_io(26,address,65536,s.private_key) == address,"restore owner key");
                check(starts_with(trapped.msg,"out of bounds memory access") && poll.fault_pc != 0 &&
                    find(trapped.msg,"`dd_handle`+0x") >= 0 && log.len == 0,"restored guest fault");
            }
            request("beta","2T:beta");
            request("SPIN","");
        } else if phase == 4 {
            request("SPIN","");
        } else {
            request("alpha","1T:alpha");
            if phase == 0 { linked(wcomp::capture_native_snapshot(s,inst,snap)); }
        }
        wcomp::release_native(inst);
        return wtype::err_ok();
    }
    while phase < 5 {
        if required { success(wrt::with_keyed_worker(eng,pool,run)); }
        else { success(wrt::with_keyed_views(eng,pool,run)); }
        phase += 1;
    }
    if required { success(wrt::release_store_key(peer,pool)); }
    success(wrt::close_protection_keys(pool));
    print("Goose Store passed dd guest requests, log, snapshot, memory cap, cancellation, fresh tenant and cross-thread interruption");
}
