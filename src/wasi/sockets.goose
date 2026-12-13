namespace wwasi;

import std;
import binary;
import dictionary;
import component.linker;
import component.error;
import component.resource;
import component.indirect;
import wasi.context;
import wasi.filesystem;
import wasi.net_types;
import wasi.native;
import wasi.socket_io;

fn net_errno(rc: i64) -> u64 {
    if rc == -1 || rc == -13 { return 1; }
    if rc == -38 || rc == -95 { return 2; }
    if rc == -22 { return 3; }
    if rc == -12 { return 4; }
    if rc == -110 { return 5; }
    if rc == -11 || rc == -115 { return 8; }
    if rc == -99 { return 11; }
    if rc == -98 { return 12; }
    if rc == -111 { return 14; }
    if rc == -104 { return 15; }
    if rc == -103 { return 16; }
    if rc == -90 { return 17; }
    return 0;
}

fn net_fail(ctx: const Preview2&, inst: wcomp::ComponentInstance&, out: wcomp::ComponentVal&, ty: i64, code: u64) -> wcomp::ComponentError {
    let index = if ctx.preview3 { socket_error_index(code) } else { code };
    var reason = wcomp::ComponentVal { ty: ctx.net.err, bits: index, .. };
    if ctx.preview3 && index == 14 {
        let detail = wcomp::ComponentVal { ty: field_type(inst, ctx.net.err, 14), .. };
        reason = wcomp::variant_value(inst, ctx.net.err, index, detail);
    }
    out = wcomp::variant_value(inst, ty, 1, reason);
    return wcomp::ComponentError {};
}

fn net_ok(inst: wcomp::ComponentInstance&, out: wcomp::ComponentVal&, ty: i64, value: wcomp::ComponentVal) -> wcomp::ComponentError {
    if value.ty == 0 { out = wcomp::ComponentVal { ty: ty, .. }; }
    else { out = wcomp::variant_value(inst, ty, 0, value); }
    return wcomp::ComponentError {};
}

fn unref_socket(ctx: Preview2&, key: u64) {
    var fd: i64 = -1;
    {
        let sock = ctx.sockets.get(key);
        if sock {
            sock.refs -= 1;
            if sock.refs != 0 { return; }
            if sock.buffer >= 0 { ctx.free_buffers.push(sock.buffer); }
            fd = sock.fd;
        } else { return; }
    }
    let _ = ctx.sockets.remove(key);
    close_file(fd);
}

fn release_socket_ref(ctx: Preview2&, table: dictionary<u64,SocketRef>&, id: u64) {
    var key: u64 = 0;
    {
        let r = table.get(id);
        if r { key = r.key; } else { return; }
    }
    let _ = table.remove(id);
    unref_socket(ctx, key);
}

fn release_socket(ctx: Preview2&, kind: u32, key: u64) {
    if kind == ctx.net.tcp || kind == ctx.net.udp { unref_socket(ctx, key); }
    else if kind == ctx.net.resolver { let _ = ctx.resolvers.remove(key); }
    else if kind == ctx.net.wait { release_socket_ref(ctx, ctx.socket_waits, key); }
    else if kind == ctx.net.send || kind == ctx.net.receive { release_socket_ref(ctx, ctx.datagram_streams, key); }
    else if kind == ctx.input { release_socket_ref(ctx, ctx.socket_inputs, key); }
    else if kind == ctx.output { release_socket_ref(ctx, ctx.socket_outputs, key); }
}

fn close_sockets(ctx: Preview2&) {
    ctx.sockets.each() { id, sock => let _ = id; close_file(sock.fd); };
    ctx.sockets.clear();
    for child in ctx.accepted { close_file(child.fd); }
    ctx.accepted.clear();
    ctx.messages.each() { id, m => let _ = id; if m.exchange.active { close_file(m.exchange.fd); } };
    for idle in ctx.http_idle { close_file(idle.fd); }
    ctx.http_idle.clear();
    ctx.messages.clear();
    ctx.http_pool.clear();
    ctx.http_free.clear();
    ctx.http_inputs.clear();
    ctx.inflight_http = 0;
    ctx.send_buffers.clear();
    ctx.free_buffers.clear();
    ctx.socket_waits.clear();
    ctx.socket_inputs.clear();
    ctx.socket_outputs.clear();
    ctx.datagram_streams.clear();
    ctx.resolvers.clear();
}

// Convert Canonical ABI fields into a Linux sockaddr. Port and address
// segments use network byte order. Scope ID uses native byte order.
fn socket_addr(inst: const wcomp::ComponentInstance&, value: wcomp::ComponentVal, addr: u8[28]&) {
    let v6 = value.bits == 1;
    let record = inst.children[value.first];
    let port = inst.children[record.first].bits;
    addr[0] = if v6 { 10 } else { 2 };
    addr[2] = (port >> 8) as! u8;
    addr[3] = port as! u8;
    let ip = inst.children[record.first+(if v6 { 2 } else { 1 })];
    if v6 {
        let flow = inst.children[record.first+1].bits;
        let scope = inst.children[record.first+3].bits;
        for i in 4 {
            addr[7-i] = (flow >> (8*i)) as! u8;
            addr[24+i] = (scope >> (8*i)) as! u8;
        }
        for i in 8 {
            let v = inst.children[ip.first+i].bits;
            addr[8+i*2] = (v >> 8) as! u8;
            addr[9+i*2] = v as! u8;
        }
    } else {
        for i in 4 { addr[4+i] = inst.children[ip.first+i].bits as! u8; }
    }
}

fn net_allowed(ctx: const Preview2&, addr: const u8[:]) -> bool {
    if ctx.allow_net { return true; }
    if !ctx.allow_loopback { return false; }
    if addr[0] == 2 { return addr[4] == 127; }
    if addr[0] != 10 { return false; }
    for i in 8..18 { if addr[i] != 0 { return false; } }
    if addr[18] == 255 && addr[19] == 255 { return addr[20] == 127; }
    for i in 18..23 { if addr[i] != 0 { return false; } }
    return addr[23] == 1;
}

fn net_address(inst: wcomp::ComponentInstance&, ty: i64, addr: const u8[:], with_port: bool) -> wcomp::ComponentVal {
    let v6 = addr[0] == 10;
    let tag: i64 = if v6 { 1 } else { 0 };
    let payload = field_type(inst, ty, tag);
    let ip = if with_port { field_type(inst, payload, tag+1) } else { payload };
    let start = inst.children.len;
    if v6 {
        for i in 8 {
            let value = (addr[8+i*2] as u64)*256+(addr[9+i*2] as u64);
            inst.children.push(wcomp::ComponentVal { ty: wcomp::U16, bits: value, .. });
        }
    } else {
        for i in 4 { inst.children.push(wcomp::ComponentVal { ty: wcomp::U8, bits: addr[4+i], .. }); }
    }
    var item = wcomp::ComponentVal { ty: ip, length: inst.children.len-start, first: start, .. };
    if with_port {
        let offset = inst.children.len;
        let port = (addr[2] as u64)*256+(addr[3] as u64);
        inst.children.push(wcomp::ComponentVal { ty: wcomp::U16, bits: port, .. });
        if v6 {
            let flow, _ = binary::read_u32be(addr, 4);
            inst.children.push(wcomp::ComponentVal { ty: wcomp::U32, bits: flow, .. });
        }
        inst.children.push(item);
        if v6 {
            let scope, _ = binary::read_u32le(addr, 24);
            inst.children.push(wcomp::ComponentVal { ty: wcomp::U32, bits: scope, .. });
        }
        item = wcomp::ComponentVal { ty: payload, length: inst.children.len-offset, first: offset, .. };
    }
    return wcomp::variant_value(inst, ty, tag as u64, item);
}

fn new_socket(ctx: Preview2&, inst: wcomp::ComponentInstance&, sock: Socket, ty: i64, out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    ctx.next_net += 1;
    let key = ctx.next_net;
    let err = p2_handle(inst, out, if sock.udp { ctx.net.udp } else { ctx.net.tcp }, ty, key);
    if err.kind != wcomp::ComponentErrorKind.None { close_file(sock.fd); return err; }
    let _ = ctx.sockets.insert(key, sock);
    return err;
}

fn net_pollable(ctx: Preview2&, inst: wcomp::ComponentInstance&, out: wcomp::ComponentVal&, r: SocketRef) -> wcomp::ComponentError {
    let sock = ctx.sockets.get(r.key);
    if sock { sock.refs += 1; } else { return wcomp::resource_error("unknown socket"); }
    ctx.next_net += 1;
    let h, e = wcomp::new_host_own(inst.resources, ctx.pollable, ctx.net.wait, ctx.next_net);
    if e.kind != wcomp::ComponentErrorKind.None { unref_socket(ctx, r.key); return e; }
    let _ = ctx.socket_waits.insert(ctx.next_net, r);
    out.ty = ctx.own_poll;
    out.bits = h.table_id as u64;
    return wcomp::ComponentError {};
}

fn socket_call(ctx: Preview2&, inst: wcomp::ComponentInstance&, id: u32,
    args: const wcomp::ComponentVal[:], out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let ty = ctx.net.results[id-NET_INSTANCE];
    if id == NET_INSTANCE { return p2_handle(inst, out, ctx.net.network, ty, 0); }
    if id == TCP_CREATE || id == UDP_CREATE {
        if ctx.sockets.count+ctx.accepted.len >= ctx.max_sockets { return net_fail(ctx, inst, out, ty, 10); }
        var item = wcomp::ComponentVal {};
        let e = new_socket(ctx, inst, Socket { family: args[0].bits, udp: id == UDP_CREATE, .. }, field_type(inst, ty, 0), item);
        if e.kind != wcomp::ComponentErrorKind.None { return e; }
        return net_ok(inst, out, ty, item);
    }
    if id >= NET_RESOLVE { return resolve_call(ctx, inst, id, args, ty, out); }
    if id >= UDP_RECV { return datagram_call(ctx, inst, id, args, ty, out); }
    let kind = if id < UDP_BIND { ctx.net.tcp } else { ctx.net.udp };
    let key, e = wcomp::get_payload(inst.resources, kind, args[0].bits as u32, kind);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    var sock = Socket {};
    {
        let ref = ctx.sockets.get(key);
        if ref { sock = ref; } else { return wcomp::resource_error("unknown socket"); }
    }
    if id == TCP_FAMILY || id == UDP_FAMILY || id == TCP_IS_LISTENING {
        out.ty = ty;
        out.bits = if id != TCP_IS_LISTENING { sock.family } else if sock.phase == S_LISTENER { 1 } else { 0 };
        return wcomp::ComponentError {};
    }
    if id == TCP_SUBSCRIBE || id == UDP_SUBSCRIBE {
        return net_pollable(ctx, inst, out, SocketRef { key: key, .. });
    }
    let status = socket_step(ctx, inst, sock, key, id, args, ty, out);
    let _ = ctx.sockets.insert(key, sock);
    return status;
}

fn socket_step(ctx: Preview2&, inst: wcomp::ComponentInstance&, sock: Socket&, key: u64, id: u32,
    args: const wcomp::ComponentVal[:], ty: i64, out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    var addr: u8[28] = [0; 28];
    var value = wcomp::ComponentVal {};
    if id == TCP_BIND || id == UDP_BIND || id == TCP_CONNECT {
        let _, err = wcomp::get_payload(inst.resources, ctx.net.network, args[1].bits as u32, ctx.net.network);
        if err.kind != wcomp::ComponentErrorKind.None { return err; }
        let connect = id == TCP_CONNECT;
        if connect && sock.phase == S_BOUND { return net_fail(ctx, inst, out, ty, 2); }
        if sock.phase != 0 { return net_fail(ctx, inst, out, ty, 9); }
        socket_addr(inst, args[2], addr);
        if args[2].bits != sock.family || (connect && addr[2] == 0 && addr[3] == 0) { return net_fail(ctx, inst, out, ty, 3); }
        if !net_allowed(ctx, addr) { return net_fail(ctx, inst, out, ty, 1); }
        sock.fd = native_socket(0, addr[0], if sock.udp { 2 } else { 1 }, addr);
        if sock.fd < 0 { return net_fail(ctx, inst, out, ty, net_errno(sock.fd)); }
        sock.phase = if connect { S_CONNECTING } else { S_BINDING };
        sock.error = native_socket(if connect { 2 } else { 1 }, sock.fd, 0, addr);
    } else if id == TCP_BOUND || id == UDP_BOUND || id == TCP_LISTENING {
        let listen = id == TCP_LISTENING;
        if sock.phase != (if listen { S_START_LISTEN } else { S_BINDING }) { return net_fail(ctx, inst, out, ty, 7); }
        if id == UDP_BOUND && sock.error == 0 { sock.error = native_socket(5, sock.fd, 0, sock.bound); }
        if sock.error < 0 {
            if listen {
                sock.phase = S_BOUND;
                return net_fail(ctx, inst, out, ty, net_errno(sock.error));
            }
            close_file(sock.fd);
            sock.fd = -1;
            sock.phase = 0;
            return net_fail(ctx, inst, out, ty, net_errno(sock.error));
        }
        sock.phase = if listen { S_LISTENER } else { S_BOUND };
    } else if id == TCP_CONNECTED || id == TCP_ACCEPT || id == UDP_STREAM {
        return socket_streams(ctx, inst, sock, key, id, args, ty, out);
    } else if id == TCP_LISTEN {
        if sock.phase != S_BOUND { return net_fail(ctx, inst, out, ty, 9); }
        sock.phase = S_START_LISTEN;
        sock.error = native_socket(3, sock.fd, if sock.backlog > 2147483647 { 2147483647 } else { sock.backlog as i64 }, addr);
    } else if id == TCP_LOCAL || id == TCP_REMOTE || id == UDP_LOCAL || id == UDP_REMOTE {
        let remote = id == TCP_REMOTE || id == UDP_REMOTE;
        if sock.phase != S_CONNECTED && (remote || (sock.phase != S_BOUND && sock.phase != S_START_LISTEN && sock.phase != S_LISTENER)) {
            return net_fail(ctx, inst, out, ty, 9);
        }
        let rc = native_socket(if remote { 6 } else { 5 }, sock.fd, 0, addr);
        if rc < 0 { return net_fail(ctx, inst, out, ty, net_errno(rc)); }
        value = net_address(inst, ctx.net.addr, addr, true);
    } else if id == TCP_BACKLOG {
        if args[1].bits == 0 { return net_fail(ctx, inst, out, ty, 3); }
        if sock.phase > S_BOUND { return net_fail(ctx, inst, out, ty, 9); }
        sock.backlog = args[1].bits;
    } else if id == TCP_SHUTDOWN {
        if sock.phase != S_CONNECTED { return net_fail(ctx, inst, out, ty, 9); }
        if args[1].bits != 0 {
            let status = drain_tcp(ctx, sock, true);
            if status < 0 { return net_fail(ctx, inst, out, ty, net_errno(status)); }
        }
        let rc = native_socket(7, sock.fd, args[1].bits as i64, addr);
        if rc < 0 { return net_fail(ctx, inst, out, ty, net_errno(rc)); }
    } else if (id >= TCP_KEEP && id < TCP_SUBSCRIBE) || (id >= UDP_HOP && id < UDP_SUBSCRIBE) {
        let n = if sock.udp { id-UDP_HOP+8 } else { id-TCP_KEEP };
        if (n & 1) != 0 {
            if n > 1 && args[1].bits == 0 { return net_fail(ctx, inst, out, ty, 3); }
            sock.settings[n/2] = args[1].bits;
            if n == 9 && (sock.phase == S_CONNECTED || (sock.udp && sock.phase == S_BOUND)) {
                let _ = native_socket(if sock.family == 0 { 10 } else { 11 }, sock.fd, sock.settings[4] as i64, addr);
            }
        } else {
            value.ty = field_type(inst, ty, 0);
            value.bits = sock.settings[n/2];
        }
    } else { return net_fail(ctx, inst, out, ty, 2); }
    return net_ok(inst, out, ty, value);
}

fn socket_streams(ctx: Preview2&, inst: wcomp::ComponentInstance&, sock: Socket&, key: u64, id: u32,
    args: const wcomp::ComponentVal[:], ty: i64, out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let tuple = field_type(inst, ty, 0);
    let accept = id == TCP_ACCEPT;
    let count: i64 = if accept { 3 } else { 2 };
    if inst.resources.handles.count+count > inst.resources.max_handles {
        return wcomp::component_error(wcomp::ComponentErrorKind.LimitExceeded, "socket stream handles exceed resource limit");
    }
    var addr: u8[28] = [0; 28];
    var target = key;
    let start = inst.children.len;
    if accept {
        if sock.phase != S_LISTENER { return net_fail(ctx, inst, out, ty, 9); }
        if ctx.sockets.count+ctx.accepted.len >= ctx.max_sockets { return net_fail(ctx, inst, out, ty, 10); }
        let fd = native_socket(4, sock.fd, 0, addr);
        if fd < 0 { return net_fail(ctx, inst, out, ty, net_errno(fd)); }
        let child = Socket { fd: fd, family: sock.family, phase: S_CONNECTED, refs: 3, .. };
        var h = wcomp::ComponentVal {};
        let e = new_socket(ctx, inst, child, field_type(inst, tuple, 0), h);
        if e.kind != wcomp::ComponentErrorKind.None { return e; }
        target = ctx.next_net;
        inst.children.push(h);
    } else if id == TCP_CONNECTED {
        if sock.phase != S_CONNECTING { return net_fail(ctx, inst, out, ty, 7); }
        if sock.error == -115 {
            if wait_socket(sock.fd, 4, 0) <= 0 { return net_fail(ctx, inst, out, ty, 8); }
            sock.error = native_socket(8, sock.fd, 0, addr);
        }
        if sock.error < 0 {
            sock.phase = S_CLOSED;
            return net_fail(ctx, inst, out, ty, net_errno(sock.error));
        }
        sock.phase = S_CONNECTED;
    } else {
        if sock.phase != S_BOUND && sock.phase != S_CONNECTED { return net_fail(ctx, inst, out, ty, 9); }
        let connect = args[1].bits != 0;
        if connect {
            let remote = inst.children[args[1].first];
            socket_addr(inst, remote, addr);
            if remote.bits != sock.family || (addr[2] == 0 && addr[3] == 0) { return net_fail(ctx, inst, out, ty, 3); }
            if !net_allowed(ctx, addr) { return net_fail(ctx, inst, out, ty, 1); }
            let rc = native_socket(2, sock.fd, 0, addr);
            if rc < 0 { return net_fail(ctx, inst, out, ty, net_errno(rc)); }
            sock.phase = S_CONNECTED;
            sock.peer = addr;
        } else if sock.phase == S_CONNECTED {
            // Linux can release an ephemeral port on AF_UNSPEC disconnect.
            // Rebind the original endpoint and discard the old peer's queue.
            close_file(sock.fd);
            sock.fd = native_socket(0, sock.bound[0], 2, addr);
            let rc = if sock.fd < 0 { sock.fd } else { native_socket(1, sock.fd, 0, sock.bound) };
            if rc < 0 {
                close_file(sock.fd);
                sock.fd = -1;
                sock.phase = S_CLOSED;
                sock.generation += 1;
                return net_fail(ctx, inst, out, ty, net_errno(rc));
            }
            sock.phase = S_BOUND;
            let _ = native_socket(if sock.family == 0 { 10 } else { 11 }, sock.fd, sock.settings[4] as i64, addr);
            sock.peer = addr;
        }
        sock.generation += 1;
    }
    for i in 2 {
        let input = i == 0;
        var stream = wcomp::ComponentVal {};
        let kind = if sock.udp { if input { ctx.net.receive } else { ctx.net.send } }
                   else if input { ctx.input } else { ctx.output };
        var serial: u64 = 0;
        if sock.udp { ctx.next_net += 1; serial = ctx.next_net; }
        else if input { ctx.next_input += 1; serial = ctx.next_input; }
        else { ctx.next_output += 1; serial = ctx.next_output; }
        let et = field_type(inst, tuple, count-2+i);
        let e = p2_handle(inst, stream, kind, et, serial);
        if e.kind != wcomp::ComponentErrorKind.None { return e; }
        let ref = SocketRef { key: target, generation: sock.generation, events: if input { 1 } else { 4 }, .. };
        if sock.udp { let _ = ctx.datagram_streams.insert(serial, ref); }
        else if input { let _ = ctx.socket_inputs.insert(serial, ref); }
        else {
            let _ = ctx.socket_outputs.insert(serial, ref);
            let _ = ctx.outputs.insert(serial, Output { stream: 0, .. });
        }
        if !accept { sock.refs += 1; }
        inst.children.push(stream);
    }
    let value = wcomp::ComponentVal { ty: tuple, length: count, first: start, .. };
    return net_ok(inst, out, ty, value);
}

fn datagram_call(ctx: Preview2&, inst: wcomp::ComponentInstance&, id: u32,
    args: const wcomp::ComponentVal[:], ty: i64, out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let kind = if id == UDP_RECV || id == UDP_IN_SUBSCRIBE { ctx.net.receive } else { ctx.net.send };
    let key, e = wcomp::get_payload(inst.resources, kind, args[0].bits as u32, kind);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    var r = SocketRef {};
    {
        let entry = ctx.datagram_streams.get(key);
        if entry {
            r = entry;
            if id == UDP_SEND {
                if (args[1].length as u64) > r.permit {
                    var msg: u8[..128] = "";
                    format(msg, "outgoing-datagram-stream.send count ", args[1].length, " exceeds check-send permit ", r.permit);
                    return wcomp::canon_error(msg);
                }
                entry.permit = 0;
            }
        } else { return wcomp::resource_error("unknown datagram stream"); }
    }
    if id == UDP_IN_SUBSCRIBE || id == UDP_OUT_SUBSCRIBE { return net_pollable(ctx, inst, out, r); }
    var sock = Socket {};
    {
        let owner = ctx.sockets.get(r.key);
        if owner { sock = owner; } else { return wcomp::resource_error("unknown datagram socket"); }
    }
    if r.generation != sock.generation { return net_fail(ctx, inst, out, ty, 9); }
    var value = wcomp::ComponentVal { ty: field_type(inst, ty, 0), .. };
    var addr: u8[28] = [0; 28];
    if id == UDP_CHECK {
        r.permit = 64;
        let _ = ctx.datagram_streams.insert(key, r);
        value.bits = r.permit;
    } else if id == UDP_SEND {
        let list = args[1];
        for i in list.length {
            let item = inst.children[list.first+i];
            let data = inst.children[item.first];
            let opt = inst.children[item.first+1];
            if data.length > 65507 { return net_fail(ctx, inst, out, ty, 17); }
            let connected = sock.phase == S_CONNECTED;
            if opt.bits == 0 {
                if !connected { return net_fail(ctx, inst, out, ty, 3); }
                addr = sock.peer;
            } else {
                let remote = inst.children[opt.first];
                socket_addr(inst, remote, addr);
                if remote.bits != sock.family || (addr[2] == 0 && addr[3] == 0) || (connected && addr[..] != sock.peer[..]) {
                    return net_fail(ctx, inst, out, ty, 3);
                }
            }
            if !net_allowed(ctx, addr) { return net_fail(ctx, inst, out, ty, 1); }
            let rc = native_send(sock.fd, wcomp::byte_contents(inst, data), addr[..if connected { 0 } else { 28 }]);
            if rc < 0 {
                if rc == -11 || value.bits > 0 { break; }
                return net_fail(ctx, inst, out, ty, net_errno(rc));
            }
            value.bits += 1;
        }
    } else {
        let n: i64 = if args[1].bits > 64 { 64 } else { args[1].bits as i64 };
        let record = field_type(inst, value.ty, 0);
        value.first = inst.children.len;
        inst.children.resize(value.first+n, wcomp::ComponentVal {});
        for i in n {
            let start = inst.bytes.len;
            inst.bytes.resize(start+65507, 0);
            let rc = native_recv(sock.fd, inst.bytes[start..], addr);
            inst.bytes.resize(if rc > 0 { start+rc } else { start }, 0);
            if rc < 0 {
                if rc == -11 || i > 0 { break; }
                return net_fail(ctx, inst, out, ty, net_errno(rc));
            }
            let remote = net_address(inst, ctx.net.addr, addr, true);
            inst.children[value.first+i] = wcomp::ComponentVal { ty: record, length: 2, first: inst.children.len, .. };
            inst.children.push(wcomp::ComponentVal { ty: ctx.bytes_ty, bits: start as u64, length: rc, .. });
            inst.children.push(remote);
            value.length += 1;
        }
    }
    return net_ok(inst, out, ty, value);
}

fn numeric_ipv4(text: const u8[:], out: u8[:]) -> bool {
    var start: i64 = 0;
    var n: i64 = 0;
    var value: i64 = 0;
    for i in text.len+1 {
        if i == text.len || text[i] == '.' {
            if n == 4 || i == start || (i-start > 1 && text[start] == '0') { return false; }
            out[n] = value as u8;
            n += 1;
            start = i+1;
            value = 0;
        } else {
            if text[i] < '0' || text[i] > '9' { return false; }
            value = 10*value+(text[i] as i64)-48;
            if value > 255 { return false; }
        }
    }
    return n == 4;
}

fn numeric_ipv6(text: const u8[:], out: u8[:]) -> bool {
    var i: i64 = 0;
    var n: i64 = 0;
    var gap: i64 = -1;
    if text.len >= 2 && text[0] == ':' && text[1] == ':' { i = 2; gap = 0; }
    while i < text.len {
        let start = i;
        if n >= 16 { return false; }
        var v: i64 = 0;
        while i < text.len && text[i] != ':' {
            if text[i] == '.' {
                if n > 12 || !numeric_ipv4(text[start..], out[n..]) { return false; }
                n += 4;
                i = text.len;
                break;
            }
            let d = parse_digit(text[i], 16);
            if d < 0 || i-start >= 4 { return false; }
            v = v*16+d;
            i += 1;
        }
        if i == start { return false; }
        if i == text.len && contains_dot(text[start..]) { break; }
        out[n] = (v >> 8) as u8;
        out[n+1] = v as! u8;
        n += 2;
        if i == text.len { break; }
        i += 1;
        if i == text.len { return false; }
        if text[i] == ':' {
            if gap >= 0 { return false; }
            gap = n;
            i += 1;
        }
    }
    if gap < 0 { return n == 16; }
    if n >= 16 { return false; }
    for j in n-gap { out[15-j] = out[n-1-j]; }
    for j in 16-n { out[gap+j] = 0; }
    return true;
}

fn contains_dot(text: const u8[:]) -> bool {
    for c in text { if c == '.' { return true; } }
    return false;
}

fn resolve_call(ctx: Preview2&, inst: wcomp::ComponentInstance&, id: u32,
    args: const wcomp::ComponentVal[:], ty: i64, out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let kind = if id == NET_RESOLVE { ctx.net.network } else { ctx.net.resolver };
    let key, e = wcomp::get_payload(inst.resources, kind, args[0].bits as u32, kind);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    if id == NET_SUBSCRIBE { return p2_handle(inst, out, ctx.pollable, ctx.own_poll, 0); }
    var value = wcomp::ComponentVal { ty: field_type(inst, ty, 0), .. };
    if id == NET_RESOLVE {
        let name = wcomp::byte_contents(inst, args[1]);
        var r = Resolver {};
        let failure = resolve_literal(ctx, name, r);
        if failure != 0 { return net_fail(ctx, inst, out, ty, failure); }
        ctx.next_net += 1;
        let err = p2_handle(inst, value, ctx.net.resolver, value.ty, ctx.next_net);
        if err.kind != wcomp::ComponentErrorKind.None { return err; }
        let _ = ctx.resolvers.insert(ctx.next_net, r);
    } else {
        let r = ctx.resolvers.get(key);
        if r {
            if r.error != 0 { return net_fail(ctx, inst, out, ty, r.error); }
            if r.first[0] != 0 {
                let ip = net_address(inst, ctx.net.ip, r.first, false);
                r.first = r.second;
                r.second[0] = 0;
                value = wcomp::variant_value(inst, value.ty, 1, ip);
            }
        } else { return wcomp::resource_error("unknown resolver"); }
    }
    return net_ok(inst, out, ty, value);
}

fn resolve_literal(ctx: const Preview2&, name: const u8[:], r: Resolver&) -> u64 {
    if name.len == 0 || name.len > 255 { return 3; }
    var host: u8[..255] = "";
    for b in name {
        if b <= 32 || b == '/' || b == 92 { return 3; }
        host.push(if b >= 'A' && b <= 'Z' { b+32 } else { b });
    }
    if host == "localhost" {
        r.first[0] = 10;
        r.first[23] = 1;
        r.second[0] = 2;
        r.second[4] = 127;
        r.second[7] = 1;
    } else {
        let brackets = host.len > 1 && host[0] == '[' && host[host.len-1] == ']';
        let literal = host[(if brackets { 1 } else { 0 })..(if brackets { host.len-1 } else { host.len })];
        if numeric_ipv4(literal, r.first[4..8]) { r.first[0] = 2; }
        else if numeric_ipv6(literal, r.first[8..24]) { r.first[0] = 10; }
        else { r.error = 18; }
    }
    if !net_allowed(ctx, r.first) { return 1; }
    return 0;
}

// Map Preview 2's socket enum to Preview 3's variant, which merges
// quota errors with out-of-memory and adds connection-broken.
fn socket_error_index(code: u64) -> u64 {
    let cases: u64[18] = [14,0,1,2,3,4,5,5,4,5,3,6,7,8,9,11,12,13];
    return if code < 18 { cases[code] } else if code == 18 { 10 } else { 14 };
}
