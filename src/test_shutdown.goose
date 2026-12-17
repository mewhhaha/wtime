import std;
import os;
import runtime.view_io;
import wasi.native;
import wasi.reactor;
import wasi.reactor_io;
import wasi.shutdown;

// Callback state must be shared, since signal delivery runs on a worker.
// The token encodes an aligned address and a choice of test callback.
fn notify(hub: wwasi::ShutdownHub, token: u64) -> i64 {
    let p = (token & ~7) as i64;
    let action = token & 7;
    if action == 3 {
        let _ = wrt::view_atomic(p,24,8,2,1,0);
        assert(false);
    }
    if action == 1 {
        assert(wwasi::shutdown_callback_error(hub) == -1);
        let _ = wrt::view_atomic(p,8,8,2,1,0);
        return -5;
    }
    if action == 2 {
        assert(wwasi::shutdown_callback_error(hub) == -5);
        var nested,rc = wwasi::shutdown_install(hub);
        assert(rc == 0 && !wwasi::shutdown_triggered(nested));
        wwasi::shutdown_drop(nested);
        let _ = wrt::view_atomic(p,16,8,2,1,0);
    }
    let _ = wrt::view_atomic(p,0,8,2,1,0);
    return 0;
}

fn checkpoint(label: const u8[:]) {
    print(label);
    var ack: u8[>..] = [];
    assert(read_stdin(ack,1) && ack.len == 1);
}

fn main() {
    if wwasi::dispatch_shutdown_worker(notify) { return; }
    let p = wwasi::native_store_heap(32);
    assert(p > 0);
    let token = p as u64;
    checkpoint("initial");
    var hub,rc = wwasi::shutdown_open();
    assert(rc == 0);
    let other,busy = wwasi::shutdown_open();
    assert(busy == -16 && other.address == 0);
    var first,err = wwasi::shutdown_install(hub,token);
    assert(err == 0 && !wwasi::shutdown_triggered(first));
    var flag = wwasi::shutdown_flag(first);
    wwasi::shutdown_trigger(first);
    wwasi::shutdown_trigger(first);
    assert(wwasi::shutdown_triggered(first) && wwasi::shutdown_flag_set(flag));
    assert(wwasi::reactor_load(p,0) == 1);
    wwasi::shutdown_drop(first);
    assert(wwasi::shutdown_flag_set(flag));
    wwasi::shutdown_drop_flag(flag);

    var shared = wwasi::shutdown_new_flag();
    var panicking,e1 = wwasi::shutdown_install(hub,token+3);
    var failed,e3 = wwasi::shutdown_install(hub,token+1);
    var second,e2 = wwasi::shutdown_install(hub,token+2,shared);
    assert(e1 == 0 && e2 == 0 && e3 == 0 && !wwasi::shutdown_flag_set(shared));
    assert(wwasi::shutdown_close(hub) == -16);
    checkpoint("listeners");
    let deadline = clock_ns()+2000000000;
    while wwasi::reactor_load(p,0) < 2 && clock_ns() < deadline { sleep_ms(1); }
    assert(wwasi::shutdown_flag_set(shared) && wwasi::shutdown_triggered(second));
    assert(wwasi::shutdown_triggered(failed));
    assert(wwasi::shutdown_triggered(panicking));
    assert(wwasi::shutdown_callback_error(hub) == -5);
    assert(wwasi::reactor_load(p,8) == 1 && wwasi::reactor_load(p,16) == 1);

    var third,e4 = wwasi::shutdown_install(hub,token);
    assert(e4 == 0 && !wwasi::shutdown_triggered(third));
    checkpoint("again");
    let later = clock_ns()+2000000000;
    while wwasi::reactor_load(p,0) < 3 && clock_ns() < later { sleep_ms(1); }
    assert(wwasi::shutdown_triggered(third));
    assert(wwasi::reactor_load(p,0) == 3 && wwasi::reactor_load(p,8) == 1 && wwasi::reactor_load(p,16) == 1);
    assert(wwasi::reactor_load(p,24) == 1);
    wwasi::shutdown_drop(third);
    wwasi::shutdown_drop(panicking);
    wwasi::shutdown_drop(failed);
    wwasi::shutdown_drop(second);
    wwasi::shutdown_drop_flag(shared);
    assert(wwasi::shutdown_close(hub) == 0);
    checkpoint("restored");
    var again,opened = wwasi::shutdown_open();
    assert(opened == 0);
    var last,installed = wwasi::shutdown_install(again);
    assert(installed == 0 && !wwasi::shutdown_triggered(last));
    checkpoint("reinstalled");
    let end = clock_ns()+2000000000;
    while !wwasi::shutdown_triggered(last) && clock_ns() < end { sleep_ms(1); }
    assert(wwasi::shutdown_triggered(last));
    wwasi::shutdown_drop(last);
    assert(wwasi::shutdown_close(again) == 0);
    assert(wwasi::native_store_release(p,32) == 0);
    checkpoint("done");
}
