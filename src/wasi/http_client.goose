namespace wwasi;

import std;
import os;
import binary;
import dictionary;
import component.linker;
import component.indirect;
import component.resource;
import component.error;
import wasi.context;
import wasi.filesystem;
import wasi.native;
import wasi.socket_io;
import wasi.sockets;
import wasi.http_types;
import wasi.http_fields;
import wasi.http_wire;

fn allow_http_host(ctx: Preview2&, host: const u8[:], port: i64 = 0) -> bool {
    if host.len == 0 || host.len > 512 || port < 0 || port > 65535 { return false; }
    var grant = HttpGrant { port: port, .. };
    if host[0] == '[' && host.len >= 2 && host[host.len-1] == ']' { grant.host.append(host[1..host.len-1]); }
    else { grant.host.append(host); }
    ctx.http_grants.push(grant);
    return true;
}

fn http_destination(ctx: Preview2&, req: HttpMessage&, addr: u8[28]&) -> i64 {
    let raw = http_bytes(ctx,req.authority);
    if raw.len == 0 { return 35; }
    let scheme = http_bytes(ctx,req.scheme);
    if http_eq(scheme,"https") { return 12; }
    if scheme.len > 0 && !http_eq(scheme,"http") { return 35; }
    let host, port = http_authority(raw);
    if port < 0 { return 35; }
    addr[2] = (port >> 8) as u8;
    addr[3] = port as! u8;
    if http_eq(host,"localhost") { addr[0] = 2; addr[4] = 127; addr[7] = 1; }
    else if numeric_ipv4(host,addr[4..8]) { addr[0] = 2; }
    else if numeric_ipv6(host,addr[8..24]) { addr[0] = 10; }
    var allowed = net_allowed(ctx,addr);
    for grant in ctx.http_grants {
        if (grant.port == 0 || grant.port == port) && http_eq(host,grant.host) { allowed = true; break; }
    }
    if !allowed { return 15; }
    if addr[0] == 0 { return 2; }
    return -1;
}

fn http_deadline(m: HttpMessage&, index: i64) -> i64 {
    let now = clock_ns();
    if !m.configured[index] { return now + (if index == 0 { 10000000000 } else { 30000000000 }); }
    if m.timeouts[index] > (9223372036854775807-now) as u64 { return 9223372036854775807; }
    return now+(m.timeouts[index] as i64);
}

fn http_io_error(rc: i64) -> i64 {
    if rc == -111 { return 6; }
    if rc == -110 { return 9; }
    if rc == -104 || rc == -103 || rc == -32 { return 7; }
    return 38;
}

// Progress is cooperative. A future can be driven by get, ready, block,
// or a poll that also contains timers and unrelated socket streams.
fn http_step(ctx: Preview2&, m: HttpMessage&) -> i64 {
    if m.exchange.phase == 0 {
        let req = ctx.messages.get(m.exchange.request);
        if req {
            if req.error >= 0 { return req.error; }
            if req.body_taken && !req.finished {
                return if clock_ns() >= m.exchange.deadline { 10 } else { -1 };
            }
            let err = http_serialize(ctx,req,m.exchange);
            if err >= 0 { return err; }
        } else { return 35; }
        m.exchange.fd = native_socket(0,m.exchange.addr[0],1,m.exchange.addr);
        if m.exchange.fd < 0 { return http_io_error(m.exchange.fd); }
        m.exchange.deadline = http_deadline(m,0);
        let rc = native_socket(2,m.exchange.fd,0,m.exchange.addr);
        if rc < 0 && rc != -115 { return http_io_error(rc); }
        m.exchange.phase = 1;
    }
    let fd = m.exchange.fd;
    if m.exchange.phase == 1 {
        let ready = wait_socket(fd,4,0);
        if ready == 0 || ready == -4 { return if clock_ns() >= m.exchange.deadline { 8 } else { -1 }; }
        let err = native_socket(8,fd,0,m.exchange.addr);
        if err < 0 { return http_io_error(err); }
        m.exchange.phase = 2;
        m.exchange.deadline = http_deadline(m,2);
    }
    if m.exchange.phase == 2 {
        let bytes = http_bytes(ctx,m.exchange.wire);
        while m.exchange.sent < bytes.len {
            let rc = native_send(fd,bytes[m.exchange.sent..],"");
            if rc == -4 { continue; }
            if rc == -11 { return if clock_ns() >= m.exchange.deadline { 10 } else { -1 }; }
            if rc <= 0 { return http_io_error(rc); }
            m.exchange.sent += rc;
            m.exchange.deadline = http_deadline(m,2);
        }
        m.exchange.phase = 3;
        m.exchange.deadline = http_deadline(m,1);
    }
    var empty: u8[0] = [];
    var buf: u8[8192] = [0;8192];
    for _i in 16 {
        let rc = native_recv(fd,buf,empty);
        if rc == -4 { continue; }
        if rc == -11 { return if clock_ns() >= m.exchange.deadline { 9 } else { -1 }; }
        if rc < 0 { return http_io_error(rc); }
        if rc == 0 { return if m.exchange.framing == HTTP_UNTIL_EOF { -2 } else { 25 }; }
        m.exchange.deadline = http_deadline(m,2);
        let action = http_feed(ctx,m,buf[..rc]);
        if action != -1 { return action; }
    }
    return -1;
}

fn http_progress(ctx: Preview2&, key: u64) -> bool {
    var request: u64 = 0;
    let m = ctx.messages.get(key);
    if m {
        if !m.exchange.active { return true; }
        let rc = http_step(ctx,m);
        if rc == -1 { return false; }
        if rc >= 0 { m.error = rc; }
        request = m.exchange.request;
        close_file(m.exchange.fd);
        ctx.inflight_http -= 1;
        if m.exchange.line.cap != 0 { ctx.http_free.push(m.exchange.line); }
        if m.exchange.wire.cap != 0 { ctx.http_free.push(m.exchange.wire); }
        m.exchange = HttpExchange {};
    }
    unref_message(ctx,request);
    return true;
}

fn http_interest(ctx: Preview2&, key: u64, fds: u8[>..]&) {
    let m = ctx.messages.get(key);
    if m {
        if m.exchange.fd >= 0 {
            binary::write_u32le(fds,m.exchange.fd as u32);
            binary::write_u32le(fds,if m.exchange.phase == 3 { 1 } else { 4 });
        }
    }
}

fn http_open(ctx: Preview2&, inst: wcomp::ComponentInstance&, key: u64, options: wcomp::ComponentVal,
    out: wcomp::ComponentVal&) -> i64, wcomp::ComponentError {
    var msg = HttpMessage {};
    if options.bits != 0 {
        let k, e = http_key(ctx,inst,inst.children[options.first],HR_OPTIONS,true);
        if e.kind != wcomp::ComponentErrorKind.None { unref_message(ctx,key); return -1,e; }
        let opts = ctx.messages.get(k);
        if opts { msg.configured = opts.configured; msg.timeouts = opts.timeouts; }
        unref_message(ctx,k);
    }
    var code: i64 = 35;
    let req = ctx.messages.get(key);
    if req { code = http_destination(ctx,req,msg.exchange.addr); }
    if code < 0 && ctx.inflight_http >= ctx.max_inflight_http_requests { code = 11; }
    if code >= 0 { unref_message(ctx,key); return code,wcomp::ComponentError {}; }
    msg.exchange.request = key;
    msg.exchange.active = true;
    msg.exchange.deadline = http_deadline(msg,2);
    ctx.inflight_http += 1;
    let future = new_message(ctx,msg);
    var val = wcomp::ComponentVal {};
    let e = http_own(ctx,inst,val,HR_FUTURE,future);
    if e.kind != wcomp::ComponentErrorKind.None { return -1,e; }
    let _ = http_progress(ctx,future);
    out = wcomp::variant_value(inst,out.ty,0,val);
    return -1,wcomp::ComponentError {};
}
