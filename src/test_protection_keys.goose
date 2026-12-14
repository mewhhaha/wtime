// Port of wave2_runtime::mpk_key_exhaustion and mpk::tests::mpk_pool.
import std;
import os;
import wasi.native;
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
