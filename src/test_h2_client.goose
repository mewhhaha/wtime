import std;
import os;
import http2.frame;
import http2.client;
import http2.headers;
import http2.hpack;
import wasi.h2_client;
import wasi.socket_io;
import wasi.native;

fn request(c: wh2::Client&, method: const u8[:], path: const u8[:], size: i64 = -1) -> u32 {
    var h = wh2::Headers {};
    wh2::add_field(h,":method",method);
    wh2::add_field(h,":scheme","http");
    wh2::add_field(h,":authority","localhost");
    wh2::add_field(h,":path",path);
    if size >= 0 {
        var length: u8[..32] = "";
        format(length,size);
        wh2::add_field(h,"content-length",length);
    }
    let id = wh2::client_open(c,h,method != "POST",clock_ns()+8000000000);
    assert(id != 0);
    return id;
}

fn next_event(io: wwasi::H2ClientSocket&, expected: u16 = 200) -> wh2::ClientEvent {
    let end = clock_ns()+10000000000;
    while clock_ns() < end {
        var e = wh2::ClientEvent {};
        let rc = wwasi::h2_client_poll(io,clock_ns(),e);
        assert(rc >= 0);
        if rc == 0 {
            let at = wh2::client_deadline(io.client);
            let delay = (at-clock_ns()+999999)/1000000;
            if at == 0 || delay > 0 {
                let _ = wwasi::wait_socket(io.fd,wwasi::h2_client_interest(io),if at == 0 { 2000 } else { delay });
            }
        }
        assert(e.kind != wh2::ClientEventKind.Timeout);
        if e.kind != wh2::ClientEventKind.None {
            if e.kind == wh2::ClientEventKind.Reset { print("reset ",e.id," code ",e.code); exit(1); }
            if e.kind == wh2::ClientEventKind.Response { assert(e.status == expected); }
            return e;
        }
    }
    exit(1);
    return wh2::ClientEvent {};
}

fn multiplex(io: wwasi::H2ClientSocket&) {
    let _ = wh2::write_frame(io.client.wire,wh2::PING,0,0,"wtime-h2");
    loop {
        let e = next_event(io);
        if e.kind == wh2::ClientEventKind.Pong {
            assert(io.input[e.start..e.end] == "wtime-h2");
            break;
        }
    }
    for i in 16 {
        var path: u8[..32] = "";
        format(path,"/item/",i);
        assert(request(io.client,"GET",path) == 1+2*i);
    }
    var seen: u32 = 0;
    while seen != 65535 {
        let e = next_event(io);
        if e.kind == wh2::ClientEventKind.Writable { continue; }
        let i = (e.id-1)/2;
        assert(i < 16);
        if e.kind == wh2::ClientEventKind.Data && e.end != e.start {
            var body: u8[..64] = "";
            format(body,"response-for-item-",i);
            assert(io.input[e.start..e.end] == body);
            assert((seen & (1 << i)) == 0);
            if i == 0 { assert((seen & 32768) != 0); }
            seen |= 1 << i;
        }
    }
    while io.client.streams.len > 0 { let _ = next_event(io); }
}

fn upload(io: wwasi::H2ClientSocket&) {
    var bytes: u8[>..] = [];
    for i in 327817 { bytes.push(((i*31)^(i>>5)) as u8); }
    let id = request(io.client,"POST","/upload",bytes.len);
    var sent: i64 = 0;
    var read: i64 = 0;
    var blocked: i64 = 0;
    loop {
        while sent < bytes.len {
            let n = wh2::client_send(io.client,id,bytes[sent..],true);
            assert(n >= 0);
            if n == 0 { blocked += 1; break; }
            sent += n;
        }
        let e = next_event(io);
        if e.kind == wh2::ClientEventKind.Data {
            for b in io.input[e.start..e.end] {
                assert((bytes[read]^0x5a) == b);
                read += 1;
            }
            if !e.finish && e.end > e.start { assert(wh2::client_release(io.client,id,e.end-e.start)); }
        }
        if e.finish { break; }
    }
    assert(read == bytes.len && sent == bytes.len && blocked > 0);
}

fn streaming(io: wwasi::H2ClientSocket&) {
    let id = request(io.client,"POST","/events");
    assert(wh2::client_send(io.client,id,"part-1|",false) == 7);
    assert(wh2::client_send(io.client,id,"part-2",false) == 6);
    var h = wh2::Headers {};
    wh2::add_field(h,"x-req-digest","sha256-deadbeef");
    assert(wh2::client_trailers(io.client,id,h));
    var ticks: i64 = 0;
    loop {
        let e = next_event(io);
        if e.kind == wh2::ClientEventKind.Data {
            ticks += 1;
            var expected: u8[..64] = "";
            format(expected,"data: tick-",ticks,"\n\n");
            assert(io.input[e.start..e.end] == expected);
        }
        if e.finish {
            assert(ticks == 4 && e.kind == wh2::ClientEventKind.Trailers);
            assert(io.client.fields.fields.len == 2);
            let k,v = wh2::field_at(io.client.fields,0);
            let k2,v2 = wh2::field_at(io.client.fields,1);
            assert(k == "grpc-status" && v == "0" && k2 == "x-total-ticks" && v2 == "4");
            break;
        }
    }
    let meta = request(io.client,"HEAD","/meta");
    loop {
        let e = next_event(io);
        if e.kind == wh2::ClientEventKind.Writable { continue; }
        assert(e.id == meta && e.kind == wh2::ClientEventKind.Response && e.finish);
        break;
    }
}

fn cancellation(io: wwasi::H2ClientSocket&) {
    let a = request(io.client,"GET","/cancel-me");
    let b = request(io.client,"GET","/sibling-1");
    var cancelled = false;
    var sibling = false;
    var later: u32 = 0;
    var done = false;
    while !done || io.client.streams.len > 0 {
        let e = next_event(io);
        if e.kind == wh2::ClientEventKind.Data && e.start < e.end {
            let body = io.input[e.start..e.end];
            if e.id == a {
                assert(body == "first-chunk");
                assert(wh2::client_cancel(io.client,a));
                cancelled = true;
            } else if e.id == b {
                assert(body == "sibling-ok:/sibling-1");
                sibling = true;
            } else {
                assert(e.id == later && body == "sibling-ok:/after-cancel");
                done = true;
            }
        }
        if cancelled && sibling && later == 0 && wh2::client_index(io.client,b) < 0 {
            later = request(io.client,"GET","/after-cancel");
        }
    }
    assert(cancelled && sibling && done);
}

fn duplex(io: wwasi::H2ClientSocket&) {
    var payload: u8[>..] = [];
    payload.resize(200000,0x42);
    let early = request(io.client,"POST","/reject-early");
    var sent: i64 = 0;
    var status = false;
    var preserved = false;
    loop {
        while sent < payload.len && !status {
            let n = wh2::client_send(io.client,early,payload[sent..],true);
            assert(n >= 0);
            if n == 0 { break; }
            sent += n;
        }
        let e = next_event(io,413);
        if e.kind == wh2::ClientEventKind.Response { assert(e.status == 413); status = true; }
        if e.kind == wh2::ClientEventKind.Data && e.end != e.start {
            assert(io.input[e.start..e.end] == "payload-too-large-preserved");
            preserved = true;
        }
        if e.finish { break; }
    }
    assert(status && preserved && sent < payload.len);
    payload.resize(160000,0);
    for i in payload.len { payload[i] = (i%251) as u8; }
    let id = request(io.client,"POST","/duplex");
    var read: i64 = 0;
    sent = 0;
    loop {
        while sent < payload.len {
            let n = wh2::client_send(io.client,id,payload[sent..],true);
            assert(n >= 0);
            if n == 0 { break; }
            sent += n;
        }
        let e = next_event(io);
        if e.kind == wh2::ClientEventKind.Data && e.id == id {
            for b in io.input[e.start..e.end] {
                assert(payload[read] == b);
                read += 1;
            }
            if !e.finish && e.end > e.start { assert(wh2::client_release(io.client,id,e.end-e.start)); }
        }
        if e.finish { break; }
    }
    assert(read == payload.len && sent == payload.len);
}

fn reclaim(io: wwasi::H2ClientSocket&) {
    let _ = wh2::write_frame(io.client.wire,wh2::PING,0,0,"syncset!");
    loop {
        let e = next_event(io);
        if e.kind == wh2::ClientEventKind.Pong { break; }
    }
    assert(io.client.peer_streams == 1);
    let id = request(io.client,"GET","/abandoned");
    assert(io.client.streams.len == 1 && wh2::client_cancel(io.client,id));
    assert(io.client.streams.len == 0);
    let other = request(io.client,"GET","/next");
    var received = false;
    loop {
        let e = next_event(io);
        if e.kind == wh2::ClientEventKind.Data && e.end != e.start {
            assert(e.id == other && io.input[e.start..e.end] == "reclaimed-ok");
            received = true;
        }
        if e.finish { break; }
    }
    assert(received);
}

fn refusal(io: wwasi::H2ClientSocket&) {
    let id = request(io.client,"GET","/refused");
    loop {
        let e = next_event(io);
        if e.kind == wh2::ClientEventKind.Drain {
            assert(e.id == 0 && e.code == 0);
            var refusal = wh2::ClientEvent {};
            assert(wwasi::h2_client_poll(io,clock_ns(),refusal) == 1);
            assert(refusal.kind == wh2::ClientEventKind.Reset && refusal.id == id && refusal.code == 7);
            return;
        }
    }
}

fn main() {
    let argv = args();
    let port,ok = wh2::decimal(argv[1]);
    assert(ok && port > 0 && port <= 65535);
    var addr: u8[28] = [0;28];
    addr[0] = 2;
    addr[2] = (port>>8) as u8;
    addr[3] = port as u8;
    addr[4] = 127;
    addr[7] = 1;
    let fd = wwasi::native_socket(0,2,1,addr);
    assert(fd >= 0);
    let status = wwasi::native_socket(2,fd,0,addr);
    assert(status == 0 || status == -115);
    assert(wwasi::wait_socket(fd,4,2000) == 1 && wwasi::native_socket(8,fd,0,addr) == 0);
    var decoder = wh2::Hpack {};
    var encoder = wh2::Hpack {};
    var fields = wh2::Headers {};
    var assembler = wh2::Assembler {};
    var limits = wh2::FrameLimits {};
    var c = wh2::Client { encoder: encoder, decoder: decoder, fields: fields, assembler: assembler, limits: limits, .. };
    var io = wwasi::H2ClientSocket { client: c, fd: fd, .. };
    assert(wh2::client_start(c,if argv[2] == "duplex" { 32768 } else { 65535 },
        if argv[2] == "upload" { 131072 } else { 65535 }));
    if argv[2] == "multiplex" { multiplex(io); }
    else if argv[2] == "upload" { upload(io); }
    else if argv[2] == "streaming" { streaming(io); }
    else if argv[2] == "cancellation" { cancellation(io); }
    else if argv[2] == "duplex" { duplex(io); }
    else if argv[2] == "refused" { refusal(io); }
    else if argv[2] == "reclaim" { reclaim(io); }
    else { exit(1); }
    assert(c.streams.len == 0);
    wh2::client_control(c,wh2::GOAWAY,0,0);
    while c.wire.len > 0 {
        assert(wwasi::wait_socket(fd,4,2000) == 1);
        assert(wwasi::h2_client_flush(io) >= 0);
    }
    let _ = wwasi::native_ctl(fd,0,0);
}
