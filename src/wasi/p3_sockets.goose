namespace wwasi;

import std;
import os;
import dictionary;
import runtime.store;
import component.linker;
import component.resource;
import component.channels;
import component.error;
import component.indirect;
import wasi.context;
import wasi.filesystem;
import wasi.fs_types;
import wasi.net_types;
import wasi.sockets;
import wasi.resolver;
import wasi.socket_io;
import wasi.native;
import wasi.p3_files;
import wasi.http_fields;

let P3_SEND: u32 = 152;
let P3_RECEIVE: u32 = 153;
let P3_UDP_CONNECT: u32 = 154;
let P3_DISCONNECT: u32 = 155;

fn add_p3_sockets(l: wcomp::ComponentLinker&, ctx: Preview2&) -> wcomp::ComponentError {
    let net = wcomp::linker_instance(l, 0, "wasi:sockets/types@0.3.0");
    let dns = wcomp::linker_instance(l, 0, "wasi:sockets/ip-name-lookup@0.3.0");
    ctx.net.tcp = wcomp::fresh_resource_type_id();
    ctx.net.udp = wcomp::fresh_resource_type_id();
    let tcp = wcomp::linker_resource(l, net, "tcp-socket", ctx.net.tcp);
    if tcp.kind != wcomp::ComponentErrorKind.None { return tcp; }
    let udp = wcomp::linker_resource(l, net, "udp-socket", ctx.net.udp);
    if udp.kind != wcomp::ComponentErrorKind.None { return udp; }
    let t = wcomp::handle_type(l, ctx.net.tcp, false);
    let u = wcomp::handle_type(l, ctx.net.udp, false);
    let own_t = wcomp::handle_type(l, ctx.net.tcp, true);
    let own_u = wcomp::handle_type(l, ctx.net.udp, true);
    let reason = unary_type(l, 0x6b, wcomp::STRING);
    let code = named_type(l, net, "error-code", 0x71,
        "access-denied not-supported invalid-argument out-of-memory timeout invalid-state address-not-bindable address-in-use remote-unreachable connection-refused connection-broken connection-reset connection-aborted datagram-too-large other",
        [0,0,0,0,0,0,0,0,0,0,0,0,0,0,reason]);
    let dns_code = named_type(l, dns, "error-code", 0x71,
        "access-denied invalid-argument name-unresolvable temporary-resolver-failure permanent-resolver-failure other",
        [0,0,0,0,0,reason]);
    let fam, ip, addr = address_types(l, net);
    ctx.net.ip = ip;
    ctx.net.err = code;
    ctx.net.addr = addr;
    wcomp::bind_member(l, net, "duration", 3, wcomp::U64);
    wcomp::bind_member(l, dns, "ip-address", 3, ip);
    let unit = result_type(l, 0, code);
    let address = result_type(l, addr, code);
    let completion = unary_type(l, 0x65, unit);
    let accept = unary_type(l, 0x66, own_t);
    let pair = net_tuple(l, [ctx.cli.stream, completion]);
    let datagram = net_tuple(l, [ctx.bytes_ty, addr]);
    let optional = unary_type(l, 0x6b, addr);
    let ips = unary_type(l, 0x70, ip);
    fn declare(name: const u8[:], params: const i64[:], ty: i64, id: u32) {
        ctx.net.results[id-NET_INSTANCE] = ty;
        let asynchronous = id == TCP_CONNECT || id == UDP_SEND || id == UDP_RECV || id == NET_RESOLVE;
        let group = if id == NET_RESOLVE { dns } else { net };
        let e = wcomp::linker_func(l, group, name, params, ty, id, asynchronous);
        if e.kind != wcomp::ComponentErrorKind.None { return e from add_p3_sockets; }
    }
    declare("[static]tcp-socket.create", [fam], result_type(l, own_t, code), TCP_CREATE);
    declare("[method]tcp-socket.bind", [t,addr], unit, TCP_BIND);
    declare("[method]tcp-socket.listen", [t], result_type(l, accept, code), TCP_LISTEN);
    declare("[method]tcp-socket.connect", [t,addr], unit, TCP_CONNECT);
    declare("[method]tcp-socket.send", [t,ctx.cli.stream], completion, P3_SEND);
    declare("[method]tcp-socket.receive", [t], pair, P3_RECEIVE);
    declare("[method]tcp-socket.get-local-address", [t], address, TCP_LOCAL);
    declare("[method]tcp-socket.get-remote-address", [t], address, TCP_REMOTE);
    declare("[method]tcp-socket.get-is-listening", [t], wcomp::BOOL, TCP_IS_LISTENING);
    declare("[method]tcp-socket.get-address-family", [t], fam, TCP_FAMILY);
    declare("[method]tcp-socket.set-listen-backlog-size", [t,wcomp::U64], unit, TCP_BACKLOG);
    declare("[static]udp-socket.create", [fam], result_type(l, own_u, code), UDP_CREATE);
    declare("[method]udp-socket.bind", [u,addr], unit, UDP_BIND);
    declare("[method]udp-socket.connect", [u,addr], unit, P3_UDP_CONNECT);
    declare("[method]udp-socket.disconnect", [u], unit, P3_DISCONNECT);
    declare("[method]udp-socket.send", [u,ctx.bytes_ty,optional], unit, UDP_SEND);
    declare("[method]udp-socket.receive", [u], result_type(l, datagram, code), UDP_RECV);
    declare("[method]udp-socket.get-local-address", [u], address, UDP_LOCAL);
    declare("[method]udp-socket.get-remote-address", [u], address, UDP_REMOTE);
    declare("[method]udp-socket.get-address-family", [u], fam, UDP_FAMILY);
    declare("resolve-addresses", [wcomp::STRING], result_type(l, ips, dns_code), NET_RESOLVE);
    return socket_options(l, ctx, net, net, t, u);
}

fn p3_lookup(ctx: Preview2&, s: const wrt::Store&, inst: wcomp::ComponentInstance&,
    event: wcomp::ComponentHostCall, name: const u8[:],
    ty: i64, out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    var r = Resolver {};
    var token = event.token;
    var failure: u64 = 0;
    if token == 0 {
        var granted = false;
        for grant in ctx.http_grants {
            if http_eq(grant.host, name) { granted = true; break; }
        }
        failure = resolve_name(ctx,name,r,granted,true);
        if failure == DNS_PENDING {
            failure = 0;
            token = dns_begin(ctx,name,if ctx.epoch_deadline >= 0 { ctx.epoch_deadline } else { 9223372036854775807 });
        }
    }
    while token != 0 {
        if s.cancelled || (ctx.epoch_deadline >= 0 && clock_ns() >= ctx.epoch_deadline) {
            dns_cancel(ctx,token);
            if !s.cancelled { ctx.epoch_expired = true; }
            return wcomp::component_error(wcomp::ComponentErrorKind.Runtime,
                if s.cancelled { "execution cancelled" } else { "execution interrupted" });
        }
        if dns_poll(ctx,token,r) { break; }
        if event.poll >= 0 {
            out.pending = true;
            out.bits = token;
            inst.wake_ns = clock_ns()+1000000;
            return wcomp::ComponentError {};
        }
        sleep_ms(1);
    }
    var n: i64 = 0;
    for answer in r.answers { if !ipv4_mapped(answer.addr) { n += 1; } }
    if failure != 0 || r.error != 0 || n == 0 {
        let code: u64 = if failure == 1 { 0 } else if failure != 0 { 1 } else { 2 };
        out = wcomp::variant_value(inst, ty, 1, wcomp::ComponentVal { ty: field_type(inst, ty, 1), bits: code, .. });
        return wcomp::ComponentError {};
    }
    let value = wcomp::ComponentVal { ty: field_type(inst, ty, 0), length: n, first: inst.children.len, .. };
    inst.children.resize(value.first+n, wcomp::ComponentVal {});
    var i: i64 = 0;
    for answer in r.answers {
        if ipv4_mapped(answer.addr) { continue; }
        let item = net_address(inst, ctx.net.ip, answer.addr, false);
        inst.children[value.first+i] = item;
        i += 1;
    }
    return net_ok(inst, out, ty, value);
}

// All descriptors are nonblocking. Bound each wait by the store's epoch
// deadline, and periodically revisit cancellation even without network events.
fn p3_wait(s: const wrt::Store&, fd: i64, events: u32, deadline: i64) -> i64 {
    loop {
        if s.cancelled { return -4; }
        if clock_ns() >= deadline { return -110; }
        let ready = wait_socket(fd, events, 10);
        if ready > 0 { return 0; }
        if ready < 0 && ready != -4 { return ready; }
    }
}

fn p3_local_address(ctx: const Preview2&, family: u64, addr: u8[28]&) {
    addr[0] = if family == 0 { 2 } else { 10 };
    if !ctx.allow_net && ctx.allow_loopback {
        if family == 0 { addr[4] = 127; addr[7] = 1; }
        else { addr[23] = 1; }
    }
}

fn p3_bind(sock: Socket&, addr: u8[28]&) -> i64 {
    let fd = native_socket(0, addr[0], if sock.udp { 2 } else { 1 }, addr);
    if fd < 0 { return fd; }
    let bound = native_socket(1, fd, 0, addr);
    if bound < 0 { close_file(fd); return bound; }
    let _ = native_socket(if sock.family == 0 { 10 } else { 11 },fd,sock.settings[4] as i64,addr);
    sock.fd = fd;
    sock.phase = S_BOUND;
    return 0;
}

fn p3_address(ctx: Preview2&, s: const wrt::Store&, inst: wcomp::ComponentInstance&, sock: Socket&,
    id: u32, value: wcomp::ComponentVal) -> u64 {
    let bind = id == TCP_BIND || id == UDP_BIND;
    if (bind && sock.phase != 0) || (!sock.udp && sock.phase > S_BOUND) { return 9; }
    if value.bits != sock.family { return 3; }
    var addr: u8[28] = [0; 28];
    socket_addr(inst, value, addr);
    if !net_allowed(ctx, addr) { return 1; }
    if bind { return p3_errno(p3_bind(sock, addr)); }
    if sock.udp {
        if sock.fd < 0 {
            var local: u8[28] = [0; 28];
            p3_local_address(ctx, sock.family, local);
            let rc = p3_bind(sock, local);
            if rc < 0 { return p3_errno(rc); }
        }
        sock.peer = addr;
        sock.phase = S_CONNECTED;
        return 0;
    }
    if sock.fd < 0 { sock.fd = native_socket(0, addr[0], 1, addr); }
    if sock.fd < 0 { return p3_errno(sock.fd); }
    var rc = native_socket(2, sock.fd, 0, addr);
    if rc == -115 {
        rc = p3_wait(s, sock.fd, 4, io_deadline(ctx, clock_ns()+10000000000));
        if rc == 0 { rc = native_socket(8, sock.fd, 0, addr); }
    }
    if rc == 0 {
        let _ = native_socket(if sock.family == 0 { 10 } else { 11 },sock.fd,sock.settings[4] as i64,addr);
    }
    sock.phase = if rc == 0 { S_CONNECTED } else { S_CLOSED };
    return p3_errno(rc);
}

fn p3_listen(ctx: Preview2&, inst: wcomp::ComponentInstance&, sock: Socket&, key: u64,
    ty: i64, out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    var addr: u8[28] = [0; 28];
    if sock.phase == 0 {
        p3_local_address(ctx, sock.family, addr);
        if !net_allowed(ctx, addr) { return net_fail(ctx, inst, out, ty, 1); }
        let rc = p3_bind(sock, addr);
        if rc < 0 { return net_fail(ctx, inst, out, ty, p3_errno(rc)); }
    }
    if sock.phase != S_BOUND { return net_fail(ctx, inst, out, ty, 9); }
    let stream = field_type(inst, ty, 0);
    let i, err = wcomp::new_channel(inst, stream);
    if err.kind != wcomp::ComponentErrorKind.None { return err; }
    let rc = native_socket(3, sock.fd, if sock.backlog > 2147483647 { 2147483647 } else { sock.backlog as i64 }, addr);
    if rc < 0 {
        wcomp::close_endpoint(inst, i, true);
        wcomp::close_endpoint(inst, i, false);
        return net_fail(ctx, inst, out, ty, p3_errno(rc));
    }
    sock.accept_settings = sock.settings;
    sock.phase = S_LISTENER;
    sock.refs += 1;
    inst.channels[i].host = TCP_LISTEN;
    inst.channels[i].host_key = key;
    return net_ok(inst, out, ty, wcomp::ComponentVal { ty: stream, bits: inst.channels[i].reader as u64, .. });
}

// Accepted descriptors count against both limits until the guest reads
// the stream. Allocate an owning component handle only at delivery.
fn p3_poll_listeners(ctx: Preview2&, inst: wcomp::ComponentInstance&) {
    for ch in inst.channels {
        if ch.host != TCP_LISTEN || ch.reader == 0 || ch.writer == 0 { continue; }
        let listener = ctx.sockets.get(ch.host_key);
        if !listener { continue; }
        var addr: u8[28] = [0; 28];
        while wcomp::channel_capacity(inst) > 0 && ctx.sockets.count+ctx.accepted.len < ctx.max_sockets {
            let fd = native_socket(4, listener.fd, 0, addr);
            if fd < 0 { break; }
            if !net_allowed(ctx, addr) { close_file(fd); break; }
            ctx.accepted.push(QueuedSocket { listener: ch.host_key, fd: fd });
            inst.buffered_items += 1;
        }
    }
}

fn p3_accept(ctx: Preview2&, s: const wrt::Store&, inst: wcomp::ComponentInstance&, i: i64, wait: bool,
    out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let ch = inst.channels[i];
    if ch.reader == 0 {
        var kept: i64 = 0;
        for child in ctx.accepted {
            if child.listener == ch.host_key { close_file(child.fd); wcomp::free_buffered(inst, 1); }
            else { ctx.accepted[kept] = child; kept += 1; }
        }
        ctx.accepted.resize(kept, QueuedSocket { listener: 0, fd: -1 });
        unref_socket(ctx, ch.host_key);
        wcomp::close_endpoint(inst, i, false);
        inst.channels[i].host = 0;
        return wcomp::ComponentError {};
    }
    var fd_listen: i64 = -1;
    var settings: u64[7] = [0; 7];
    var family: u64 = 0;
    {
        let listener = ctx.sockets.get(ch.host_key);
        if !listener { return wcomp::resource_error("missing listening socket"); }
        fd_listen = listener.fd;
        settings = listener.accept_settings;
        family = listener.family;
    }
    let limit = io_deadline(ctx, clock_ns()+30000000000);
    loop {
        p3_poll_listeners(ctx, inst);
        for n in ctx.accepted.len {
            if ctx.accepted[n].listener != ch.host_key { continue; }
            let fd = ctx.accepted[n].fd;
            for k in n+1..ctx.accepted.len { ctx.accepted[k-1] = ctx.accepted[k]; }
            let _ = ctx.accepted.pop();
            wcomp::free_buffered(inst, 1);
            let child = Socket { fd: fd, family: family, phase: S_CONNECTED, settings: settings, .. };
            return new_socket(ctx, inst, child, wcomp::channel_element(inst, ch.ty), out);
        }
        if !wait { return wcomp::ComponentError {}; }
        if ctx.sockets.count+ctx.accepted.len >= ctx.max_sockets || wcomp::channel_capacity(inst) <= 0 {
            return wcomp::component_error(wcomp::ComponentErrorKind.LimitExceeded, "socket or stream quota exceeded");
        }
        if p3_wait(s, fd_listen, 1, limit) != 0 { return wcomp::resource_error("TCP accept failed"); }
    }
}

// One reference per derived stream keeps the connection alive independently
// of the socket resource. Each direction may only be acquired once.
fn p3_finish_tcp(ctx: Preview2&, inst: wcomp::ComponentInstance&, index: i64, code: u64) -> wcomp::ComponentError {
    let ch = inst.channels[index];
    if ch.host_key != 0 { unref_socket(ctx, ch.host_key); }
    wcomp::close_endpoint(inst, index, ch.host_reads);
    inst.channels[index].host = 0;
    let start = inst.children.len;
    var state = wcomp::ComponentVal { ty: ctx.net.results[TCP_CONNECT-NET_INSTANCE], .. };
    if code != 0 { let _ = net_fail(ctx, inst, state, state.ty, code); }
    let status, e = wcomp::resolve_future(inst, ch.completion, state);
    inst.children.resize(start, wcomp::ComponentVal {});
    wcomp::close_endpoint(inst, ch.completion, false);
    if status == wcomp::CHANNEL_BLOCKED { return wcomp::component_error(wcomp::ComponentErrorKind.LimitExceeded, "async buffer full"); }
    return e;
}

fn p3_drive_tcp(ctx: Preview2&, s: const wrt::Store&, inst: wcomp::ComponentInstance&, index: i64,
    count: i64, blocking: bool = true) -> wcomp::ComponentError {
    let ch = inst.channels[index];
    if ch.host_reads {
        var rc = tcp_write(ctx, ch.host_key, inst.channel_bytes[ch.first..ch.first+ch.length], true, ch.writer == 0);
        wcomp::consume_bytes(inst, index, ch.length);
        if rc == 0 && ch.writer == 0 {
            let sock = ctx.sockets.get(ch.host_key);
            var addr: u8[28] = [0; 28];
            if sock { rc = native_socket(7, sock.fd, 1, addr); }
        }
        if rc < 0 || ch.writer == 0 { return p3_finish_tcp(ctx, inst, index, p3_errno(rc)); }
    } else {
        if ch.reader == 0 { return p3_finish_tcp(ctx, inst, index, 0); }
        let room = wcomp::channel_capacity(inst);
        let want = if count < room { count } else { room };
        if want <= 0 { return wcomp::ComponentError {}; }
        var bytes: u8[>..] = [];
        bytes.resize(want, 0);
        let n = tcp_read(ctx, s, ch.host_key, bytes, blocking);
        if !blocking && n == -11 { return wcomp::ComponentError {}; }
        if n <= 0 { return p3_finish_tcp(ctx, inst, index, p3_errno(n)); }
        let first = wcomp::reserve_bytes(inst, index, n);
        for i in n { inst.channel_bytes[first+i] = bytes[i]; }
    }
    return wcomp::ComponentError {};
}

fn p3_stream(ctx: Preview2&, s: const wrt::Store&, inst: wcomp::ComponentInstance&, key: u64, id: u32,
    args: const wcomp::ComponentVal[:], out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let input = id == P3_RECEIVE;
    let handle: u32 = if input { 0 } else { args[1].bits as! u32 };
    let index, e = connect_stream(inst, ctx.cli.stream, ctx.net.results[P3_SEND-NET_INSTANCE],
        ctx.net.results[P3_RECEIVE-NET_INSTANCE], id, input, handle, out);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    let sock = ctx.sockets.get(key);
    if !sock || sock.phase != S_CONNECTED || (if input { sock.receiving } else { sock.sending }) {
        return p3_finish_tcp(ctx, inst, index, 9);
    }
    if input { sock.receiving = true; } else { sock.sending = true; }
    inst.channels[index].host_key = key;
    sock.refs += 1;
    if input { return wcomp::ComponentError {}; }
    return p3_drive_tcp(ctx, s, inst, index, 0);
}

fn p3_datagram(ctx: Preview2&, s: const wrt::Store&, inst: wcomp::ComponentInstance&, sock: Socket&,
    id: u32, args: const wcomp::ComponentVal[:], ty: i64, out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    var addr: u8[28] = [0; 28];
    let deadline = io_deadline(ctx, clock_ns()+30000000000);
    if id == UDP_SEND {
        if args[1].length > 65507 { return net_fail(ctx, inst, out, ty, 17); }
        if args[2].bits == 0 {
            if sock.phase != S_CONNECTED { return net_fail(ctx, inst, out, ty, 3); }
            addr = sock.peer;
        } else {
            let v = inst.children[args[2].first];
            socket_addr(inst, v, addr);
            if v.bits != sock.family || (sock.phase == S_CONNECTED && addr[..] != sock.peer[..]) {
                return net_fail(ctx, inst, out, ty, 3);
            }
        }
        if !net_allowed(ctx, addr) { return net_fail(ctx, inst, out, ty, 1); }
        if sock.fd < 0 {
            var local: u8[28] = [0; 28];
            p3_local_address(ctx, sock.family, local);
            let rc = p3_bind(sock, local);
            if rc < 0 { return net_fail(ctx, inst, out, ty, p3_errno(rc)); }
        }
        loop {
            var rc = native_send(sock.fd, wcomp::byte_contents(inst, args[1]), addr);
            if rc == -4 { continue; }
            if rc == -11 {
                rc = p3_wait(s, sock.fd, 4, deadline);
                if rc == 0 { continue; }
            }
            if rc < 0 { return net_fail(ctx, inst, out, ty, p3_errno(rc)); }
            return net_ok(inst, out, ty, wcomp::ComponentVal {});
        }
    }
    if sock.fd < 0 { return net_fail(ctx, inst, out, ty, 9); }
    let start = inst.bytes.len;
    inst.bytes.resize(start+65535, 0);
    loop {
        var n = native_recv(sock.fd, inst.bytes[start..], addr);
        if n == -4 { continue; }
        if n == -11 {
            n = p3_wait(s, sock.fd, 1, deadline);
            if n == 0 { continue; }
        }
        if n < 0 {
            inst.bytes.resize(start, 0);
            return net_fail(ctx, inst, out, ty, p3_errno(n));
        }
        if !net_allowed(ctx, addr) || (sock.phase == S_CONNECTED && addr[..] != sock.peer[..]) {
            if clock_ns() < deadline { continue; }
            inst.bytes.resize(start, 0);
            return net_fail(ctx, inst, out, ty, 5);
        }
        inst.bytes.resize(start+n, 0);
        let remote = net_address(inst, ctx.net.addr, addr, true);
        let pair = wcomp::ComponentVal { ty: field_type(inst, ty, 0), length: 2, first: inst.children.len, .. };
        inst.children.push(wcomp::ComponentVal { ty: ctx.bytes_ty, bits: start as u64, length: n, .. });
        inst.children.push(remote);
        return net_ok(inst, out, ty, pair);
    }
}

fn p3_errno(rc: i64) -> u64 {
    if rc >= 0 { return 0; }
    if rc == -32 { return 18; }
    if rc == -100 || rc == -101 || rc == -113 { return 13; }
    let code = net_errno(rc);
    return if code == 0 { 19 } else { code };
}

fn p3_socket_call(ctx: Preview2&, s: const wrt::Store&, inst: wcomp::ComponentInstance&, event: wcomp::ComponentHostCall,
    args: const wcomp::ComponentVal[:], out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let id = event.id;
    if event.channel >= 0 {
        if id == TCP_LISTEN { return p3_accept(ctx, s, inst, event.channel, event.requested != 0, out); }
        return p3_drive_tcp(ctx, s, inst, event.channel, event.requested);
    }
    let ty = ctx.net.results[id-NET_INSTANCE];
    if id == NET_RESOLVE { return p3_lookup(ctx, s, inst, event, wcomp::byte_contents(inst, args[0]), ty, out); }
    if id == TCP_CREATE || id == UDP_CREATE { p3_poll_listeners(ctx, inst); }
    if id == TCP_CREATE || id == UDP_CREATE || (id >= TCP_LOCAL && id < TCP_SUBSCRIBE)
        || id == UDP_LOCAL || (id >= UDP_FAMILY && id < UDP_SUBSCRIBE) {
        return socket_call(ctx, inst, id, args, out);
    }
    let tcp = id < UDP_BIND || id == P3_SEND || id == P3_RECEIVE;
    let kind = if tcp { ctx.net.tcp } else { ctx.net.udp };
    let key, e = wcomp::get_payload(inst.resources, kind, args[0].bits as u32, kind);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    if id == P3_SEND || id == P3_RECEIVE { return p3_stream(ctx, s, inst, key, id, args, out); }
    let sock = ctx.sockets.get(key);
    if !sock { return wcomp::resource_error("missing socket"); }
    if id == TCP_LISTEN { return p3_listen(ctx, inst, sock, key, ty, out); }
    if id == UDP_SEND || id == UDP_RECV { return p3_datagram(ctx, s, inst, sock, id, args, ty, out); }
    if id == UDP_REMOTE || id == P3_DISCONNECT {
        if sock.phase != S_CONNECTED { return net_fail(ctx, inst, out, ty, 9); }
        if id == UDP_REMOTE {
            let peer = net_address(inst, ctx.net.addr, sock.peer, true);
            return net_ok(inst, out, ty, peer);
        }
        sock.phase = S_BOUND;
        sock.peer = [0; 28];
    } else {
        let code = p3_address(ctx, s, inst, sock, id, args[1]);
        if code != 0 { return net_fail(ctx, inst, out, ty, code); }
    }
    return net_ok(inst, out, ty, wcomp::ComponentVal {});
}
