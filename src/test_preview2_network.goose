// Replay the original wasi_http_sockets_async.rs test component with
// independent stores and the three original network configurations.
import std;
import test_support.options;
import os;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import component.linker;
import component.resource;
import component.canonical;
import component.instance;
import component.error;
import component.indirect;
import wasi.filesystem;
import wasi.context;
import wasi.preview2;
import wasi.sockets;
import wasi.name_service;
import wasi.resolver;
import wasi.net_types;
import wasi.http_fields;
import dictionary;

fn success(err: wcomp::ComponentError) {
    if err.kind != wcomp::ComponentErrorKind.None { print(err.kind, " ", err.message); exit(1); }
}

fn run(raw: const u8[:], allow: bool, quota: i64) {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var linker = wcomp::ComponentLinker {};
    var ctx = wwasi::Preview2 { allow_loopback: allow, max_sockets: quota, .. };
    success(wwasi::add_preview2(linker, ctx));
    var store = wrt::Store {};
    wrt::store_init(store, eng);
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    let err = wcomp::instantiate_component(eng, store, linker, raw, inst) { event, params, out =>
        wwasi::preview2_call(ctx, store, inst, event, params, out)
    };
    success(err);
    fn expect(name: const u8[:], want: u64) {
        let none: wcomp::ComponentVal[0] = [];
        var result = wcomp::ComponentVal {};
        let e = wcomp::call_interface(eng, store, inst, "", name, none, result) { event, params, out =>
            wwasi::preview2_call(ctx, store, inst, event, params, out)
        };
        success(e);
        if result.ty != wcomp::U32 || result.bits != want { print(name, " expected ", want, " got ", result.bits); exit(1); }
    }
    if quota == 2 { expect("test_limit", 210); }
    else {
        expect("test_tcp", if allow { 9 } else { 101 });
        expect("test_udp", if allow { 8 } else { 101 });
        expect("test_dns", if allow { 1 } else { 101 });
    }
    wwasi::close_sockets(ctx);
}

// Exercise the re-exports captured from remediation_regressions.rs.
// TCP combines the slow reader from finding 7 with the lifetime test in 10.
fn regressions(raw: const u8[:], udp: bool, port: i64) {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var linker = wcomp::ComponentLinker {};
    var ctx = wwasi::Preview2 { allow_loopback: true, .. };
    success(wwasi::add_preview2(linker, ctx));
    var store = wrt::Store {};
    wrt::store_init(store, eng);
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    let err = wcomp::instantiate_component(eng, store, linker, raw, inst) { event, params, out =>
        wwasi::preview2_call(ctx, store, inst, event, params, out)
    };
    success(err);
    let sockets = if udp { "wasi:sockets/udp@0.2.0" } else { "wasi:sockets/tcp@0.2.0" };
    let create = if udp { "wasi:sockets/udp-create-socket@0.2.0" } else { "wasi:sockets/tcp-create-socket@0.2.0" };
    let make = if udp { "create-udp-socket" } else { "create-tcp-socket" };
    let streams = "wasi:io/streams@0.2.0";
    let poll = "wasi:io/poll@0.2.0";
    let none: wcomp::ComponentVal[0] = [];
    fn param(group: const u8[:], name: const u8[:], index: i64) -> i64 {
        let id, e = wcomp::get_func(inst, name, group);
        success(e);
        return wwasi::field_type(inst, bindings.funcs[id].signature, index);
    }
    // -1 expects a bare value, -2 a canonical ABI error, otherwise
    // compare a result's network error code (0 expects success).
    fn call(group: const u8[:], name: const u8[:], inputs: const wcomp::ComponentVal[:], code: i64) -> wcomp::ComponentVal {
        var result = wcomp::ComponentVal {};
        let e = wcomp::call_interface(eng, store, inst, group, name, inputs, result) { event, params, out =>
            wwasi::preview2_call(ctx, store, inst, event, params, out)
        };
        if code == -2 {
            if e.kind != wcomp::ComponentErrorKind.CanonicalAbi { print(name, " should trap"); exit(1); }
            return result;
        }
        success(e);
        if code == -1 { return result; }
        let got = if result.bits == 0 { 0 } else { inst.children[result.first].bits as i64 };
        if got != code { print(name, " expected ", code, " got ", got); exit(1); }
        return if result.first < 0 { wcomp::ComponentVal {} } else { inst.children[result.first] };
    }
    fn drop(kind: u32, val: wcomp::ComponentVal) {
        let entry, lookup = wcomp::get_checked(table, kind, val.bits as u32);
        success(lookup);
        let e = wcomp::drop_resource(eng, store, inst, entry.handle) { event, params, out =>
            wwasi::preview2_call(ctx, store, inst, event, params, out)
        };
        success(e);
    }
    fn addr(n: i64) -> wcomp::ComponentVal {
        var buf: u8[28] = [0; 28];
        buf[0] = 2;
        buf[2] = (n >> 8) as u8;
        buf[3] = n as! u8;
        buf[4] = 127;
        buf[7] = 1;
        return wwasi::net_address(inst, ctx.net.addr, buf, true);
    }
    fn word(n: u64) -> wcomp::ComponentVal { return wcomp::ComponentVal { ty: wcomp::U64, bits: n, .. }; }
    let network = call("wasi:sockets/instance-network@0.2.0", "instance-network", none, -1);
    let v4 = wcomp::ComponentVal { ty: param(create, make, 0), .. };
    fn bound() -> wcomp::ComponentVal {
        let h = call(create, make, [v4], 0);
        let start = if udp { "[method]udp-socket.start-bind" } else { "[method]tcp-socket.start-bind" };
        let finish = if udp { "[method]udp-socket.finish-bind" } else { "[method]tcp-socket.finish-bind" };
        let _ = call(sockets, start, [h, network, addr(0)], 0);
        let _ = call(sockets, finish, [h], 0);
        return h;
    }
    let probe = call(create, make, [v4], 0);
    option_test::exercise(udp,false) { name, set, value, code =>
        if set { call(sockets,name,[probe,value],code) } else { call(sockets,name,[probe],code) }
    }
    drop(if udp { ctx.net.udp } else { ctx.net.tcp },probe);
    if !udp {
        let listener = bound();
        let backlog = "[method]tcp-socket.set-listen-backlog-size";
        let _ = call(sockets, backlog, [listener, word(12)], 0);
        let _ = call(sockets, "[method]tcp-socket.start-listen", [listener], 0);
        let _ = call(sockets, "[method]tcp-socket.finish-listen", [listener], 0);
        let _ = call(sockets, backlog, [listener, word(8)], 9);
        let h = bound();
        let connect = "[method]tcp-socket.start-connect";
        let _ = call(sockets, connect, [h, network, addr(port)], 2);
        drop(ctx.net.tcp, h);
        drop(ctx.net.tcp, listener);
        ctx.max_sockets = 1;
        let client = call(create, make, [v4], 0);
        let _ = call(sockets, connect, [client, network, addr(port)], 0);
        let wait = call(sockets, "[method]tcp-socket.subscribe", [client], -1);
        let wait_method = "[method]pollable.block";
        let _ = call(poll, wait_method, [wait], -1);
        drop(ctx.pollable, wait);
        let pair = call(sockets, "[method]tcp-socket.finish-connect", [client], 0);
        let input = inst.children[pair.first];
        let output = inst.children[pair.first+1];
        let ready = call(streams, "[method]output-stream.subscribe", [output], -1);
        let total: i64 = 2097152+137;
        for i in total { inst.bytes.push(((i*31) ^ (i >> 7)) as! u8); }
        var pos: i64 = 0;
        while pos < total {
            let permit = call(streams, "[method]output-stream.check-write", [output], 0);
            if permit.bits == 0 { let _ = call(poll, wait_method, [ready], -1); continue; }
            let n = if (permit.bits as i64) < total-pos { permit.bits as i64 } else { total-pos };
            let data = wcomp::ComponentVal { ty: ctx.bytes_ty, bits: pos as u64, length: n, .. };
            let _ = call(streams, "[method]output-stream.write", [output, data], 0);
            pos += n;
        }
        let _ = call(streams, "[method]output-stream.blocking-flush", [output], 0);
        drop(ctx.pollable, ready);
        drop(ctx.net.tcp, client);
        drop(ctx.output, output);
        let _ = call(create, make, [v4], 10);
        drop(ctx.input, input);
        drop(ctx.net.tcp, call(create, make, [v4], 0));
    } else {
        let host = bound();
        let ttl = "[method]udp-socket.set-unicast-hop-limit";
        let _ = call(sockets, ttl, [host, wcomp::ComponentVal { ty: wcomp::U8, .. }], 3);
        let _ = call(sockets, ttl, [host, wcomp::ComponentVal { ty: wcomp::U8, bits: 32, .. }], 0);
        if call(sockets, "[method]udp-socket.unicast-hop-limit", [host], 0).bits != 32 { exit(1); }
        let peer1 = bound();
        let peer2 = bound();
        let local = "[method]udp-socket.local-address";
        let stream = "[method]udp-socket.stream";
        let check = "[method]outgoing-datagram-stream.check-send";
        let send = "[method]outgoing-datagram-stream.send";
        let receive = "[method]incoming-datagram-stream.receive";
        let optional = param(sockets, stream, 1);
        let empty = wcomp::ComponentVal { ty: optional, .. };
        let host_addr = call(sockets, local, [host], 0);
        let dst = call(sockets, local, [peer1], 0);
        let pair = call(sockets, stream, [host, wcomp::variant_value(inst, optional, 1, dst)], 0);
        let input = inst.children[pair.first];
        let output = inst.children[pair.first+1];
        let list = param(sockets, send, 1);
        let packet = wcomp::ComponentVal { ty: wcomp::list_element(bindings, list), first: inst.children.len, length: 2, .. };
        inst.bytes.append("from-peer2");
        inst.children.push(wcomp::ComponentVal { ty: ctx.bytes_ty, length: 10, .. });
        inst.children.push(empty);
        var packets = wcomp::ComponentVal { ty: list, first: inst.children.len, length: 1, .. };
        inst.children.push(packet);
        let _ = call(sockets, send, [output, packets], -2);
        let permit = call(sockets, check, [output], 0);
        if permit.bits == 0 { exit(1); }
        packets.length += permit.bits as i64;
        for i in (permit.bits as i64) { let _ = i; inst.children.push(packet); }
        let _ = call(sockets, send, [output, packets], -2);
        packets.length = 1;
        if call(sockets, send, [output, packets], 0).bits != 1 { exit(1); }
        let _ = call(sockets, send, [output, packets], -2);
        let fresh = call(sockets, stream, [host, empty], 0);
        let _ = call(sockets, "[method]udp-socket.remote-address", [host], 9);
        let _ = call(sockets, receive, [input, word(1)], 9);
        let _ = call(sockets, check, [output], 9);
        let other = call(sockets, stream, [peer2, wcomp::variant_value(inst, optional, 1, host_addr)], 0);
        let sender = inst.children[other.first+1];
        let _ = call(sockets, check, [sender], 0);
        if call(sockets, send, [sender, packets], 0).bits != 1 { exit(1); }
        // A successful send only queues the packet. Wait on the new
        // stream before reading it, including on asynchronous loopback.
        // The UDP fixture imports sockets but does not import wasi:io/poll.
        let receiver = inst.children[fresh.first];
        let readable = call(sockets, "[method]incoming-datagram-stream.subscribe", [receiver], -1);
        var result = wcomp::ComponentVal {};
        success(wwasi::p2_poll(ctx, store, inst, wwasi::P2_BLOCK, readable, result, false));
        drop(ctx.pollable, readable);
        let incoming = call(sockets, receive, [receiver, word(1)], 0);
        if incoming.length != 1 { print("datagram lost after disconnect"); exit(1); }
        let record = inst.children[incoming.first];
        if wcomp::byte_contents(inst, inst.children[record.first]) != "from-peer2" { exit(1); }
        let expected = call(sockets, local, [peer2], 0);
        var actual_addr: u8[28] = [0; 28];
        var expected_addr: u8[28] = [0; 28];
        wwasi::socket_addr(inst, inst.children[record.first+1], actual_addr);
        wwasi::socket_addr(inst, expected, expected_addr);
        if actual_addr[..] != expected_addr[..] { print("wrong UDP sender"); exit(1); }
    }
    wwasi::close_sockets(ctx);
}

// The server withholds the first reply until two independent lookups
// have reached the wire. This also covers ownership of borrowed pollables.
fn async_dns(port: i64) {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    var store = wrt::Store {};
    wrt::store_init(store,eng);
    var linker = wcomp::ComponentLinker {};
    var ctx = wwasi::Preview2 { allow_net: true, dns_port: port, .. };
    ctx.dns_config.append("nameserver 127.0.0.1\n");
    success(wwasi::add_preview2(linker,ctx));
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: linker, resources: table, store_id: store.store_id, .. };
    fn call(id: u32, values: const wcomp::ComponentVal[:]) -> wcomp::ComponentVal {
        var out = wcomp::ComponentVal {};
        success(wwasi::preview2_call(ctx,store,inst,wcomp::ComponentHostCall { id: id, .. },values,out));
        return out;
    }
    fn drop(kind: u32, val: wcomp::ComponentVal) {
        let entry, lookup = wcomp::get_checked(table,kind,val.bits as u32);
        success(lookup);
        let e = wcomp::drop_resource(eng,store,inst,entry.handle) { event, params, out =>
            wwasi::preview2_call(ctx,store,inst,event,params,out)
        };
        success(e);
    }
    let empty: wcomp::ComponentVal[0] = [];
    let network = call(wwasi::NET_INSTANCE,empty);
    fn resolve(name: const u8[:]) -> wcomp::ComponentVal {
        let res = call(wwasi::NET_RESOLVE,[network,wwasi::http_scalar(inst,wcomp::STRING,name)]);
        assert(res.bits == 0);
        return inst.children[res.first];
    }
    let first = resolve("waiting.test");
    let wait = call(wwasi::NET_SUBSCRIBE,[first]);
    let pending = call(wwasi::NET_NEXT,[first]);
    assert(pending.bits == 1 && inst.children[pending.first].bits == 8);
    assert(call(wwasi::P2_READY,[wait]).bits == 0);
    drop(ctx.net.resolver,first);
    let second = resolve("ready.test");
    let ready = call(wwasi::NET_SUBSCRIBE,[second]);
    let _ = call(wwasi::P2_BLOCK,[ready]);
    assert(call(wwasi::P2_READY,[ready]).bits == 1 && call(wwasi::P2_READY,[wait]).bits == 0);
    let answer = call(wwasi::NET_NEXT,[second]);
    assert(answer.bits == 0 && inst.children[answer.first].bits == 1);
    let end = call(wwasi::NET_NEXT,[second]);
    assert(end.bits == 0 && inst.children[end.first].bits == 0);
    drop(ctx.net.resolver,second);
    drop(ctx.pollable,ready);
    assert(ctx.dns_jobs.len == 2 && ctx.dns_jobs[0].token != 0);
    drop(ctx.pollable,wait);
    assert(ctx.dns_jobs[0].token == 0 && ctx.dns_jobs[0].udp < 0);
    drop(ctx.net.network,network);
    assert(ctx.resolvers.count == 0 && table.handles.count == 0);
    wwasi::close_sockets(ctx);
}

// Bypass the literal "localhost" shortcut for this check only. Verify
// that the platform resolver runs, and that cancellation releases its
// operation even when another lookup is active.
fn system_names() {
    var ctx = wwasi::Preview2 {};
    var denied = wwasi::Resolver {};
    ctx.allow_loopback = true;
    assert(wwasi::resolve_name(ctx,"alias.test",denied) == 1);
    var storage: u8[>..] = [];
    var retained = wwasi::DnsLookup {};
    wwasi::system_plan("localhost",retained,clock_ns()+3000000000);
    let _ = wwasi::dns_step(retained,storage,0);
    for _ in 4 {
        var q = wwasi::DnsLookup {};
        wwasi::system_plan("localhost",q,clock_ns()+3000000000);
        let _ = wwasi::dns_step(q,storage,0);
        wwasi::dns_close(q);
        assert(q.tcp == -1 && q.udp == -1 && q.system_state == 0 && q.system_ref == 0);
    }
    var r = wwasi::Resolver {};
    wwasi::dns_wait(retained,r);
    assert(r.answers.len > 0);
    for ip in r.answers { assert(wwasi::net_allowed(ctx,ip.addr)); }
}

fn main() {
    let argv = args();
    if argv.len == 2 && argv[1] == "system-dns" { system_names(); return; }
    if argv.len == 3 && argv[1] == "dns" {
        let dns_port, valid = parse_int(argv[2]);
        assert(valid);
        async_dns(dns_port);
        return;
    }
    var raw: u8[>..] = [];
    if !read_file(argv[1], raw) { exit(1); }
    run(raw, false, 64);
    run(raw, true, 64);
    run(raw, true, 2);
    let port, ok = parse_int(argv[4]);
    if !ok { exit(1); }
    raw.clear();
    if !read_file(argv[2], raw) { exit(1); }
    regressions(raw, true, port);
    raw.clear();
    if !read_file(argv[3], raw) { exit(1); }
    regressions(raw, false, port);
}
