namespace wwasi;

import std;
import os;
import dictionary;
import http2.client;
import http2.headers;
import http2.hpack;
import wasi.h2_client;
import wasi.context;
import wasi.tls;
import wasi.http_fields;
import wasi.http_wire;
import wasi.filesystem;
import wasi.https_pool;

fn https_find(ctx: Preview2&, authority: const u8[:]) -> i64 {
    for i in ctx.https.len {
        let o = &ctx.https[i];
        if o.fd < 0 || o.draining || o.failure != 0 || !http_eq(authority,o.authority) { continue; }
        if clock_ns()-o.last_use < 30000000000 || https_busy(ctx,i) { return i; }
    }
    return -1;
}

fn https_attach(ctx: Preview2&, x: HttpExchange&, authority: const u8[:]) -> i64 {
    var slot = https_find(ctx,authority);
    if slot >= 0 {
        tls_close(x.tls,true);
        close_file(x.fd);
        x.fd = ctx.https[slot].fd;
    } else {
        for i in ctx.https.len {
            if https_busy(ctx,i) { continue; }
            if ctx.https[i].fd < 0 { slot = i; break; }
            if slot < 0 || ctx.https[i].last_use < ctx.https[slot].last_use { slot = i; }
        }
        if (slot < 0 || ctx.https[slot].fd >= 0) && ctx.https.len < 64 {
            slot = ctx.https.len;
            ctx.https.push(HttpsOrigin {});
        }
        if slot < 0 { return 11; }
        https_shutdown(ctx,slot);
        ctx.https[slot].fd = x.fd;
        ctx.https[slot].tls = x.tls;
        ctx.https[slot].authority.append(authority);
        x.tls = TlsStream {};
    }
    ctx.https[slot].users += 1;
    x.h2_slot = slot;
    x.phase = 5;
    return -1;
}

fn https_drive(ctx: Preview2&, m: HttpMessage&, key: u64) -> i64 {
    let slot = m.exchange.h2_slot;
    var decoder = wh2::Hpack {};
    var encoder = wh2::Hpack {};
    var fields = wh2::Headers {};
    var assembler = wh2::Assembler {};
    var limits = wh2::FrameLimits {};
    var c = wh2::Client { encoder: encoder, decoder: decoder, fields: fields, assembler: assembler, limits: limits, .. };
    var io = H2ClientSocket { client: c, fd: ctx.https[slot].fd, .. };
    https_load(ctx,slot,io);
    let status = https_progress(ctx,m,key,io);
    https_store(ctx,slot,io);
    return status;
}

fn https_submit(ctx: Preview2&, m: HttpMessage&, key: u64, io: H2ClientSocket&, req: const HttpMessage&) -> i64 {
    if io.client.draining || io.closed { return 7; }
    if io.client.streams.len >= io.client.peer_streams || io.client.wire.len > 131072 {
        return if clock_ns() >= m.exchange.deadline { 10 } else { -1 };
    }
    var h = wh2::Headers {};
    let method = http_bytes(ctx,req.method);
    wh2::add_field(h,":method",if method.len > 0 { method } else { "GET" });
    wh2::add_field(h,":scheme","https");
    wh2::add_field(h,":authority",io.authority);
    wh2::add_field(h,":path",if req.path.len > 0 { http_bytes(ctx,req.path) } else { "/" });
    var length = false;
    let req_hdrs = http_bytes(ctx,req.headers);
    var hp: i64 = 0;
    while hp < req_hdrs.len {
        let ne, ve = header_bounds(req_hdrs, hp);
        let k = req_hdrs[hp..ne];
        let v = req_hdrs[ne+1..ve];
        hp = ve + 1;
        if k == "content-length" { length = true; }
        else if k != "host" && k != "connection" && k != "transfer-encoding" && k != "keep-alive" &&
                k != "proxy-connection" && k != "upgrade" { wh2::add_field(h,k,v); }
    }
    if length || req.body.len != 0 {
        var count: u8[>..] = [];
        format(count,req.body.len);
        wh2::add_field(h,"content-length",count);
    }
    let done = req.body.len == 0 && req.trailers.len == 0;
    if done { m.exchange.deadline = http_deadline(ctx,m,1); }
    let id = wh2::client_open(io.client,h,done,m.exchange.deadline);
    if id == 0 { return 35; }
    io.replies.push(H2Exchange { key: key, id: id });
    m.exchange.h2_id = id;
    return -1;
}

fn https_send_body(ctx: Preview2&, m: HttpMessage&, io: H2ClientSocket&, req: const HttpMessage&) -> i64 {
    let id = m.exchange.h2_id;
    let i = wh2::client_index(io.client,id);
    if i < 0 || io.client.streams[i].sent || io.client.streams[i].received { return -1; }
    let data = http_bytes(ctx,req.body);
    if m.exchange.sent < data.len {
        let n = wh2::client_send(io.client,id,data[m.exchange.sent..],req.trailers.len == 0);
        if n < 0 { return 35; }
        m.exchange.sent += n;
        if m.exchange.sent < data.len { return -1; }
    }
    if req.trailers.len > 0 {
        if io.client.wire.len > 131072 { return -1; }
        var trailers = wh2::Headers {};
        let req_tr = http_bytes(ctx,req.trailers);
        var tp: i64 = 0;
        while tp < req_tr.len {
            let ne, ve = header_bounds(req_tr, tp);
            wh2::add_field(trailers, req_tr[tp..ne], req_tr[ne+1..ve]);
            tp = ve + 1;
        }
        if !wh2::client_trailers(io.client,id,trailers) { return 35; }
    }
    m.exchange.deadline = http_deadline(ctx,m,1);
    io.client.streams[i].deadline = m.exchange.deadline;
    return -1;
}

fn https_event(ctx: Preview2&, m: HttpMessage&, io: H2ClientSocket&, e: wh2::ClientEvent) -> i64 {
    if e.kind == wh2::ClientEventKind.Reset {
        if io.tls.alert >= 0 { m.exchange.tls.alert = io.tls.alert; return 14; }
        return 7;
    }
    if e.kind == wh2::ClientEventKind.Timeout { return 9; }
    if e.kind == wh2::ClientEventKind.Data {
        let data = io.input[e.start..e.end];
        if data.len > ctx.max_http_body_bytes-m.body.len { return 28; }
        http_put(ctx,m.body,data,true);
        if !e.finish && data.len > 0 { let _ = wh2::client_release(io.client,e.id,data.len); }
    } else {
        let trailers = e.kind == wh2::ClientEventKind.Trailers;
        if !trailers && e.status < 200 { return -1; }
        var buf: u8[>..] = [];
        var count: i64 = 0;
        for i in io.client.fields.fields.len {
            let k,v = wh2::field_at(io.client.fields,i);
            if k == ":status" { continue; }
            if count >= ctx.max_http_headers || buf.len+2*count+k.len+v.len+4 > ctx.max_http_header_bytes {
                return if trailers { 29 } else { 26 };
            }
            if !http_token(k) || !http_value(v) || (trailers && !http_trailer(k)) { return 35; }
            buf.append(k); buf.push(0); buf.append(v); buf.push(0);
            count += 1;
        }
        if trailers { http_put(ctx,m.trailers,buf); }
        else { m.status = e.status; http_put(ctx,m.headers,buf); }
    }
    m.exchange.received = true;
    if e.finish { m.exchange.h2_done = true; }
    else {
        let i = wh2::client_index(io.client,e.id);
        if i >= 0 {
            m.exchange.deadline = http_deadline(ctx,m,2);
            io.client.streams[i].deadline = m.exchange.deadline;
        }
    }
    return -1;
}

// Polling one future can finish a different stream. Dispatch by ID and
// leave each reply in its own bounded message until its owner consumes it.
fn https_progress(ctx: Preview2&, m: HttpMessage&, key: u64, io: H2ClientSocket&) -> i64 {
    let req = ctx.messages.get(m.exchange.request);
    if !req { return 35; }
    io.last_use = clock_ns();
    for _i in 64 {
        if m.error >= 0 { return m.error; }
        if m.exchange.h2_done { return -2; }
        if m.exchange.h2_id == 0 {
            let code = https_submit(ctx,m,key,io,req);
            if code >= 0 { return code; }
        }
        if m.exchange.h2_id != 0 {
            let status = https_send_body(ctx,m,io,req);
            if status >= 0 { return status; }
        }
        var e = wh2::ClientEvent {};
        let rc = h2_client_poll(io,clock_ns(),e);
        if rc < 0 { return 7; }
        if rc == 0 { break; }
        if e.id == 0 || e.kind == wh2::ClientEventKind.Writable || e.kind == wh2::ClientEventKind.Drain { continue; }
        for item in io.replies {
            if item.id != e.id { continue; }
            let reply = ctx.messages.get(item.key);
            if reply && !reply.exchange.h2_done && reply.error < 0 {
                let code = https_event(ctx,reply,io,e);
                if code >= 0 { http_failure(ctx,reply,code); }
            }
            break;
        }
    }
    m.exchange.tls.interest = h2_client_interest(io);
    return -1;
}
