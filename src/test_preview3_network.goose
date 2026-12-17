import std;
import test_support.options;
import os;
import dictionary;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import component.linker;
import component.indirect;
import component.channels;
import component.resource;
import component.canonical;
import component.instance;
import component.error;
import wasi.context;
import wasi.filesystem;
import wasi.preview3;
import wasi.sockets;
import wasi.p3_sockets;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print(label); exit(1); }
}

fn success(e: wcomp::ComponentError) {
    if e.kind != wcomp::ComponentErrorKind.None { print(e.kind, " ", e.message); exit(1); }
}

fn main() {
    let argv = args();
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var link = wcomp::ComponentLinker {};
    var ctx = wwasi::Preview2 {};
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    success(wwasi::add_preview3(link, ctx));
    var raw: u8[>..] = [];
    check(read_file(argv[1], raw), "missing sockets fixture");
    let err = wcomp::instantiate_component(eng, s, link, raw, inst) { event, params, out =>
        wwasi::preview3_call(ctx, s, inst, event, params, out)
    };
    success(err);
    let port, ok = parse_int(argv[2]);
    check(ok, "bad port");
    let unit: wcomp::ComponentVal[0] = [];
    var result = wcomp::ComponentVal {};
    fn invoke(name: const u8[:], arguments: const wcomp::ComponentVal[:]) {
        let e = wcomp::call_interface(eng, s, inst, "", name, arguments, result) { event, params, out =>
            wwasi::preview3_call(ctx, s, inst, event, params, out)
        };
        success(e);
        check(inst.live_handles == 0 && inst.buffered_items == 0 && table.handles.count == 0, "guest handle leak");
        check(ctx.sockets.count == 0, "socket leaked");
    }
    invoke("check-denied", [wcomp::ComponentVal { ty: wcomp::U16, bits: 8080, .. }]);
    check(result.ty == wcomp::U32 && result.bits == 7, "bind, connect or DNS allowed");
    ctx.allow_loopback = true;
    invoke("tcp-echo", [wcomp::ComponentVal { ty: wcomp::U16, bits: port as u64, .. }]);
    check(result.ty == wcomp::STRING && wcomp::byte_contents(inst, result) == "pong-p3", "bad echo");
    invoke("tcp-listen-accept", unit);
    check(result.ty == wcomp::U32 && result.bits > 0 && result.bits <= 65535, "bad listener port");
    raw.clear();
    check(read_file(argv[3], raw), "missing sockets API fixture");
    socket_api(eng, raw, port);
}

fn socket_api(eng: wrt::Engine&, raw: const u8[:], port: i64) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var link = wcomp::ComponentLinker {};
    var ctx = wwasi::Preview2 {};
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    ctx.allow_loopback = true;
    success(wwasi::add_preview3(link, ctx));
    fn host(event: wcomp::ComponentHostCall, params: const wcomp::ComponentVal[:], out: wcomp::ComponentVal&) -> wcomp::ComponentError {
        return wwasi::preview3_call(ctx, s, inst, event, params, out);
    }
    let linked = wcomp::instantiate_component(eng, s, link, raw, inst) { event, params, out => host(event, params, out) };
    success(linked);
    let group = "wasi:sockets/types@0.3.0";
    fn call(name: const u8[:], inputs: const wcomp::ComponentVal[:], status: i64 = 0) -> wcomp::ComponentVal {
        var result = wcomp::ComponentVal {};
        let e = wcomp::call_interface(eng, s, inst, group, name, inputs, result) { event, params, out => host(event, params, out) };
        success(e);
        if status == -1 { return result; }
        let got = if result.bits == 0 { 0 } else { 1+(inst.children[result.first].bits as i64) };
        check(got == status, name);
        return if result.first < 0 { wcomp::ComponentVal {} } else { inst.children[result.first] };
    }
    fn drop(id: u32, v: wcomp::ComponentVal) {
        let r, e = wcomp::get_checked(table, id, v.bits as u32);
        success(e);
        let dropped = wcomp::drop_resource(eng, s, inst, r.handle) { event, params, out => host(event, params, out) };
        success(dropped);
    }
    fn addr(n: i64) -> wcomp::ComponentVal {
        var buf: u8[28] = [0; 28];
        buf[0] = 2;
        buf[2] = (n>>8) as u8;
        buf[3] = n as! u8;
        buf[4] = 127;
        buf[7] = 1;
        return wwasi::net_address(inst, ctx.net.addr, buf, true);
    }
    fn index(val: wcomp::ComponentVal) -> i64 {
        let i = wcomp::find_channel(inst, val.ty, val.bits as u32, true);
        check(i >= 0, "missing stream endpoint");
        return i;
    }
    fn close(i: i64, read: bool) {
        let e = wcomp::close_stream(inst, i, read) { event, params, out => host(event, params, out) };
        success(e);
    }
    fn done(future: wcomp::ComponentVal, failure: bool) {
        let i = index(future);
        let result, e = wcomp::take_future(inst, i);
        success(e);
        check(result.bits == (if failure { 1 } else { 0 }), "completion status");
        if failure { check(inst.children[result.first].bits == 5, "invalid-state"); }
        wcomp::close_endpoint(inst, i, true);
    }
    let family = wcomp::ComponentVal { ty: ctx.net.results[wwasi::TCP_FAMILY-wwasi::NET_INSTANCE], .. };
    fn tcp() -> wcomp::ComponentVal { return call("[static]tcp-socket.create", [family]); }
    for udp in [false,true] {
        let probe = if udp { call("[static]udp-socket.create", [family]) } else { tcp() };
        option_test::exercise(udp,true) { name, set, value, code =>
            if set { call(name,[probe,value],code) } else { call(name,[probe],code) }
        }
        drop(if udp { ctx.net.udp } else { ctx.net.tcp },probe);
    }
    let client = tcp();
    let _ = call("[method]tcp-socket.bind", [client,addr(0)]);
    let _ = call("[method]tcp-socket.connect", [client,addr(port)]);
    let pair = call("[method]tcp-socket.receive", [client], -1);
    let stream = index(inst.children[pair.first]);
    // The peer cannot reply until it sees our FIN. Poll the receive stream
    // as an HTTP body first, then verify every byte after the send.
    success(wwasi::p3_input_progress(ctx,s,inst,stream,32));
    check(inst.channels[stream].length == 0 && inst.channels[stream].writer != 0,
        "empty TCP upload must stay open");
    fn send(channel: i64) -> wcomp::ComponentVal {
        let reader = wcomp::ComponentVal { ty: ctx.cli.stream, bits: inst.channels[channel].reader as u64, .. };
        return call("[method]tcp-socket.send", [client,reader], -1);
    }
    let first, created = wcomp::new_channel(inst, ctx.cli.stream);
    success(created);
    let completion = send(first);
    let second, another = wcomp::new_channel(inst, ctx.cli.stream);
    success(another);
    close(second, false);
    done(send(second), true);
    let count, write = wcomp::push_bytes(inst, first, "hello-fin") { event, params, out => host(event, params, out) };
    success(write);
    check(count == 9<<4, "short send");
    close(first, false);
    done(completion, false);
    drop(ctx.net.tcp, client);
    inst.limits.max_list_elements = 64;
    var data: u8[>..] = [];
    loop {
        let code, err = wcomp::pull_bytes(inst, stream, 32, data) { event, params, out => host(event, params, out) };
        success(err);
        if code == wcomp::CHANNEL_DROPPED { break; }
        check(code != wcomp::CHANNEL_BLOCKED && (code>>4) > 0 && data.len <= 4096, "receive progress");
    }
    check(data.len == 4096, "receive size after socket drop");
    for i in data.len { check(data[i] == (i%251) as u8, "payload"); }
    close(stream, true);
    done(inst.children[pair.first+1], false);
    let listener = tcp();
    let backlog = wcomp::ComponentVal { ty: wcomp::U64, bits: 5, .. };
    let _ = call("[method]tcp-socket.set-listen-backlog-size", [listener,backlog]);
    let count = wcomp::ComponentVal { ty: wcomp::U32, bits: 3, .. };
    let _ = call("[method]tcp-socket.set-keep-alive-count", [listener,count]);
    check(call("[method]tcp-socket.get-keep-alive-count", [listener]).bits == 3, "keep-alive count");
    let ttl = wcomp::ComponentVal { ty: wcomp::U8, bits: 42, .. };
    let _ = call("[method]tcp-socket.set-hop-limit", [listener,ttl]);
    let incoming = index(call("[method]tcp-socket.listen", [listener]));
    check(call("[method]tcp-socket.get-hop-limit", [listener]).bits == 42, "listening hop limit");
    check(call("[method]tcp-socket.get-is-listening", [listener], -1).bits == 1, "listening");
    let _ = call("[method]tcp-socket.set-listen-backlog-size", [listener,backlog], 2);
    let next = wcomp::ComponentVal { ty: wcomp::U32, bits: 4, .. };
    let _ = call("[method]tcp-socket.set-keep-alive-count", [listener,next]);
    let local = call("[method]tcp-socket.get-local-address", [listener]);
    drop(ctx.net.tcp, listener);
    let peer = tcp();
    let _ = call("[method]tcp-socket.connect", [peer,local]);
    let socket, received = wcomp::pull_item(inst, incoming) { event, params, out => host(event, params, out) };
    success(received);
    check(call("[method]tcp-socket.get-keep-alive-count", [socket]).bits == 3, "accepted options");
    drop(ctx.net.tcp, socket);
    drop(ctx.net.tcp, peer);
    close(incoming, true);

    // Create both clients before reducing the quota.
    let server = tcp();
    let pending = index(call("[method]tcp-socket.listen", [server]));
    let address = call("[method]tcp-socket.get-local-address", [server]);
    let a = tcp();
    let b = tcp();
    ctx.max_sockets = 5;
    // A client can finish connecting before the listener is readable.
    // Queue the first connection and leave the second for create to poll.
    fn connect_ready(client: wcomp::ComponentVal) {
        let _ = call("[method]tcp-socket.connect", [client,address]);
        let listener = ctx.sockets.get(inst.channels[pending].host_key);
        if listener {
            check(wwasi::p3_wait(s,listener.fd,1,clock_ns()+2000000000) == 0, "listener not ready");
        } else { check(false, "missing listener"); }
    }
    connect_ready(a);
    wwasi::p3_poll_listeners(ctx,inst);
    check(inst.buffered_items == 1, "first pending connection");
    connect_ready(b);
    let _ = call("[static]tcp-socket.create", [family], 4);
    check(inst.buffered_items == 2, "queue size");
    close(pending, true);
    drop(ctx.net.tcp, server);
    let x = tcp();
    let y = tcp();
    let z = tcp();
    for h in [x,y,z,a,b] { drop(ctx.net.tcp, h); }

    let rx = call("[static]udp-socket.create", [family]);
    let tx = call("[static]udp-socket.create", [family]);
    let _ = call("[method]udp-socket.bind", [rx,addr(0)]);
    let target = call("[method]udp-socket.get-local-address", [rx]);
    let method, lookup = wcomp::get_func(inst, "[method]udp-socket.send", group);
    success(lookup);
    let option = wwasi::field_type(inst, bindings.funcs[method].signature, 2);
    let dest = wcomp::variant_value(inst, option, 1, target);
    let message = wcomp::ComponentVal { ty: ctx.bytes_ty, bits: inst.bytes.len as u64, length: 12, .. };
    inst.bytes.append("udp-p3-hello");
    let _ = call("[method]udp-socket.send", [tx, message, dest]);
    let datagram = call("[method]udp-socket.receive", [rx]);
    check(wcomp::byte_contents(inst, inst.children[datagram.first]) == "udp-p3-hello", "datagram payload");
    let remote = inst.children[datagram.first+1];
    check(inst.children[inst.children[remote.first].first].bits != 0, "missing sender port");
    drop(ctx.net.udp, rx);
    drop(ctx.net.udp, tx);
    check(ctx.sockets.count == 0 && ctx.accepted.len == 0 && table.handles.count == 0, "socket leaked");
    check(inst.live_handles == 0 && inst.buffered_items == 0, "channel leaked");
}
