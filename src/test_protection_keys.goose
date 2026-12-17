// Port of wave2_runtime::mpk_key_exhaustion and mpk::tests::mpk_pool.
import std;
import os;
import wasi.native;
import wasi.store_machine;
import aot.serialized;
import component.resource;
import component.native;
import component.linker;
import component.error;
import types.error;
import types.features;
import decode.module;
import runtime.store;
import runtime.protection_keys;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print("protection keys: ",label); exit(1); }
}

fn ok(e: wtype::Error) -> bool { return wtype::err_is_ok(e); }

fn main() {
    var module = wdec::Module {};
    var eng = wrt::Engine { pool: module, .. };
    check(ok(wrt::engine_init(eng,wtype::config_all_phase3())),"engine");
    fn exercise(required: bool) -> bool {
        var pool = wrt::ProtectionKeys {};
        let e = wrt::open_protection_keys(eng,pool,2,required);
        if required && !ok(e) { return false; }
        check(ok(e),"auto initialization");
        var a = wrt::Store {};
        var b = wrt::Store {};
        var c = wrt::Store {};
        var d = wrt::Store {};
        check(ok(wrt::store_init_with_keys(a,eng,pool)) && ok(wrt::store_init_with_keys(b,eng,pool)),"lease first pair");
        let ka = wrt::store_pkey(a,pool);
        let kb = wrt::store_pkey(b,pool);
        if ka == 0 {
            check(!required && kb == 0 && ok(wrt::close_protection_keys(pool)),"unsupported fallback");
            return false;
        }
        check(kb != 0 && ka != kb,"exclusive keys");
        let third = wrt::store_init_with_keys(c,eng,pool);
        if required {
            check(!ok(third) && c.store_id == 0 && third.msg == "memory protection keys (MPK) exhausted: no exclusive protection key available for Store","required exhaustion");
        } else {
            check(ok(third) && c.store_id != 0 && wrt::store_pkey(c,pool) == 0,"auto fallback");
        }
        check(!ok(wrt::close_protection_keys(pool)),"reject live close");
        check(ok(wrt::release_store_key(a,pool)) && !ok(wrt::release_store_key(a,pool)),"release once");
        check(ok(wrt::store_init_with_keys(d,eng,pool)) && wrt::store_pkey(d,pool) == ka &&
            wrt::store_pkey(b,pool) == kb && wrt::store_pkey(a,pool) == 0,"reuse exclusive slot");
        check(ok(wrt::release_store_key(b,pool)) && ok(wrt::release_store_key(d,pool)),"return keys");
        check(ok(wrt::close_protection_keys(pool)),"free kernel keys");
        return true;
    }
    let active = exercise(true);
    let argv = args();
    if argv.len > 1 {
        check(argv[1] == (if active { "active" } else { "unsupported" }),"Rust and Goose kernel support");
    }
    check(exercise(false) == active,"required and auto agree on kernel support");
    if argv.len >= 3 { check_native(eng,argv[2],active,argv.len == 4 && argv[3] == "rust"); }
    if active { check_access(eng); check_mapping(eng); print("MPK guard, exclusive leases, exhaustion, fallback and reuse passed"); }
    else { print("MPK unavailable, checked required rejection and automatic fallback only"); }
}

fn check_access(eng: const wrt::Engine&) {
    var pool = wrt::ProtectionKeys {};
    check(ok(wrt::open_protection_keys(eng,pool,4,true)),"guard pool");
    var a = wrt::Store {};
    var b = wrt::Store {};
    var c = wrt::Store {};
    check(ok(wrt::store_init_with_keys(a,eng,pool)) && ok(wrt::store_init_with_keys(b,eng,pool)) &&
        ok(wrt::store_init_with_keys(c,eng,pool)),"lease three keys");
    let ka = wrt::store_pkey(a,pool);
    let kb = wrt::store_pkey(b,pool);
    let kc = wrt::store_pkey(c,pool);
    check(ka != kb && ka != kc && kb != kc,"three distinct keys");
    let orig = wrt::view_io(21,0,0,0);
    let host = (orig & ~(3 << (kb*2))) | (3 << (kc*2));
    check(wrt::view_io(22,0,host,0) == 0,"set host mask");
    fn guest_call(access: wrt::KeyAccess) -> wtype::Error {
        let guest = wrt::view_io(21,0,0,0);
        check((guest&3) == 0 && ((guest>>(ka*2))&3) == 0 && ((guest>>(kb*2))&3) == 3 &&
            ((guest>>(kc*2))&3) == 3,"guest permissions");
        fn callback() -> wtype::Error {
            check(wrt::view_io(21,0,0,0) == host,"host callback mask");
            return wtype::err_new(wtype::ErrorKind.Host,"callback failed");
        }
        let err = wrt::with_host_keys(access,callback);
        check(!ok(err) && wrt::view_io(21,0,0,0) == guest,"resume guest after callback error");
        return err;
    }
    let result = wrt::with_guest_keys(a,pool,guest_call);
    check(result.msg == "callback failed" && wrt::view_io(21,0,0,0) == host,"restore after error");
    check(wrt::view_io(22,0,orig,0) == 0,"restore test thread");
    check(ok(wrt::release_store_key(a,pool)) && ok(wrt::release_store_key(b,pool)) &&
        ok(wrt::release_store_key(c,pool)) && ok(wrt::close_protection_keys(pool)),"close guard pool");
}

// Same host_touch, rw_and_call and oob as the Rust hardware test.
// Import the private mapping to run the functions in the interpreter.
fn check_mapping(eng: wrt::Engine&) {
    var pool = wrt::ProtectionKeys {};
    check(ok(wrt::open_protection_keys(eng,pool,2,true)),"mapping pool");
    let m,compiled = wrt::engine_compile_module(eng,[
        0,97,115,109,1,0,0,0,1,16,3,96,1,127,1,127,96,2,127,127,1,127,96,0,1,127,
        2,30,2,3,101,110,118,10,104,111,115,116,95,116,111,117,99,104,0,0,3,101,110,118,3,109,
        101,109,2,1,1,4,3,3,2,1,2,7,21,2,11,114,119,95,97,110,100,95,99,97,108,108,
        0,1,3,111,111,98,0,2,10,31,2,19,0,32,0,32,1,54,2,0,32,0,40,2,0,32,
        1,16,0,106,11,9,0,65,160,141,6,40,2,0,11,
    ]);
    check(ok(compiled),"compile");
    fn execute(engine: wrt::Engine&, s: wrt::Store&, v: wrt::MemoryViews&, keys: const wrt::ProtectionKeys&) -> wtype::Error {
        let mask = wrt::view_io(21,0,0,0);
        let mem,e = wrt::create_view_memory(s,v,wtype::MemoryType { limits: wtype::Limits { 1,true,4 }, .. });
        check(ok(e),"private mapping");
        let base = s.mems[mem.addr].view_base;
        let key = wrt::store_pkey(s,keys);
        check(key != 0 && mapping_key(base) == key,"kernel mapping key");
        wrt::store_define_link(s,"env","mem",wrt::ExternVal { kind: wtype::ExternalKind.Memory, addr: mem.addr });
        check(ok(wrt::store_add_host_func(engine,s,"env","host_touch",1,2,[wtype::vt_i32()],[wtype::vt_i32()])),"host import");
        let inst,ei = wrt::instantiate_module(engine,s,m);
        check(ok(ei),"instantiate");
        let f,found = wrt::store_instance_export(s,inst,"rw_and_call");
        let oob,got = wrt::store_instance_export(s,inst,"oob");
        check(found && got,"exports");
        fn touch(st: wrt::Store&, kind: u32, id: u32) -> wtype::Error {
            check(kind == 1 && id == 2 && wrt::view_io(21,0,0,0) == mask,"host callback");
            let x = st.stack.pop();
            st.stack.push(wtype::val_u32((x.lo as u32)+1));
            return wtype::err_ok();
        }
        let ret = wrt::invoke_with_keys(engine,s,keys,f.addr,[wtype::val_i32(16),wtype::val_i32(100)],touch);
        check(ret.kind == wrt::OutcomeKind.Returned && s.last_results[ret.results_start].lo == 201,"guest result");
        let empty: wtype::Value[0] = [];
        s.quantum = 1;
        s.pause_after_host = true;
        var step = wrt::invoke_with_keys(engine,s,keys,f.addr,[wtype::val_i32(16),wtype::val_i32(101)],touch);
        check(step.kind == wrt::OutcomeKind.Paused && wrt::view_io(21,0,0,0) == mask,"quantum pause");
        check(wrt::invoke_with_keys(engine,s,keys,oob.addr,empty,touch).kind == wrt::OutcomeKind.Error,"no second entry while paused");
        s.quantum = 0;
        step = wrt::resume_with_keys(engine,s,keys,touch);
        check(step.kind == wrt::OutcomeKind.Paused && wrt::view_io(21,0,0,0) == mask,"host pause");
        step = wrt::resume_with_keys(engine,s,keys,touch);
        check(step.kind == wrt::OutcomeKind.Returned && s.last_results[step.results_start].lo == 203 &&
            wrt::view_io(21,0,0,0) == mask,"resume result");
        check(wrt::resume_with_keys(engine,s,keys,touch).kind == wrt::OutcomeKind.Error,"stale resume");
        s.quantum = 1;
        step = wrt::invoke_with_keys(engine,s,keys,oob.addr,empty,touch);
        check(step.kind == wrt::OutcomeKind.Paused,"pre-cancellation pause");
        s.cancelled = true;
        step = wrt::resume_with_keys(engine,s,keys,touch);
        check(step.kind == wrt::OutcomeKind.Error && step.err.msg == "execution cancelled" &&
            wrt::view_io(21,0,0,0) == mask && s.frames.len == 0,"cancel and unwind");
        s.quantum = 0;
        s.cancelled = false;
        let trap = wrt::invoke_with_keys(engine,s,keys,oob.addr,empty,touch);
        check(trap.err.trap_code == wtype::TrapCode.MemoryOutOfBounds && wrt::view_io(21,0,0,0) == mask,"trap restoration");
        let _,grew = wrt::mem_grow(s,mem.addr,1);
        check(grew,"grow keyed mapping");
        check(mapping_key(base+100000) == key,"grown page key");
        let next = wrt::invoke_with_keys(engine,s,keys,f.addr,[wtype::val_i32(100000),wtype::val_i32(200)],touch);
        check(next.kind == wrt::OutcomeKind.Returned && s.last_results[next.results_start].lo == 401,"grown memory result");
        return wtype::err_ok();
    }
    check(ok(wrt::with_keyed_views(eng,pool,execute)) && ok(wrt::close_protection_keys(pool)),"mapping teardown");
}

// Read the kernel's VMA tags, independently of the pool bookkeeping.
fn mapping_key(address: i64) -> i64 {
    var data: u8[>..] = [];
    let dir = wwasi::native_preopen("/proc/self");
    check(dir >= 0,"open process directory");
    let fd = wwasi::native_open("smaps",dir,0);
    let _ = wwasi::native_ctl(dir,0,0);
    check(fd >= 0,"open smaps");
    var buf: u8[4096] = [0;4096];
    while data.len < 4194304 {
        let n = wwasi::native_read(buf,fd,data.len,0);
        check(n >= 0,"read smaps");
        if n == 0 { break; }
        data.append(buf[..n]);
    }
    let _ = wwasi::native_ctl(fd,0,0);
    var selected = false;
    for line in split(data,'\n') {
        if selected && starts_with(line,"ProtectionKey:") {
            let key,valid = parse_int(trim(line[14..]));
            if valid { return key; }
            return -1;
        }
        let field,_,space = split_once(line,' ');
        if !space { continue; }
        let low,high,range = split_once(field,'-');
        if !range { continue; }
        let begin,valid_low = parse_int(low,16);
        let end,valid_high = parse_int(high,16);
        selected = valid_low && valid_high && begin <= address && address < end;
    }
    return -1;
}

// Exercise a fresh native image through the component host, including
// a real host yield between memory.grow and a store to the new page.
fn check_native(eng: wrt::Engine&, path: const u8[:], active: bool, rust: bool) {
    var raw: u8[>..] = [];
    var version: u8[>..] = [];
    var image = waot::ModuleImage {};
    waot::store_version(waot::StoreProfile { fuel: true, .. },version);
    check(read_file(path,raw) && waot::module_envelope(raw,version,image).len == 0,"read native module");
    var pool = wrt::ProtectionKeys {};
    if active { check(ok(wrt::open_protection_keys(eng,pool,3,true)),"native key pool"); }
    var peer1 = wrt::Store {};
    var peer2 = wrt::Store {};
    if active {
        check(ok(wrt::store_init_with_keys(peer1,eng,pool)) && ok(wrt::store_init_with_keys(peer2,eng,pool)),"peer leases");
    }
    let deny1 = 3 << (2*wrt::store_pkey(peer1,pool));
    let deny2 = 3 << (2*wrt::store_pkey(peer2,pool));
    var address: i64 = 0;
    var abandon = false;
    fn execute(engine: wrt::Engine&, s: wrt::Store&, v: wrt::MemoryViews&, keys: const wrt::ProtectionKeys&) -> wtype::Error {
        var bindings = wcomp::ComponentLinker {};
        var table = wcomp::ResourceTable {};
        var inst = wcomp::ComponentInstance { bindings: bindings,resources: table, .. };
        let mapped = wcomp::native_modules(engine,inst,raw,[image],[0]);
        check(mapped.kind == wcomp::ComponentErrorKind.None,"native mapping");
        let key = wrt::store_pkey(s,keys);
        fn change_mask(n: i64) -> bool { return key == 0 || wrt::view_io(22,0,n,0) == 0; }
        fn has_mask(n: i64) -> bool { return key == 0 || wrt::view_io(21,0,0,0) == n; }
        let original = if key == 0 { 0 } else { wrt::view_io(21,0,0,0) };
        let mask = (original|deny1)& ~deny2;
        let other = (original|deny2)& ~deny1;
        check((key == 0 || mask != other) && change_mask(mask),"initial host permissions");
        let sig = [wtype::vt_i32()];
        s.budget.has_fuel = true;
        s.budget.fuel = 1000000;
        check(ok(wrt::store_add_host_func(engine,s,"host","touch",wrt::HOST_COMPONENT,1,sig,sig)),"native import");
        let owner = wrt::view_io(15,0,0,0);
        var callback_thread = owner;
        var working = false;
        fn touch(kind: u32, id: u32) -> wtype::Error {
            check(wrt::view_io(15,0,0,0) == callback_thread,"native callback thread");
            let expected = if working { other } else { mask };
            check(kind == wrt::HOST_COMPONENT && id == 1 && has_mask(expected),"native callback mask");
            check(s.stack.pop().lo == (if working { 400 } else { 100 }),"native input");
            s.stack.push(wtype::val_i32(if working { 410 } else { 101 }));
            s.pause_after_host = true;
            return wtype::err_ok();
        }
        let group = wcomp::new_bag(inst.bindings);
        let bound = wcomp::bind_native(engine,s,inst,0,group,touch);
        check(bound.kind == wcomp::ComponentErrorKind.None,"native bind");
        address = inst.native_memories[0].base;
        check(s.private_key == key && (key == 0 || mapping_key(address) == key),"native mapping key");
        fn lookup(name: const u8[:]) -> u32 {
            let at = wcomp::binding_index(inst.bindings,group,name,wcomp::CORE_FUNC,false);
            check(at >= 0,"find native export");
            return s.funcs[inst.bindings.members[at].index].host_id;
        }
        var poll = wwasi::NativePoll { enabled: true, .. };
        let grow = lookup("grow");
        let previous = inst.native_active;
        check(ok(wcomp::start_native_export(s,inst,grow,poll,touch)) && poll.waiting &&
            has_mask(mask),"park native stack");
        fn unexpected() -> wtype::Error { exit(12); return wtype::err_ok(); }
        check(!ok(wcomp::with_native_owner(s,inst,unexpected)) && poll.waiting,"reject parked owner transfer");
        check(key == 0 || mapping_key(address+100000) == key,"native growth key");
        check(change_mask(other),"change host mask while parked");
        check(ok(wcomp::drive_native_export(s,inst,grow,0,previous,[],poll,wtype::err_ok(),touch)) &&
            !poll.waiting && s.stack.pop().lo == 201 && has_mask(other),"native resume");
        let trap = wcomp::native_export(s,inst,lookup("oob"),touch);
        check(!ok(trap) && starts_with(trap.msg,"out of bounds memory access") && has_mask(other),"native trap");
        check(ok(wcomp::native_export(s,inst,lookup("read"),touch)) && s.stack.pop().lo == 101,"post-trap native result");
        fn moved() -> wtype::Error {
            callback_thread = wrt::view_io(15,0,0,0);
            check(callback_thread > 0 && callback_thread != owner && has_mask(other),"worker host mask");
            check(key == 0 || (s.key_thread == callback_thread && wrt::store_pkey(s,keys) == key),"worker lease");
            check(!ok(wcomp::with_native_owner(s,inst,unexpected)),"reject nested transfer");
            check(change_mask(mask),"worker private host mask");
            let parked = lookup("resume_read");
            check(ok(wcomp::start_native_export(s,inst,parked,poll,touch)) && poll.waiting &&
                has_mask(mask),"worker parked call");
            if abandon { return wtype::err_ok(); }
            check(ok(wcomp::drive_native_export(s,inst,parked,0,previous,[],poll,wtype::err_ok(),touch)) &&
                !poll.waiting && s.stack.pop().lo == 101 && has_mask(mask),"worker resumed call");
            return wcomp::native_export(s,inst,lookup("oob"),touch);
        }
        let moved_trap = wcomp::with_native_owner(s,inst,moved);
        if abandon {
            check(!ok(moved_trap) && moved_trap.msg == "native Store worker abandoned a parked call" &&
                inst.native_modules.len == 0 && inst.native_async_roots == 0 && has_mask(other) &&
                wrt::view_io(15,0,0,0) == owner && change_mask(original),"drop on destination");
            return wtype::err_ok();
        }
        check(!ok(moved_trap) && starts_with(moved_trap.msg,"out of bounds memory access") &&
            has_mask(other) && wrt::view_io(15,0,0,0) == owner && (key == 0 || s.key_thread == owner),
            "owner restored after trap");
        callback_thread = owner;
        check(ok(wcomp::native_export(s,inst,lookup("read"),touch)) && s.stack.pop().lo == 101,"reuse returned Store");
        // The owner permits peer1 under this mask. Tag the mapping with
        // that peer's key so the in-bounds load faults only in the guest.
        // Unlike the explicit OOB case this must report a real fault PC.
        s.native_signal_recovery = true;
        if key != 0 {
            let peer = wrt::store_pkey(peer1,pool);
            check(wrt::view_io(26,address,131072,peer) == address,"tag memory with peer key");
            let fault = wcomp::start_native_export(s,inst,lookup("read"),poll,touch);
            check(!ok(fault) && starts_with(fault.msg,"out of bounds memory access\nwasm backtrace:") &&
                find(fault.msg,"`read`+0x") >= 0 &&
                poll.fault_pc != 0 && !poll.waiting && inst.native_depth == 0 && has_mask(other),"recover guest page fault");
            let site = poll.fault_pc;
            // Indirect calls prevent inlining. The Goose producer uses
            // parked stack segments here, while Rust uses active frames.
            for _ in 2 {
                let nested = wcomp::start_native_export(s,inst,lookup("outer_sig"),poll,touch);
                let frames = wcomp::native_callback_backtrace(inst);
                let inner = find(frames,"`inner_sig`");
                let mid = find(frames,"`mid_sig`");
                let outer = find(frames,"`outer_sig`");
                check(!ok(nested) && poll.fault_pc != 0 && inner >= 0 && inner < mid && mid < outer &&
                    inst.native_callers.len == 3 && has_mask(other),"three guest frames on signal");
                let again = wcomp::start_native_export(s,inst,lookup("read"),poll,touch);
                check(!ok(again) && poll.fault_pc == site && inst.native_callers.len == 1,
                    "no stale callers after fault");
            }
            check(wrt::view_io(26,address,131072,key) == address && change_mask(mask),"restore before callback");
            let resume = lookup("resume_read");
            check(ok(wcomp::start_native_export(s,inst,resume,poll,touch)) && poll.waiting &&
                poll.fault_pc == 0 && has_mask(mask),"park before fault");
            check(change_mask(other) && wrt::view_io(26,address,131072,peer) == address,"retag parked page");
            let resumed = wcomp::drive_native_export(s,inst,resume,0,previous,[],poll,wtype::err_ok(),touch);
            // The optimizing Rust producer can inline read into resume_read.
            let direct = poll.fault_pc == site && find(resumed.msg,"`read`+0x") >= 0;
            let inlined = rust && poll.fault_pc != 0 && poll.fault_pc != site &&
                find(resumed.msg,"`resume_read`+0x") >= 0;
            check(!ok(resumed) && starts_with(resumed.msg,"out of bounds memory access") && (direct || inlined) &&
                !poll.waiting && inst.native_depth == 0 && has_mask(other),"recover nested fault after resume");
            check(wrt::view_io(26,address,131072,key) == address,"restore owner key");
        }
        check(ok(wcomp::start_native_export(s,inst,lookup("read"),poll,touch)) && poll.fault_pc == 0 &&
            s.stack.pop().lo == 101 && has_mask(other) && inst.native_callers.len == 0,"post-signal native result");
        // A yield before a debit has no pending import to finish. Switch
        // host permissions between polls, then suspend in an import too.
        working = true;
        let work = lookup("work");
        let sum = lookup("sum_with_gc");
        poll.fuel_interval = 200;
        check(change_mask(mask),"work mask");
        s.stack.push(wtype::val_i32(400));
        check(ok(wcomp::start_native_export(s,inst,work,poll,touch)) && poll.waiting && poll.pending_debit != 0 &&
            has_mask(mask),"fuel pending");
        check(change_mask(other),"second work mask");
        var callbacks: i64 = 0;
        while poll.waiting {
            if poll.pending_debit == 0 { callbacks += 1; }
            check(ok(wcomp::drive_native_export(s,inst,work,0,previous,[],poll,wtype::err_ok(),touch)) &&
                has_mask(other),"fuel resume");
        }
        check(callbacks == 1 && s.stack.pop().lo == 810,"fuel callback result");
        s.native_signal_recovery = false;
        // Compare an unsliced call to the same loop with copying GC
        // during the first three fuel yields.
        s.budget.fuel = 10000000;
        s.stack.push(wtype::val_i32(5000));
        check(ok(wcomp::native_export(s,inst,sum,touch)) && s.stack.pop().lo == 12503079,"unsliced sum");
        let remaining = s.budget.fuel;
        poll.fuel_interval = 500;
        s.budget.fuel = 10000000;
        s.stack.push(wtype::val_i32(5000));
        check(ok(wcomp::start_native_export(s,inst,sum,poll,touch)),"start sliced sum");
        var yields: i64 = 0;
        while poll.waiting {
            yields += 1;
            check(poll.pending_debit != 0 && yields < 5000,"bounded sum polls");
            if yields <= 3 { check(ok(wcomp::collect_native_caller(inst,poll)),"fuel GC"); }
            check(ok(wcomp::drive_native_export(s,inst,sum,0,previous,[],poll,wtype::err_ok(),touch)) &&
                has_mask(other),"resume after GC");
        }
        check(yields >= 5 && s.stack.pop().lo == 12503079 && s.budget.fuel == remaining,"sliced sum and exact fuel");
        s.budget.fuel = 1000;
        s.stack.push(wtype::val_i32(50000));
        var err = wcomp::start_native_export(s,inst,sum,poll,touch);
        check(ok(err) && poll.waiting,"yield before exhaustion");
        while poll.waiting { err = wcomp::drive_native_export(s,inst,sum,0,previous,[],poll,wtype::err_ok(),touch); }
        check(!ok(err) && starts_with(err.msg,"out of fuel") && s.budget.fuel < 500,"real fuel trap");
        s.budget.fuel = 0xffffffffffffffff;
        poll.fuel_interval = 1;
        s.stack.push(wtype::val_i32(4));
        check(ok(wcomp::start_native_export(s,inst,sum,poll,touch)) && poll.waiting,"tiny interval");
        var tiny: i64 = 0;
        while poll.waiting {
            tiny += 1;
            check(tiny < 16 && ok(wcomp::drive_native_export(s,inst,sum,0,previous,[],poll,wtype::err_ok(),touch)),"tiny interval progress");
        }
        check(s.stack.pop().lo == 589 && s.budget.fuel > 0x7fffffffffffffff &&
            s.budget.fuel < 0xffffffffffffffff,"tiny interval result and full budget");
        for i in 2 {
            s.budget.fuel = 1000000;
            s.stack.push(wtype::val_i32(400));
            check(ok(wcomp::start_native_export(s,inst,work,poll,touch)) && poll.pending_debit != 0,"suspend for abort");
            s.cancelled = i == 0;
            if i == 1 { s.budget.fuel = poll.pending_debit-1; }
            let before = s.budget.fuel;
            err = wcomp::drive_native_export(s,inst,work,0,previous,[],poll,wtype::err_ok(),touch);
            let reason = if i == 0 { "execution interrupted" } else { "out of fuel" };
            check(!ok(err) && starts_with(err.msg,reason) && !poll.waiting && s.budget.fuel == before &&
                inst.native_depth == 0 && has_mask(other),"cancel or reduce fuel while parked");
            s.cancelled = false;
        }
        s.budget.fuel = 1000000;
        check(ok(wcomp::native_export(s,inst,lookup("read"),touch)) && s.stack.pop().lo == 101,"reuse after abort");
        check(change_mask(mask),"restore first mask");
        if s.keyed_worker {
            s.stack.push(wtype::val_i32(400));
            check(ok(wcomp::start_native_export(s,inst,work,poll,touch)) && poll.pending_debit != 0,"drop during fuel yield");
        } else {
            working = false;
            poll.fuel_interval = 0;
            check(ok(wcomp::start_native_export(s,inst,lookup("park"),poll,touch)) && poll.waiting,"park before drop");
        }
        check(change_mask(other),"change host mask before drop");
        wcomp::release_native(inst);
        check(has_mask(other) && change_mask(original),"drop parked stack");
        return wtype::err_ok();
    }
    var plain = wrt::Store {};
    wrt::store_init(plain,eng);
    var views = wrt::MemoryViews {};
    var empty = wrt::ProtectionKeys {};
    check(ok(execute(eng,plain,views,empty)),"ordinary native Store");
    print("Native fuel slicing, suspended collection, cancellation and reuse passed");
    var dropped = wrt::Store {};
    wrt::store_init(dropped,eng);
    abandon = true;
    check(ok(execute(eng,dropped,views,empty)),"abandoned worker call");
    abandon = false;
    print("Linked native owner transfer, callback, parked refusal, teardown and reuse passed");
    if !active { return; }
    check(ok(wrt::with_keyed_views(eng,pool,execute)),"native lease");
    check(mapping_key(address) == -1,"local unmap before reuse");
    check(ok(wrt::with_keyed_worker(eng,pool,execute)),"worker lease");
    print("Native guest signal recovery, nested fault PC, callback resume and Store reuse passed");
    check(mapping_key(address) == -1,"unmap before key reuse");
    check(ok(wrt::release_store_key(peer1,pool)) && ok(wrt::release_store_key(peer2,pool)) &&
        ok(wrt::close_protection_keys(pool)),"release peers");
    print("Native MPK mapping, growth, callback, poll, trap and teardown passed");
}
