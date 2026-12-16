// Exercise the Linux ARM64 signal path on the original Store guard guest.
// Give Wasm a 2 MiB logical stack with only the final 192 KiB committed.
import std;
import binary;
import wasi.native;
import os;
import wasi.store_machine;
import wasi.command_platform;
import types.error;
import types.features;
import decode.module;
import runtime.store;
import component.linker;
import component.native;
import component.resource;
import component.error;
import aot.serialized;
import aot.store_metadata;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print("ARM64 guard: ",label); exit(1); }
}


fn check_reactor() {
    var empty: u8[0] = [];
    let ep = wwasi::native_reactor(0,0,0,0,empty);
    check(ep >= 0,"epoll_create");
    let ids: u64[2] = [0x1234567887654321,0xdeadbeef11223344];
    var fds: i64[2] = [0;2];
    for id,i in ids {
        let fd = wwasi::native_reactor(1,0,0,0,empty);
        check(fd >= 0,"eventfd");
        fds[i] = fd;
        var event: u8[>..] = [];
        binary::write_u32le(event,1);
        binary::write_u64le(event,id);
        check(wwasi::native_reactor(4,ep,fd,1,event) == 0,"epoll_ctl");
        check(wwasi::native_reactor(6,0,fd,0,empty) == 0,"wake");
    }
    var events: u8[24] = [0;24];
    check(wwasi::native_reactor(5,ep,0,1000,events) == 2,"epoll_wait");
    let first = binary::u64le(events,4);
    let next = binary::u64le(events,16);
    check(binary::u32le(events,0) == 1 && binary::u32le(events,12) == 1 &&
        ((first == ids[0] && next == ids[1]) || (first == ids[1] && next == ids[0])),"packed event data");
    for fd in fds {
        check(wwasi::native_reactor(7,0,fd,0,empty) == 0,"drain");
        let _ = wwasi::native_ctl(fd,0,0);
    }
    check(wwasi::native_reactor(5,ep,0,0,events) == 0,"empty poll");
    let _ = wwasi::native_ctl(ep,0,0);
    print("ARM64 reactor preserved both packed event IDs");
}

fn main() {
    check_reactor();
    var module = wdec::Module {};
    var eng = wrt::Engine { pool: module, .. };
    let init = wrt::engine_init(eng,wtype::config_all_phase3());
    check(wtype::err_is_ok(init),"engine");
    let argv = args();
    var raw: u8[>..] = [];
    var version: u8[>..] = [];
    var image = waot::ModuleImage {};
    waot::store_version(waot::StoreProfile {},version,false,[],waot::StoreTarget.LinuxA64);
    check(read_file(argv[1],raw) && waot::module_envelope(raw,version,image).len == 0,"image");
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    s.native_signal_recovery = true;
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings,resources: table, .. };
    let mapped = wcomp::native_modules(eng,inst,raw,[image],[0]);
    check(mapped.kind == wcomp::ComponentErrorKind.None,mapped.message);
    let group = wcomp::new_bag(inst.bindings);
    fn host(kind: u32, addr: u32) -> wtype::Error {
        return wtype::err_new(wtype::ErrorKind.Host,"unexpected import");
    }
    let bound = wcomp::bind_native(eng,s,inst,0,group,host);
    check(bound.kind == wcomp::ComponentErrorKind.None,bound.message);
    fn lookup(name: const u8[:]) -> u32 {
        let at = wcomp::binding_index(inst.bindings,group,name,wcomp::CORE_FUNC,false);
        check(at >= 0,"export");
        return s.funcs[inst.bindings.members[at].index].host_id;
    }
    let overflow = lookup("outer_overflow");
    let ping = lookup("ping");
    let reserved = wwasi::native_store_memory(0,0);
    check(reserved > 0,"stack reservation");
    let top = reserved+2097152;
    let low = top-196608;
    check(wwasi::native_store_memory(low,196608) == low,"stack commit");
    let ex = inst.native_funcs[overflow];
    let at = inst.native_offsets[ex.index];
    let bounds = inst.native_layouts[ex.index];
    let buf = inst.native_offsets[ex.index+1]-at-waot::STORE_CALL_BYTES;
    let frame = inst.native_frames[at..];
    wwasi::put64(frame,wwasi::CTX+40,reserved as u64);
    wwasi::put64(frame,288,top as u64);
    wwasi::put64(frame,320,bounds.base+(buf as u64));
    wwasi::put64(frame,328,bounds.base+(buf as u64)+8);
    wwasi::put64(frame,buf,0);
    let previous = inst.native_active;
    wcomp::activate_native(inst,ex.index);
    inst.native_busy[ex.index] = true;
    inst.native_depth += 1;
    var poll = wwasi::NativePoll {};
    let e = wcomp::drive_native_export(s,inst,overflow,0,previous,[],poll,wtype::err_ok(),host);
    check(!wtype::err_is_ok(e) && starts_with(e.msg,"call stack exhausted"),e.msg);
    check(poll.fault_pc != 0 && inst.native_callers.len == 1 &&
        inst.native_callers.addresses[0] == poll.fault_pc && find(e.msg,"inner_overflow") >= 0,e.msg);
    check(wwasi::native_store_release(reserved,4328521728) == 0,"stack release");
    let ok = wcomp::native_export(s,inst,ping,host);
    check(wtype::err_is_ok(ok) && s.stack.pop().lo == 77,"ping after overflow");
    wcomp::release_native(inst);
    print("ARM64 stack guard recovered at inner_overflow and ping returned 77");
}
