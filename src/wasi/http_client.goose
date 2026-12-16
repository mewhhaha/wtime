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
import wasi.resolver;
import wasi.http_types;
import wasi.http_fields;
import wasi.http_wire;
import wasi.http_upload;

fn allow_http_host(ctx: Preview2&, host: const u8[:], port: i64 = 0) -> bool {
    if host.len == 0 || host.len > 512 || port < 0 || port > 65535 { return false; }
    var grant = HttpGrant { port: port, .. };
    if host[0] == '[' && host.len >= 2 && host[host.len-1] == ']' { grant.host.append(host[1..host.len-1]); }
    else { grant.host.append(host); }
    ctx.http_grants.push(grant);
    return true;
}

fn http_granted(ctx: const Preview2&, host: const u8[:], port: i64) -> bool {
    var granted = false;
    for grant in ctx.http_grants {
        if (grant.port == 0 || grant.port == port) && http_eq(host,grant.host) { granted = true; break; }
    }
    return granted;
}

fn http_destination(ctx: Preview2&, req: HttpMessage&, msg: HttpMessage&, defer_dns: bool = false) -> i64 {
    let raw = http_bytes(ctx,req.authority);
    if raw.len == 0 { return 35; }
    let scheme = http_bytes(ctx,req.scheme);
    if http_eq(scheme,"https") { return 12; }
    if scheme.len > 0 && !http_eq(scheme,"http") { return 35; }
    let host, port = http_authority(raw);
    if port < 0 { return 35; }
    var answers = Resolver {};
    if http_eq(host,"localhost") {
        loopback_addresses(answers);
    } else {
        var ip = ResolvedAddress {};
        if parse_ip(host,ip) { answers.answers.push(ip); }
    }
    let granted = http_granted(ctx,host,port);
    if answers.answers.len == 0 {
        if !granted && !ctx.allow_net { return 15; }
        let deadline = http_deadline(ctx,msg,0);
        if defer_dns {
            if !local_host(host,answers) {
                msg.exchange.dns_token = dns_begin(ctx,host,deadline);
                msg.exchange.dns_deadline = deadline;
                return if msg.exchange.dns_token == 0 { 2 } else { -1 };
            }
        } else { lookup_host(host,answers,deadline); }
        let remaining = deadline-clock_ns();
        if remaining <= 0 { return 8; }
        if answers.answers.len == 0 { return 2; }
        // DNS and all connection attempts share the request's budget.
        msg.configured[0] = true;
        msg.timeouts[0] = remaining as u64;
    }
    return http_addresses(ctx,msg,answers,port,granted);
}

// A parked send retains its original connect deadline through lookup.
// Resolve the message again on each turn, never retain a guest slice.
fn http_resolve(ctx: Preview2&, key: u64) -> i64 {
    let msg = ctx.messages.get(key);
    if !msg { return 35; }
    if msg.exchange.dns_token == 0 { return -1; }
    var answers = Resolver {};
    if !dns_poll(ctx,msg.exchange.dns_token,answers) { return -2; }
    msg.exchange.dns_token = 0;
    let left = msg.exchange.dns_deadline-clock_ns();
    if left <= 0 { return 8; }
    if answers.answers.len == 0 { return 2; }
    let req = ctx.messages.get(msg.exchange.request);
    if !req { return 35; }
    let host,port = http_authority(http_bytes(ctx,req.authority));
    let granted = http_granted(ctx,host,port);
    if !granted && !ctx.allow_net { return 15; }
    msg.configured[0] = true;
    msg.timeouts[0] = left as u64;
    msg.exchange.deadline = http_deadline(ctx,msg,3);
    return http_addresses(ctx,msg,answers,port,granted);
}

fn http_addresses(ctx: Preview2&, msg: HttpMessage&, answers: const Resolver&, port: i64, granted: bool) -> i64 {
    // Keep extra addresses in the request arena, in reverse order so
    // removing an attempted address only shortens the buffer.
    var selected = false;
    for i in answers.answers.len {
        var addr = answers.answers[answers.answers.len-1-i].addr;
        if !granted && !net_allowed(ctx,addr) { continue; }
        if selected { http_put(ctx,msg.exchange.alternatives,msg.exchange.addr,true); }
        addr[2] = (port >> 8) as u8;
        addr[3] = port as! u8;
        msg.exchange.addr = addr;
        selected = true;
    }
    if !selected { return 15; }
    return -1;
}

// Request options may shorten the configured host deadlines. For writes
// use the between-bytes option first, then the first-byte option.
fn http_deadline(ctx: const Preview2&, m: const HttpMessage&, index: i64) -> i64 {
    let now = clock_ns();
    var timeout = if index == 0 { ctx.connect_timeout_ns } else { ctx.io_timeout_ns };
    let slot = if index == 3 { if m.configured[2] { 2 } else { 1 } } else { index };
    if m.configured[slot] && m.timeouts[slot] < timeout { timeout = m.timeouts[slot]; }
    if timeout > (9223372036854775807-now) as u64 { return 9223372036854775807; }
    return now+(timeout as i64);
}

fn http_io_error(rc: i64) -> i64 {
    if rc == -111 { return 6; }
    if rc == -110 { return 9; }
    if rc == -104 || rc == -103 || rc == -32 { return 7; }
    return 38;
}

// Keep entries in insertion order. Unlike socket addresses, origins
// distinguish different host names that resolve to the same IP address.
fn idle_remove(ctx: Preview2&, i: i64) -> i64 {
    let fd = ctx.http_idle[i].fd;
    for j in i+1..ctx.http_idle.len { ctx.http_idle[j-1] = ctx.http_idle[j]; }
    let _ = ctx.http_idle.pop();
    return fd;
}

fn idle_expire(ctx: Preview2&, now: i64) {
    while ctx.http_idle.len != 0 && now-ctx.http_idle[0].since >= 30000000000 {
        close_file(idle_remove(ctx,0));
    }
}

fn idle_take(ctx: Preview2&, authority: const u8[:]) -> i64 {
    let host, port = http_authority(authority);
    idle_expire(ctx,clock_ns());
    var i = ctx.http_idle.len;
    while i > 0 {
        i -= 1;
        if port != ctx.http_idle[i].port || !http_eq(host,ctx.http_idle[i].host) { continue; }
        let fd = idle_remove(ctx,i);
        // Readability on an idle HTTP socket indicates EOF or extra bytes.
        if wait_socket(fd,1,0) == 0 { return fd; }
        close_file(fd);
    }
    return -1;
}

fn idle_put(ctx: Preview2&, fd: i64, authority: const u8[:]) {
    if wait_socket(fd,1,0) != 0 { close_file(fd); return; }
    let host, port = http_authority(authority);
    let now = clock_ns();
    idle_expire(ctx,now);
    if ctx.http_idle.len >= 64 { close_file(idle_remove(ctx,0)); }
    var first: i64 = -1;
    var n: i64 = 0;
    for i in ctx.http_idle.len {
        if port == ctx.http_idle[i].port && http_eq(host,ctx.http_idle[i].host) {
            if n == 0 { first = i; }
            n += 1;
        }
    }
    if n >= 8 { close_file(idle_remove(ctx,first)); }
    var idle = IdleHttp { port: port, fd: fd, since: now, .. };
    idle.host.append(host);
    ctx.http_idle.push(idle);
}

// A failed connect is still safe to retry for any method. Once a write
// starts only the separate stale pooled connection policy may retry.
fn http_start_connection(ctx: const Preview2&, m: HttpMessage&, failure: i64 = 0) -> i64 {
    var rc = failure;
    if rc == 0 { m.exchange.deadline = http_deadline(ctx,m,0); }
    loop {
        if rc < 0 {
            close_file(m.exchange.fd);
            m.exchange.fd = -1;
            let n = m.exchange.alternatives.len;
            if n == 0 { return http_io_error(rc); }
            m.exchange.addr[..].move_from(http_bytes(ctx,m.exchange.alternatives)[n-28..]);
            m.exchange.alternatives.len -= 28;
        }
        if clock_ns() >= m.exchange.deadline { return 8; }
        m.exchange.fd = native_socket(0,m.exchange.addr[0],1,m.exchange.addr);
        if m.exchange.fd < 0 { rc = m.exchange.fd; continue; }
        rc = native_socket(2,m.exchange.fd,0,m.exchange.addr);
        if rc == 0 || rc == -115 {
            m.exchange.phase = 1;
            return -1;
        }
    }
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
            if !m.exchange.connect { m.exchange.fd = idle_take(ctx,http_bytes(ctx,req.authority)); }
        } else { return 35; }
        if m.exchange.fd >= 0 {
            m.exchange.reused = true;
            m.exchange.phase = 2;
            m.exchange.deadline = http_deadline(ctx,m,3);
        } else {
            let code = http_start_connection(ctx,m);
            if code >= 0 { return code; }
        }
    }
    let fd = m.exchange.fd;
    if m.exchange.phase == 1 {
        let ready = wait_socket(fd,4,0);
        if ready == 0 || ready == -4 { return if clock_ns() >= m.exchange.deadline { 8 } else { -1 }; }
        let err = native_socket(8,fd,0,m.exchange.addr);
        if err < 0 { return http_start_connection(ctx,m,err); }
        m.exchange.phase = 2;
        m.exchange.deadline = http_deadline(ctx,m,3);
    }
    if m.exchange.phase == 2 {
        let bytes = http_bytes(ctx,m.exchange.wire);
        while m.exchange.sent < bytes.len {
            let rc = native_send(fd,bytes[m.exchange.sent..],"");
            if rc == -4 { continue; }
            if rc == -11 { return if clock_ns() >= m.exchange.deadline { 10 } else { -1 }; }
            if rc <= 0 { return http_io_error(rc); }
            m.exchange.sent += rc;
        }
        m.exchange.phase = 3;
        m.exchange.deadline = http_deadline(ctx,m,1);
    }
    var empty: u8[0] = [];
    var buf: u8[8192] = [0;8192];
    for _i in 16 {
        let rc = native_recv(fd,buf,empty);
        if rc == -4 { continue; }
        if rc == -11 { return if clock_ns() >= m.exchange.deadline { 9 } else { -1 }; }
        if rc < 0 { return http_io_error(rc); }
        if rc == 0 { return if m.exchange.framing == HTTP_UNTIL_EOF { -2 } else { 25 }; }
        m.exchange.deadline = http_deadline(ctx,m,2);
        m.exchange.received = true;
        var used: i64 = 0;
        let action = http_feed(ctx,m,buf[..rc],used);
        if used != rc { m.exchange.persistent = false; }
        if action != -1 { return action; }
    }
    return -1;
}

fn http_progress(ctx: Preview2&, key: u64) -> bool {
    var request: u64 = 0;
    let m = ctx.messages.get(key);
    if m {
        if m.exchange.streaming { return http_upload(ctx,m,false); }
        if !m.exchange.active { return true; }
        var rc = http_step(ctx,m);
        // Retry exactly once after a failed pooled write or a disconnect
        // before any response byte, and only for idempotent methods.
        if (rc == 7 || rc == 25) && m.exchange.reused && m.exchange.retryable && !m.exchange.received {
            close_file(m.exchange.fd);
            m.exchange.reused = false;
            m.exchange.sent = 0;
            rc = http_start_connection(ctx,m);
        }
        if rc == -1 { return false; }
        if rc >= 0 { http_failure(ctx,m,rc); }
        request = m.exchange.request;
        let req = ctx.messages.get(request);
        if rc == -2 && m.exchange.persistent && m.exchange.framing != HTTP_UNTIL_EOF &&
            http_persistent(http_bytes(ctx,m.headers),m.exchange.http10) && req {
            idle_put(ctx,m.exchange.fd,http_bytes(ctx,req.authority));
        } else { close_file(m.exchange.fd); }
        ctx.inflight_http -= 1;
        free_http_block(ctx, m.exchange.line);
        free_http_block(ctx, m.exchange.wire);
        free_http_block(ctx, m.exchange.alternatives);
        m.exchange = HttpExchange {};
    }
    unref_message(ctx,request);
    return true;
}

fn http_interest(ctx: Preview2&, key: u64, fds: u8[>..]&) {
    if key == ctx.transport.key {
        binary::write_u32le(fds,ctx.transport.fd as u32);
        binary::write_u32le(fds,4);
        return;
    }
    let m = ctx.messages.get(key);
    if m {
        if m.exchange.streaming {
            binary::write_u32le(fds,ctx.transport.fd as u32);
            binary::write_u32le(fds,1);
        } else if m.exchange.fd >= 0 {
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
    let future, code = start_http_exchange(ctx, key, msg);
    if code >= 0 { unref_message(ctx,key); return code, wcomp::ComponentError {}; }
    var val = wcomp::ComponentVal {};
    let e = http_own(ctx,inst,val,HR_FUTURE,future);
    if e.kind != wcomp::ComponentErrorKind.None { return -1,e; }
    let _ = http_progress(ctx,future);
    out = wcomp::variant_value(inst,out.ty,0,val);
    return -1,wcomp::ComponentError {};
}

fn start_http_exchange(ctx: Preview2&, key: u64, msg: HttpMessage&, defer_dns: bool = false) -> u64, i64 {
    var code: i64 = 35;
    let req = ctx.messages.get(key);
    if req { code = http_destination(ctx,req,msg,defer_dns); }
    if code < 0 && ctx.inflight_http >= ctx.max_inflight_http_requests {
        dns_cancel(ctx,msg.exchange.dns_token);
        free_http_block(ctx,msg.exchange.alternatives);
        code = 11;
    }
    if code >= 0 { return 0, code; }
    msg.exchange.request = key;
    msg.exchange.active = true;
    msg.exchange.deadline = http_deadline(ctx,msg,3);
    ctx.inflight_http += 1;
    let future = new_message(ctx,msg);
    return future, -1;
}
