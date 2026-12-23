namespace wwasi;

import std;
import component.linker;
import component.resource;
import component.error;
import wasi.context;
import wasi.fs_types;

let NET_INSTANCE: u32 = 100;
let TCP_CREATE: u32 = 101;
let UDP_CREATE: u32 = 102;
let TCP_BIND: u32 = 103;
let TCP_BOUND: u32 = 104;
let TCP_CONNECT: u32 = 105;
let TCP_CONNECTED: u32 = 106;
let TCP_LISTEN: u32 = 107;
let TCP_LISTENING: u32 = 108;
let TCP_ACCEPT: u32 = 109;
let TCP_LOCAL: u32 = 110;
let TCP_REMOTE: u32 = 111;
let TCP_IS_LISTENING: u32 = 112;
let TCP_FAMILY: u32 = 113;
let TCP_BACKLOG: u32 = 114;
let TCP_KEEP: u32 = 115;
let TCP_SUBSCRIBE: u32 = 129;
let TCP_SHUTDOWN: u32 = 130;
let UDP_BIND: u32 = 131;
let UDP_BOUND: u32 = 132;
let UDP_STREAM: u32 = 133;
let UDP_LOCAL: u32 = 134;
let UDP_REMOTE: u32 = 135;
let UDP_FAMILY: u32 = 136;
let UDP_HOP: u32 = 137;
let UDP_SUBSCRIBE: u32 = 143;
let UDP_RECV: u32 = 144;
let UDP_IN_SUBSCRIBE: u32 = 145;
let UDP_CHECK: u32 = 146;
let UDP_SEND: u32 = 147;
let UDP_OUT_SUBSCRIBE: u32 = 148;
let NET_RESOLVE: u32 = 149;
let NET_NEXT: u32 = 150;
let NET_SUBSCRIBE: u32 = 151;

fn net_tuple(l: wcomp::ComponentLinker&, elems: const i64[:]) -> i64 {
    let first = l.fields.len;
    for elem in elems { l.fields.push(wcomp::TypeField { ty: elem, .. }); }
    return wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x6f, first: first, end: l.fields.len, .. });
}

fn add_sockets(l: wcomp::ComponentLinker&, ctx: Preview2&) -> wcomp::ComponentError {
    let unit: i64[0] = [];
    let net = wcomp::linker_instance(l, 0, "wasi:sockets/network@0.2.0");
    let instance = wcomp::linker_instance(l, 0, "wasi:sockets/instance-network@0.2.0");
    let tc = wcomp::linker_instance(l, 0, "wasi:sockets/tcp-create-socket@0.2.0");
    let uc = wcomp::linker_instance(l, 0, "wasi:sockets/udp-create-socket@0.2.0");
    let tcp = wcomp::linker_instance(l, 0, "wasi:sockets/tcp@0.2.0");
    let udp = wcomp::linker_instance(l, 0, "wasi:sockets/udp@0.2.0");
    let dns = wcomp::linker_instance(l, 0, "wasi:sockets/ip-name-lookup@0.2.0");
    // The first failure is kept and stops later registrations.
    var failed = wcomp::ComponentError {};
    fn resource(group: i64, name: const u8[:], rid: u32) {
        if failed.kind == wcomp::ComponentErrorKind.None { failed = wcomp::linker_resource(l, group, name, rid); }
    }
    ctx.net.network = wcomp::fresh_resource_type_id();
    ctx.net.tcp = wcomp::fresh_resource_type_id();
    ctx.net.udp = wcomp::fresh_resource_type_id();
    ctx.net.receive = wcomp::fresh_resource_type_id();
    ctx.net.send = wcomp::fresh_resource_type_id();
    ctx.net.resolver = wcomp::fresh_resource_type_id();
    ctx.net.wait = wcomp::fresh_resource_type_id();
    for g in [net, instance, tc, uc, tcp, udp, dns] { resource(g, "network", ctx.net.network); }
    for g in [tc, tcp] { resource(g, "tcp-socket", ctx.net.tcp); }
    for g in [uc, udp] { resource(g, "udp-socket", ctx.net.udp); }
    for g in [tcp, udp, dns] { resource(g, "pollable", ctx.pollable); }
    resource(tcp, "input-stream", ctx.input);
    resource(tcp, "output-stream", ctx.output);
    resource(udp, "incoming-datagram-stream", ctx.net.receive);
    resource(udp, "outgoing-datagram-stream", ctx.net.send);
    resource(dns, "resolve-address-stream", ctx.net.resolver);
    let code = named_type(l, net, "error-code", 0x6d,
        "unknown access-denied not-supported invalid-argument out-of-memory timeout concurrency-conflict not-in-progress would-block invalid-state new-socket-limit address-not-bindable address-in-use remote-unreachable connection-refused connection-reset connection-aborted datagram-too-large name-unresolvable temporary-resolver-failure permanent-resolver-failure", unit);
    let fam, ip, addr = address_types(l, net);
    for g in [tc, uc, tcp, udp, dns] {
        wcomp::bind_member(l, g, "error-code", 3, code);
        if g != dns { wcomp::bind_member(l, g, "ip-address-family", 3, fam); }
    }
    for g in [tcp, udp] { wcomp::bind_member(l, g, "ip-socket-address", 3, addr); }
    wcomp::bind_member(l, dns, "ip-address", 3, ip);
    wcomp::bind_member(l, tcp, "duration", 3, wcomp::U64);
    let shutdown = named_type(l, tcp, "shutdown-type", 0x6d, "receive send both", unit);
    let optional = unary_type(l, 0x6b, addr);
    let incoming = named_type(l, udp, "incoming-datagram", 0x72, "data remote-address", [ctx.bytes_ty, addr]);
    let outgoing = named_type(l, udp, "outgoing-datagram", 0x72, "data remote-address", [ctx.bytes_ty, optional]);
    let send_list = unary_type(l, 0x70, outgoing);
    let recv_list = unary_type(l, 0x70, incoming);
    let network = wcomp::handle_type(l, ctx.net.network, false);
    let t = wcomp::handle_type(l, ctx.net.tcp, false);
    let u = wcomp::handle_type(l, ctx.net.udp, false);
    let own_t = wcomp::handle_type(l, ctx.net.tcp, true);
    let own_u = wcomp::handle_type(l, ctx.net.udp, true);
    let pair = net_tuple(l, [ctx.own_input, ctx.own_output]);
    let triple = net_tuple(l, [own_t, ctx.own_input, ctx.own_output]);
    let receiver = wcomp::handle_type(l, ctx.net.receive, false);
    let sender = wcomp::handle_type(l, ctx.net.send, false);
    let own_receiver = wcomp::handle_type(l, ctx.net.receive, true);
    let own_sender = wcomp::handle_type(l, ctx.net.send, true);
    let datagrams = net_tuple(l, [own_receiver, own_sender]);
    let resolver = wcomp::handle_type(l, ctx.net.resolver, false);
    let own_resolver = wcomp::handle_type(l, ctx.net.resolver, true);
    let own_network = wcomp::handle_type(l, ctx.net.network, true);
    ctx.net.err = code;
    ctx.net.addr = addr;
    ctx.net.ip = ip;
    fn declare(g: i64, name: const u8[:], params: const i64[:], ok: i64, id: u32) {
        if failed.kind != wcomp::ComponentErrorKind.None { return; }
        let direct = id == NET_INSTANCE || id == TCP_IS_LISTENING || id == TCP_FAMILY || id == UDP_FAMILY || ok == ctx.own_poll;
        let ty = if direct { ok } else { result_type(l, ok, code) };
        ctx.net.results[id-NET_INSTANCE] = ty;
        failed = wcomp::linker_func(l, g, name, params, ty, id);
    }
    declare(instance, "instance-network", unit, own_network, NET_INSTANCE);
    declare(tc, "create-tcp-socket", [fam], own_t, TCP_CREATE);
    declare(uc, "create-udp-socket", [fam], own_u, UDP_CREATE);
    let tcp_methods = ["start-bind","finish-bind","start-connect","finish-connect","start-listen","finish-listen",
        "accept","local-address","remote-address","is-listening","address-family","set-listen-backlog-size"];
    let tcp_results: i64[12] = [0,0,0,pair,0,0,triple,addr,addr,wcomp::BOOL,fam,0];
    for i in tcp_methods.len {
        let id = TCP_BIND+(i as u32);
        var name: u8[..80] = "";
        format(name, "[method]tcp-socket.", tcp_methods[i]);
        var params: i64[..3] = [t];
        if id == TCP_BIND || id == TCP_CONNECT { params.push(network); params.push(addr); }
        if id == TCP_BACKLOG { params.push(wcomp::U64); }
        declare(tcp, name, params, tcp_results[i], id);
    }
    declare(tcp, "[method]tcp-socket.subscribe", [t], ctx.own_poll, TCP_SUBSCRIBE);
    declare(tcp, "[method]tcp-socket.shutdown", [t,shutdown], 0, TCP_SHUTDOWN);
    if failed.kind != wcomp::ComponentErrorKind.None { return failed; }
    let settings = socket_options(l, ctx, tcp, udp, t, u);
    if settings.kind != wcomp::ComponentErrorKind.None { return settings; }
    declare(udp, "[method]udp-socket.start-bind", [u,network,addr], 0, UDP_BIND);
    declare(udp, "[method]udp-socket.finish-bind", [u], 0, UDP_BOUND);
    declare(udp, "[method]udp-socket.stream", [u,optional], datagrams, UDP_STREAM);
    declare(udp, "[method]udp-socket.local-address", [u], addr, UDP_LOCAL);
    declare(udp, "[method]udp-socket.remote-address", [u], addr, UDP_REMOTE);
    declare(udp, "[method]udp-socket.address-family", [u], fam, UDP_FAMILY);
    declare(udp, "[method]udp-socket.subscribe", [u], ctx.own_poll, UDP_SUBSCRIBE);
    declare(udp, "[method]incoming-datagram-stream.receive", [receiver,wcomp::U64], recv_list, UDP_RECV);
    declare(udp, "[method]incoming-datagram-stream.subscribe", [receiver], ctx.own_poll, UDP_IN_SUBSCRIBE);
    declare(udp, "[method]outgoing-datagram-stream.check-send", [sender], wcomp::U64, UDP_CHECK);
    declare(udp, "[method]outgoing-datagram-stream.send", [sender,send_list], wcomp::U64, UDP_SEND);
    declare(udp, "[method]outgoing-datagram-stream.subscribe", [sender], ctx.own_poll, UDP_OUT_SUBSCRIBE);
    let next = unary_type(l, 0x6b, ip);
    declare(dns, "resolve-addresses", [network,wcomp::STRING], own_resolver, NET_RESOLVE);
    declare(dns, "[method]resolve-address-stream.resolve-next-address", [resolver], next, NET_NEXT);
    declare(dns, "[method]resolve-address-stream.subscribe", [resolver], ctx.own_poll, NET_SUBSCRIBE);
    return failed;
}

fn address_types(l: wcomp::ComponentLinker&, net: i64) -> i64, i64, i64 {
    let unit: i64[0] = [];
    let fam = named_type(l, net, "ip-address-family", 0x6d, "ipv4 ipv6", unit);
    let v4 = net_tuple(l, [wcomp::U8,wcomp::U8,wcomp::U8,wcomp::U8]);
    let v6 = net_tuple(l, [wcomp::U16,wcomp::U16,wcomp::U16,wcomp::U16,wcomp::U16,wcomp::U16,wcomp::U16,wcomp::U16]);
    wcomp::bind_member(l, net, "ipv4-address", 3, v4);
    wcomp::bind_member(l, net, "ipv6-address", 3, v6);
    let ip = named_type(l, net, "ip-address", 0x71, "ipv4 ipv6", [v4, v6]);
    let sa4 = named_type(l, net, "ipv4-socket-address", 0x72, "port address", [wcomp::U16, v4]);
    let sa6 = named_type(l, net, "ipv6-socket-address", 0x72, "port flow-info address scope-id", [wcomp::U16,wcomp::U32,v6,wcomp::U32]);
    let addr = named_type(l, net, "ip-socket-address", 0x71, "ipv4 ipv6", [sa4, sa6]);
    return fam, ip, addr;
}

fn socket_options(l: wcomp::ComponentLinker&, ctx: Preview2&, tcp: i64, udp: i64, t: i64, u: i64) -> wcomp::ComponentError {
    var failed = wcomp::ComponentError {};
    fn declare(g: i64, name: const u8[:], params: const i64[:], ok: i64, id: u32) {
        if failed.kind != wcomp::ComponentErrorKind.None { return; }
        let ty = result_type(l, ok, ctx.net.err);
        ctx.net.results[id-NET_INSTANCE] = ty;
        failed = wcomp::linker_func(l, g, name, params, ty, id);
    }
    let opts = ["keep-alive-enabled","keep-alive-idle-time","keep-alive-interval","keep-alive-count","hop-limit","receive-buffer-size","send-buffer-size"];
    let types = [wcomp::BOOL,wcomp::U64,wcomp::U64,wcomp::U32,wcomp::U8,wcomp::U64,wcomp::U64];
    for i in 10 {
        let j = if i < 7 { i } else { i-3 };
        let id = if i < 7 { TCP_KEEP+(2*i as u32) } else { UDP_HOP+(2*(i-7) as u32) };
        let group = if i < 7 { tcp } else { udp };
        let ty = if i < 7 { t } else { u };
        let prefix = if i < 7 { "[method]tcp-socket." } else { "[method]udp-socket." };
        var name: u8[..80] = "";
        var set: u8[..80] = "";
        let suffix = if i == 7 { "unicast-hop-limit" } else { opts[j] };
        format(name, prefix, if ctx.preview3 { "get-" } else { "" }, suffix);
        format(set, prefix, "set-", suffix);
        declare(group, name, [ty], types[j], id);
        declare(group, set, [ty, types[j]], 0, id+1);
    }
    return failed;
}
