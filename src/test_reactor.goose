import std;
import component.channels;
import component.buffer_wakers;
import component.linker;
import component.resource;
import component.error;
import os;
import binary;
import runtime.memory_views;
import runtime.view_io;
import wasi.native;
import wasi.reactor;
import wasi.reactor_io;
import wasi.socket_io;

fn batch() {
    var addr: u8[28] = [0;28];
    let fd = wwasi::native_socket(0,2,2,addr);
    assert(fd >= 0);
    for position in [0,255,256,512] {
        var fds: u8[>..] = [];
        for i in 513 {
            binary::write_u32le(fds,if i == position { fd as u32 } else { 0xffffffff });
            binary::write_u32le(fds,4);
        }
        let start = clock_ns();
        let n = wwasi::poll_network(fds,200);
        let ms = (clock_ns()-start)/1000000;
        assert(ms < 150);
        assert(n == 1 && fds[position*8+6] == 4);
    }
    let _ = wwasi::native_ctl(fd,0,0);
}

fn bound_socket(addr: u8[:], kind: i64 = 1) -> i64 {
    addr[0] = 2;
    addr[4] = 127;
    addr[7] = 1;
    let fd = wwasi::native_socket(0,2,kind,addr);
    assert(fd >= 0);
    assert(wwasi::native_socket(1,fd,0,addr) == 0);
    assert(wwasi::native_socket(5,fd,0,addr) == 0);
    if kind == 1 { assert(wwasi::native_socket(3,fd,128,addr) == 0); }
    return fd;
}

fn connect_to(addr: u8[:]) -> i64 {
    let fd = wwasi::native_socket(0,2,1,addr);
    assert(fd >= 0);
    let status = wwasi::native_socket(2,fd,0,addr);
    assert(status == 0 || status == -115);
    assert(wwasi::wait_socket(fd,4,2000) == 1);
    assert(wwasi::native_socket(8,fd,0,addr) == 0);
    return fd;
}

fn close_fd(fd: i64) {
    assert(wwasi::native_ctl(fd,0,0) == 0);
}

fn pair() -> i64,i64 {
    var addr: u8[28] = [0;28];
    let listener = bound_socket(addr);
    let client = connect_to(addr);
    // A nonblocking client can finish connecting before the listener is readable.
    assert(wwasi::wait_socket(listener,1,2000) == 1);
    let server = wwasi::native_socket(4,listener,0,addr);
    assert(server >= 0);
    close_fd(listener);
    return client,server;
}

fn receive(fd: i64, data: const u8[:]) {
    var buf: u8[64] = [0;64];
    var empty: u8[0] = [];
    var pos: i64 = 0;
    while pos < data.len {
        assert(wwasi::wait_socket(fd,1,2000) == 1);
        let got = wwasi::native_recv(fd,buf[pos..],empty);
        assert(got > 0);
        pos += got;
    }
    assert(buf[..pos] == data);
}

fn one(r: wwasi::OsReactor, token: u64) -> wwasi::ReactorEvent {
    var events: wwasi::ReactorEvent[>..] = [];
    assert(wwasi::reactor_poll(r,events,2000000000) == 1);
    assert(events.len == 1 && events[0].token == token && !events[0].error);
    return events[0];
}

fn quiet(r: wwasi::OsReactor, ns: i64 = 0) {
    var events: wwasi::ReactorEvent[>..] = [];
    events.push(wwasi::ReactorEvent { 999,true,true,true,true });
    assert(wwasi::reactor_poll(r,events,ns) == 0 && events.len == 0);
}

fn worker(job: i64, lane: i64) -> i64 {
    if job >= 100 { return echo_client(job-100,lane); }
    let w = wwasi::ReactorWaker { lane };
    if job == 0 {
        for i in 32 { assert(wwasi::reactor_wake(w) == 0); }
        return 0;
    }
    sleep_ms(job);
    let sent = clock_ns();
    assert(wwasi::reactor_wake(w) == 0);
    return sent;
}

fn waker_before_poll_does_not_miss_wakeup(r: wwasi::OsReactor) {
    var w = wwasi::reactor_waker(r);
    for i in 64 { assert(wwasi::reactor_wake(w) == 0); }
    let start = clock_ns();
    quiet(r,5000000000);
    assert(clock_ns()-start < 50000000);
    quiet(r);
    wwasi::waker_close(w);
}

fn waker_interrupts_blocked_poll_across_threads(r: wwasi::OsReactor) {
    for delay in [20,15] {
        var w = wwasi::reactor_waker(r);
        let control = wrt::view_spawn(delay,w.address,0,0);
        assert(control > 0);
        quiet(r,if delay == 20 { 5000000000 } else { -1 });
        let received = clock_ns();
        let sent = wrt::view_join(control);
        assert(sent > 0 && sent <= received && received-sent < 50000000);
        wwasi::waker_close(w);
    }
}

fn waker_after_reactor_drop_is_safe(r: wwasi::OsReactor&) {
    var w = wwasi::reactor_waker(r);
    var copy = wwasi::waker_clone(w);
    wwasi::reactor_close(r);
    let client,server = pair();
    let control = if wwasi::DESKTOP_POLL { 0 } else { wrt::view_spawn(0,copy.address,0,0) };
    if wwasi::DESKTOP_POLL { assert(wwasi::reactor_wake(copy) == 0); }
    else { assert(control > 0); }
    for i in 32 { assert(wwasi::reactor_wake(w) == 0); }
    wwasi::waker_close(w);
    if !wwasi::DESKTOP_POLL { assert(wrt::view_join(control) == 0); }
    wwasi::waker_close(copy);
    assert(wwasi::native_send(client,"intact","") == 6);
    receive(server,"intact");
    close_fd(client);
    close_fd(server);
}

fn reserved_waker_token_rejected_with_invalid_input(r: wwasi::OsReactor) {
    var tcp: u8[28] = [0;28];
    var udp: u8[28] = [0;28];
    let listener = bound_socket(tcp);
    let sock = bound_socket(udp,2);
    let stream = connect_to(tcp);
    let bad: u64 = 0xffffffffffffffff;
    for fd in [listener,sock,stream] {
        assert(wwasi::reactor_register(r,fd,bad,1) == -22);
        assert(wwasi::reactor_register(r,fd,wwasi::REACTOR_MAX_USER,1) == 0);
        assert(wwasi::reactor_reregister(r,fd,bad,1) == -22);
    }
    assert(wwasi::reactor_deregister_token(r,bad) == -22);
    assert(one(r,wwasi::REACTOR_MAX_USER).readable);
    assert(wwasi::reactor_deregister_token(r,wwasi::REACTOR_MAX_USER) == 0);
    quiet(r);
    for fd in [listener,sock,stream] { close_fd(fd); }
}

fn tcp_listener_accept_stream_read_write_and_hangup(r: wwasi::OsReactor) {
    var addr: u8[28] = [0;28];
    let listener = bound_socket(addr);
    assert(wwasi::reactor_register(r,listener,1,1) == 0);
    quiet(r);
    let client = connect_to(addr);
    assert(one(r,1).readable);
    let server = wwasi::native_socket(4,listener,0,addr);
    assert(server >= 0);
    assert(wwasi::reactor_register(r,server,2,1) == 0);
    assert(wwasi::reactor_register(r,client,3,2) == 0);
    assert(one(r,3).writable);
    assert(wwasi::reactor_deregister(r,client) == 0);
    assert(wwasi::native_send(client,"hello-os-reactor","") == 16);
    assert(one(r,2).readable);
    receive(server,"hello-os-reactor");
    assert(wwasi::native_socket(7,client,1,addr) == 0);
    let end = one(r,2);
    assert(end.hangup || end.readable);
    var empty: u8[0] = [];
    assert(wwasi::native_recv(server,addr,empty) == 0);
    assert(wwasi::reactor_deregister(r,server) == 0);
    assert(wwasi::reactor_deregister(r,listener) == 0);
    for fd in [server,client,listener] { close_fd(fd); }
}

fn udp_socket_readable_and_writable(r: wwasi::OsReactor) {
    var dst: u8[28] = [0;28];
    var src: u8[28] = [0;28];
    let rx = bound_socket(dst,2);
    let tx = bound_socket(src,2);
    assert(wwasi::reactor_register(r,rx,100,1) == 0);
    assert(wwasi::reactor_register(r,tx,101,2) == 0);
    assert(one(r,101).writable);
    assert(wwasi::reactor_deregister(r,tx) == 0);
    assert(wwasi::native_send(tx,"udp-payload-42",dst) == 14);
    assert(one(r,100).readable);
    receive(rx,"udp-payload-42");
    assert(wwasi::reactor_deregister(r,rx) == 0);
    close_fd(rx);
    close_fd(tx);
}

fn reregister_switches_interests_and_deregister_stops_events(r: wwasi::OsReactor) {
    let a,b = pair();
    assert(wwasi::reactor_register(r,a,10,1) == 0);
    assert(wwasi::reactor_register(r,a,99,1) == -17);
    quiet(r);
    assert(wwasi::reactor_reregister(r,a,11,2) == 0);
    assert(one(r,11).writable);
    assert(wwasi::native_send(b,"ready-now","") == 9);
    assert(wwasi::reactor_reregister(r,a,12,3) == 0);
    let deadline = clock_ns()+2000000000;
    loop {
        let ev = one(r,12);
        if ev.readable && ev.writable { break; }
        assert(clock_ns() < deadline);
        sleep_ms(1);
    }
    assert(wwasi::reactor_reregister(r,a,13,0) == 0);
    quiet(r);
    assert(wwasi::reactor_reregister(r,a,14,1) == 0);
    assert(one(r,14).readable);
    assert(wwasi::reactor_deregister(r,a) == 0);
    quiet(r);
    assert(wwasi::reactor_deregister(r,a) == 0);
    assert(wwasi::reactor_reregister(r,a,15,1) == -2);
    close_fd(a);
    close_fd(b);
}

fn poll_clears_events_and_honors_zero_and_short_timeouts(r: wwasi::OsReactor) {
    let zero = clock_ns();
    quiet(r);
    assert(clock_ns()-zero < 50000000);
    quiet(r,500000);
    let start = clock_ns();
    quiet(r,35000000);
    let elapsed = clock_ns()-start;
    assert(elapsed >= 20000000 && elapsed < 1000000000);
}

fn deregister_token_cleans_up_already_dropped_socket(r: wwasi::OsReactor) {
    let client,stream = pair();
    assert(wwasi::reactor_register(r,stream,777,1) == 0);
    close_fd(stream);
    close_fd(client);
    assert(wwasi::reactor_deregister_token(r,777) == 0);
    let c,s = pair();
    assert(wwasi::reactor_register(r,s,778,1) == 0);
    assert(wwasi::native_send(c,"ok","") == 2);
    assert(one(r,778).readable);
    close_fd(c);
    close_fd(s);
}

fn unix_as_fd_and_raw_fd_registration(r: wwasi::OsReactor) {
    let client,server = pair();
    assert(wwasi::reactor_register(r,-1,1,1) == -22);
    assert(wwasi::reactor_deregister(r,-1) == -22);
    assert(wwasi::reactor_register(r,server,50,1) == 0);
    assert(wwasi::native_send(client,"unix-fd","") == 7);
    assert(one(r,50).readable);
    assert(wwasi::reactor_reregister(r,server,51,2) == 0);
    assert(one(r,51).writable);
    receive(server,"unix-fd");
    assert(wwasi::reactor_deregister(r,server) == 0);
    close_fd(client);
    close_fd(server);
}

fn deregister_token_with_live_try_clone_does_not_leak_epoll_watch(r: wwasi::OsReactor) {
    let peer,stream = pair();
    let copy = wwasi::reactor_call(2,stream);
    assert(copy >= 0);
    let token: u64 = 0x123456789abcdef0;
    assert(wwasi::reactor_register(r,stream,token,1) == 0);
    close_fd(stream);
    assert(wwasi::reactor_deregister_token(r,token) == 0);
    assert(wwasi::native_send(peer,"should-not-trigger-reactor","") == 26);
    quiet(r,25000000);
    receive(copy,"should-not-trigger-reactor");
    close_fd(copy);
    close_fd(peer);
}

fn duplicate_register_after_empty_returns_already_exists(r: wwasi::OsReactor) {
    let peer,stream = pair();
    assert(wwasi::reactor_register(r,stream,401,0) == 0);
    assert(wwasi::reactor_register(r,stream,402,1) == -17);
    assert(wwasi::reactor_register(r,stream,403,0) == -17);
    assert(wwasi::reactor_reregister(r,stream,404,1) == 0);
    assert(wwasi::reactor_reregister(r,stream,405,0) == 0);
    assert(wwasi::reactor_register(r,stream,406,1) == -17);
    assert(wwasi::native_send(peer,"ping","") == 4);
    assert(wwasi::reactor_reregister(r,stream,407,1) == 0);
    assert(one(r,407).readable);
    close_fd(peer);
    close_fd(stream);
}

fn full_64bit_tokens_and_concurrent_deregister_discard_stale_events(r: wwasi::OsReactor) {
    let peer,stream = pair();
    let first: u64 = 0xdeadbeefcafe0001;
    let second: u64 = 0xfacefeedbabe0002;
    assert(wwasi::reactor_register(r,stream,first,1) == 0);
    assert(wwasi::native_send(peer,"hi","") == 2);
    assert(one(r,first).readable);

    // Stage the exact interleaving where another owner changes the
    // registration between epoll_wait and translating the returned IDs.
    var copy = wwasi::reactor_clone(r);
    var raw: u8[12] = [0;12];
    assert(wwasi::reactor_batch(r.address,0,raw) == 1);
    assert(wwasi::reactor_reregister(copy,stream,second,1) == 0);
    wwasi::reactor_close(copy);
    var events: wwasi::ReactorEvent[>..] = [];
    let status,wake = wwasi::reactor_collect(r.address,events,raw);
    assert(status == 0 && !wake && events.len == 0);
    assert(one(r,second).readable);
    assert(wwasi::reactor_reregister(r,stream,second,0) == 0);
    quiet(r,15000000);
    assert(wwasi::reactor_deregister(r,stream) == 0);
    close_fd(peer);
    close_fd(stream);
}

fn echo_client(id: i64, port: i64) -> i64 {
    var addr: u8[28] = [0;28];
    addr[0] = 2;
    addr[2] = (port/256) as u8;
    addr[3] = (port%256) as u8;
    addr[4] = 127;
    addr[7] = 1;
    let fd = connect_to(addr);
    var data: u8[4096] = [0;4096];
    for i in data.len { data[i] = ((id*31+i*17)&255) as u8; }
    var sent: i64 = 0;
    while sent < data.len {
        assert(wwasi::wait_socket(fd,4,10000) == 1);
        let n = wwasi::native_send(fd,data[sent..],"");
        assert(n > 0);
        sent += n;
    }
    assert(wwasi::native_socket(7,fd,1,addr) == 0);
    var echo: u8[4097] = [0;4097];
    var empty: u8[0] = [];
    var got: i64 = 0;
    loop {
        assert(wwasi::wait_socket(fd,1,10000) == 1);
        let n = wwasi::native_recv(fd,echo[got..],empty);
        if n == 0 { break; }
        assert(n > 0 && got+n <= data.len);
        got += n;
    }
    close_fd(fd);
    assert(echo[..got] == data[..]);
    return got;
}

struct Connection {
    fd: i64,
    received: i64 = 0,
    sent: i64 = 0,
    eof: bool = false,
    interest: u32 = 1,
}

fn echo_ready(c: Connection&, buf: u8[:], event: wwasi::ReactorEvent, r: wwasi::OsReactor) -> bool {
    var empty: u8[0] = [];
    if (event.readable || event.hangup) && !c.eof {
        loop {
            let n = wwasi::native_recv(c.fd,buf[c.received..],empty);
            if n == -11 { break; }
            if n == 0 { c.eof = true; break; }
            assert(n > 0 && c.received+n <= 4096);
            c.received += n;
        }
    }
    if event.writable {
        while c.sent < c.received {
            let n = wwasi::native_send(c.fd,buf[c.sent..c.received],"");
            if n == -11 { break; }
            assert(n > 0);
            c.sent += n;
        }
    }
    if c.eof && c.sent == c.received {
        assert(c.sent == 4096 && wwasi::reactor_deregister(r,c.fd) == 0);
        close_fd(c.fd);
        return true;
    }
    var desired: u32 = if c.eof { 0 } else { 1 };
    if c.sent < c.received { desired |= 2; }
    if desired != c.interest {
        assert(wwasi::reactor_reregister(r,c.fd,event.token,desired) == 0);
        c.interest = desired;
    }
    return false;
}

fn high_concurrency_64_tcp_pairs_multiplexed(r: wwasi::OsReactor) {
    var addr: u8[28] = [0;28];
    let listener = bound_socket(addr);
    assert(wwasi::reactor_register(r,listener,0,1) == 0);
    let port = (addr[2] as i64)*256+(addr[3] as i64);
    var workers: i64[>..] = [];
    if wwasi::DESKTOP_POLL {
        // The desktop test driver runs the same concurrent echo clients
        // outside this process. It waits for the listener before dialing.
        print("listener ",port);
    } else {
        for i in 64 {
            let control = wrt::view_spawn(100+i,port,0,0);
            assert(control > 0);
            workers.push(control);
        }
    }
    var events: wwasi::ReactorEvent[>..] = [];
    var conns: Connection[>..] = [];
    var data: u8[>..] = [];
    data.resize(64*4097,0);
    var done: i64 = 0;
    let deadline = clock_ns()+15000000000;
    while done < 64 {
        assert(clock_ns() < deadline);
        assert(wwasi::reactor_poll(r,events,200000000) >= 0);
        for event in events {
            assert(!event.error);
            if event.token == 0 {
                loop {
                    let fd = wwasi::native_socket(4,listener,0,addr);
                    if fd == -11 { break; }
                    assert(fd >= 0 && conns.len < 64);
                    conns.push(Connection { fd: fd, .. });
                    assert(wwasi::reactor_register(r,fd,conns.len as u64,1) == 0);
                }
            } else {
                let index = (event.token as i64)-1;
                let start = 4097*index;
                if echo_ready(conns[index],data[start..start+4097],event,r) { done += 1; }
            }
        }
    }
    assert(wwasi::reactor_deregister(r,listener) == 0);
    close_fd(listener);
    for control in workers { assert(wrt::view_join(control) == 4096); }
}

fn run_case<Run>(name: const u8[:]) {
    var r,rc = wwasi::reactor_new();
    assert(rc == 0);
    Run(r);
    wwasi::reactor_close(r);
    print("ok ",name);
}

// Linux-applicable cases from os_reactor.rs. Use real descriptors so
// token reassignment also verifies the kernel watch and event routing.
fn library_cases() {
    let empty = wwasi::REACTOR_EMPTY;
    let read = wwasi::REACTOR_READABLE;
    let write = wwasi::REACTOR_WRITABLE;
    let both = wwasi::REACTOR_BOTH;
    assert(!wwasi::interest_readable(empty) && !wwasi::interest_writable(empty));
    assert(wwasi::interest_readable(read) && !wwasi::interest_writable(read));
    assert(!wwasi::interest_readable(write) && wwasi::interest_writable(write));
    var all = empty;
    all |= read;
    assert(all == read);
    all |= write;
    assert(all == both && (read|write) == both);
    print("unit interest_bitmask_operations");

    assert(wwasi::duration_to_poll_ms(0) == 0);
    assert(wwasi::duration_to_poll_ms(1) == 1);
    assert(wwasi::duration_to_poll_ms(500000) == 1);
    assert(wwasi::duration_to_poll_ms(1000000) == 1);
    assert(wwasi::duration_to_poll_ms(1000001) == 2);
    assert(wwasi::duration_to_poll_ms(10000000000) == 10000);
    assert(wwasi::duration_to_poll_ms(0xffffffffffffffff) == 2147483647);
    print("unit duration_to_poll_ms_rounds_up_submillisecond");

    var r,rc = wwasi::reactor_new();
    assert(rc == 0);
    let a,b = pair();
    let c,d = pair();
    assert(wwasi::reactor_register(r,a,wwasi::WAKE_ID,read) == -22);
    assert(wwasi::reactor_register(r,a,wwasi::REACTOR_MAX_USER,empty) == 0);
    assert(wwasi::reactor_reregister(r,a,42,write) == 0);
    assert(one(r,42).writable);
    assert(wwasi::reactor_deregister(r,a) == 0);
    print("unit reserved_waker_token_rejected");

    assert(wwasi::reactor_register(r,a,1,read) == 0);
    assert(wwasi::reactor_register(r,b,1,write) == 0);
    assert(wwasi::reactor_register(r,c,2,both) == 0);
    assert(wwasi::reactor_reregister(r,b,3,both) == 0);
    assert(wwasi::reactor_deregister_token(r,1) == 0);
    assert(wwasi::reactor_reregister(r,a,1,both) == -2);
    assert(wwasi::reactor_deregister(r,c) == 0);
    assert(wwasi::reactor_deregister_token(r,2) == 0);
    assert(one(r,3).writable);
    assert(wwasi::reactor_deregister_token(r,3) == 0);
    assert(wwasi::reactor_reregister(r,b,1,read) == -2);
    quiet(r);
    wwasi::reactor_close(r);
    for fd in [a,b,c,d] { close_fd(fd); }
    print("unit registration_table_handles_unique_and_shared_tokens");
}

// Equivalent of the component async table test using real eventfds.
// Different reactors distinguish cancellation from coalesced wakeups.
fn buffer_waker_fires_when_buffered_space_frees() {
    var l = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: l, resources: table, .. };
    l.fields.push(wcomp::TypeField { ty: wcomp::U8, .. });
    let stream = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x66, end: 1, .. });
    let i, created = wcomp::new_bounded_stream(inst, stream, 2);
    assert(created.kind == wcomp::ComponentErrorKind.None);
    fn unexpected(ev: wcomp::ComponentHostCall, args: const wcomp::ComponentVal[:], out: wcomp::ComponentVal&) -> wcomp::ComponentError {
        return wcomp::canon_error("unexpected stream callback");
    }
    let code, e = wcomp::push_bytes(inst, i, [7,8]) { ev, args, out => unexpected(ev, args, out) };
    assert(e.kind == wcomp::ComponentErrorKind.None && code == 32);
    var a, ea = wwasi::reactor_new();
    var b, eb = wwasi::reactor_new();
    assert(ea == 0 && eb == 0);
    var wa = wwasi::reactor_waker(a);
    var wb = wwasi::reactor_waker(b);
    let cancel = wcomp::register_buffer_waker(inst, wa);
    let token = wcomp::register_buffer_waker(inst, wb);
    assert(cancel != 0 && cancel != token);
    wcomp::unregister_buffer_waker(inst, cancel);
    wwasi::waker_close(wa);
    wwasi::waker_close(wb);
    var bytes: u8[>..] = [];
    for n in 2 {
        let rc, read = wcomp::pull_bytes(inst, i, 1, bytes) { ev, args, out => unexpected(ev, args, out) };
        assert(rc == 16 && read.kind == wcomp::ComponentErrorKind.None);
        assert(inst.buffered_items == 1-n);
        assert(wwasi::reactor_load(a.address,80) == 0);
        assert(wwasi::reactor_load(b.address,80) == (1-n) as u64);
        quiet(b);
    }
    assert(inst.buffer_wakers.len == 0 && wwasi::reactor_load(b.address,24) == 0);
    wcomp::close_endpoint(inst,i,true);
    wcomp::close_endpoint(inst,i,false);
    wwasi::reactor_close(a);
    wwasi::reactor_close(b);
    print("component buffer_waker_fires_when_buffered_space_frees");
}

fn main() {
    if !wwasi::DESKTOP_POLL && wrt::dispatch_memory_worker(worker) { return; }
    batch();
    buffer_waker_fires_when_buffered_space_frees();
    library_cases();
    run_case("waker_before_poll_does_not_miss_wakeup",waker_before_poll_does_not_miss_wakeup);
    if !wwasi::DESKTOP_POLL { run_case("waker_interrupts_blocked_poll_across_threads",waker_interrupts_blocked_poll_across_threads); }
    run_case("waker_after_reactor_drop_is_safe",waker_after_reactor_drop_is_safe);
    run_case("reserved_waker_token_rejected_with_invalid_input",reserved_waker_token_rejected_with_invalid_input);
    run_case("tcp_listener_accept_stream_read_write_and_hangup",tcp_listener_accept_stream_read_write_and_hangup);
    run_case("udp_socket_readable_and_writable",udp_socket_readable_and_writable);
    run_case("reregister_switches_interests_and_deregister_stops_events",reregister_switches_interests_and_deregister_stops_events);
    run_case("poll_clears_events_and_honors_zero_and_short_timeouts",poll_clears_events_and_honors_zero_and_short_timeouts);
    run_case("deregister_token_cleans_up_already_dropped_socket",deregister_token_cleans_up_already_dropped_socket);
    run_case("unix_as_fd_and_raw_fd_registration",unix_as_fd_and_raw_fd_registration);
    run_case("deregister_token_with_live_try_clone_does_not_leak_epoll_watch",deregister_token_with_live_try_clone_does_not_leak_epoll_watch);
    run_case("duplicate_register_after_empty_returns_already_exists",duplicate_register_after_empty_returns_already_exists);
    run_case("full_64bit_tokens_and_concurrent_deregister_discard_stale_events",full_64bit_tokens_and_concurrent_deregister_discard_stale_events);
    run_case("high_concurrency_64_tcp_pairs_multiplexed",high_concurrency_64_tcp_pairs_multiplexed);
}
