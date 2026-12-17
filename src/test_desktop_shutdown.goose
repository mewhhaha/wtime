import std;
import os;
import wasi.native;
import wasi.host_system;
import wasi.shutdown;
import wasi.desktop_shutdown;
import wasi.reactor_io;
import platform.call;
import platform.files;

fn notify(hub: wwasi::ShutdownHub, token: u64) -> i64 {
    let p = (token & ~7) as i64;
    let sequence = wwasi::reactor_load(p,0);
    assert(sequence+1 == (token & 7));
    wwasi::reactor_store(p,0,sequence+1);
    if sequence == 1 { return -5; }
    if sequence == 2 {
        assert(wwasi::shutdown_callback_error(hub) == -5);
        var nested,rc = wwasi::shutdown_install(hub);
        assert(rc == 0 && !wwasi::shutdown_triggered(nested));
        wwasi::shutdown_drop(nested);
    }
    return 0;
}

fn receive(owner: const wwasi::ShutdownLoop&) {
    assert(wwasi::shutdown_loop_poll(owner,0,notify) == 0);
    if wwasi::WINDOWS_PATHS && args().len < 2 {
        // Windows CI can run without an attached console. Deliver to
        // the same event that the native console handler sets.
        assert(wosapi::call(wosapi::WINDOWS_SetEvent,owner.fd-wosapi::WAIT_EVENT) != 0);
    } else { print("ready"); }
    assert(wwasi::shutdown_loop_poll(owner,5000,notify) == 1);
    assert(wwasi::shutdown_loop_poll(owner,0,notify) == 0);
}

fn main() {
    var owner = wwasi::ShutdownLoop {};
    assert(wwasi::shutdown_loop_open(owner) == 0);
    assert(wwasi::shutdown_loop_open(owner) == -16);
    let p = wwasi::native_store_heap(8);
    assert(p > 0);
    let base = p as u64;
    var one,e1 = wwasi::shutdown_install(owner.hub,base+1);
    assert(e1 == 0);
    var flag = wwasi::shutdown_flag(one);
    wwasi::shutdown_request(one,notify);
    wwasi::shutdown_request(one,notify);
    wwasi::shutdown_drop(one);
    assert(wwasi::shutdown_flag_set(flag));
    wwasi::shutdown_drop_flag(flag);

    var shared = wwasi::shutdown_new_flag();
    var two,e2 = wwasi::shutdown_install(owner.hub,base+2);
    var three,e3 = wwasi::shutdown_install(owner.hub,base+3,shared);
    assert(e2 == 0 && e3 == 0 && !wwasi::shutdown_flag_set(shared));
    assert(wwasi::shutdown_loop_close(owner) == -16);
    receive(owner);
    assert(wwasi::shutdown_flag_set(shared) && wwasi::shutdown_triggered(two));
    var four,e4 = wwasi::shutdown_install(owner.hub,base+4);
    assert(e4 == 0 && !wwasi::shutdown_triggered(four));
    receive(owner);
    assert(wwasi::reactor_load(p,0) == 4);
    wwasi::shutdown_drop(four);
    wwasi::shutdown_drop(three);
    wwasi::shutdown_drop(two);
    assert(wwasi::shutdown_loop_close(owner) == 0);
    assert(wwasi::shutdown_flag_set(shared));
    wwasi::shutdown_drop_flag(shared);
    let _ = wwasi::native_store_release(p,8);
    print("ok");
}
