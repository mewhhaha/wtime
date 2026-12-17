// Test-only host. Each export runs in a separate Goose activation, just
// like two threads calling into the public embedding library.
import wasi.reactor;
import wasi.reactor_io;

export fn test_open() -> i64 {
    let r,rc = wwasi::reactor_new();
    if rc != 0 { return rc; }
    let w = wwasi::reactor_waker(r);
    return w.address;
}

export fn test_armed(p: i64) -> i64 {
    wwasi::reactor_lock(p);
    let active = wwasi::reactor_load(p,88);
    wwasi::reactor_unlock(p);
    return active as i64;
}

export fn test_poll(p: i64, ns: i64) -> i64 {
    var events: wwasi::ReactorEvent[>..] = [];
    let rc = wwasi::reactor_poll(wwasi::OsReactor { p },events,ns);
    return if rc != 0 { rc } else { events.len };
}

export fn test_wake(p: i64) -> i64 {
    return wwasi::reactor_wake(wwasi::ReactorWaker { p });
}

export fn test_close(p: i64) {
    var r = wwasi::OsReactor { p };
    wwasi::reactor_close(r);
}

export fn test_release(p: i64) {
    var w = wwasi::ReactorWaker { p };
    wwasi::waker_close(w);
}

fn main() {}
