namespace wwasi;

import std;
import os;
import dictionary;
import runtime.store;
import component.linker;
import component.error;
import http2.client;
import http2.headers;
import http2.hpack;
import wasi.context;
import wasi.preview2;
import wasi.preview3;
import wasi.http_fields;
import wasi.http_types;
import wasi.http_wire;
import wasi.http_client;
import wasi.h2_client;
import wasi.p3_http;

// A host explicitly supplies an h2c prior-knowledge connection for one
// origin. The normal destination checks run in each caller's context.
// Keep the reply buffers in a separate arena so polling one Store can
// advance all streams without borrowing another Store or its guest memory.
struct P3Pending {
    store: u64,
    reply: u64,
    id: u32,
    between: u64,
    header_limit: i64,
    header_bytes: i64,
    body_limit: i64,
    response: HttpMessage = HttpMessage {},
}

root struct P3H2Connection {
    authority: u8[..512] = "",
    io: H2ClientSocket&,
    arena: Preview2&,
    pending: P3Pending[>..<] = [],
}

fn p3_h2_find(c: const P3H2Connection&, store: u64, reply: u64) -> i64 {
    for i in c.pending.len {
        let p = c.pending[i];
        if p.store == store && p.reply == reply { return i; }
    }
    return -1;
}

fn p3_h2_remove(c: P3H2Connection&, i: i64) {
    let id = c.pending[i].id;
    let _ = wh2::client_cancel(c.io.client,id);
    recycle_message(c.arena,c.pending[i].response);
    let last = c.pending.pop();
    if i < c.pending.len { c.pending[i] = last; }
}

// Call before dropping a Store with outstanding sends.
fn p3_h2_release(c: P3H2Connection&, s: const wrt::Store&) {
    var i = c.pending.len;
    while i > 0 {
        i -= 1;
        if c.pending[i].store == s.store_id { p3_h2_remove(c,i); }
    }
}

fn p3_h2_accept(c: P3H2Connection&, p: P3Pending, response: HttpMessage&, e: wh2::ClientEvent) -> i64 {
    if e.kind == wh2::ClientEventKind.Reset { return 7; }
    if e.kind == wh2::ClientEventKind.Timeout { return 9; }
    if e.kind == wh2::ClientEventKind.Data {
        let bytes = c.io.input[e.start..e.end];
        if bytes.len > p.body_limit-response.body.len { return 28; }
        http_put(c.arena,response.body,bytes,true);
        if !e.finish && bytes.len > 0 { let _ = wh2::client_release(c.io.client,p.id,bytes.len); }
    } else {
        let trailers = e.kind == wh2::ClientEventKind.Trailers;
        if !trailers && e.status < 200 { return -1; }
        var buf: u8[>..] = [];
        var count: i64 = 0;
        for i in c.io.client.fields.fields.len {
            let k,v = wh2::field_at(c.io.client.fields,i);
            if k == ":status" { continue; }
            if count >= p.header_limit || buf.len+2*count+k.len+v.len+4 > p.header_bytes {
                return if trailers { 29 } else { 26 };
            }
            if !http_token(k) || !http_value(v) || (trailers && !http_trailer(k)) { return 35; }
            buf.append(k); buf.push(0); buf.append(v); buf.push(0);
            count += 1;
        }
        if trailers { http_put(c.arena,response.trailers,buf); }
        else { response.status = e.status; http_put(c.arena,response.headers,buf); }
    }
    let i = wh2::client_index(c.io.client,p.id);
    if i >= 0 {
        let now = clock_ns();
        c.io.client.streams[i].deadline = if p.between > (9223372036854775807-now) as u64 {
            9223372036854775807
        } else { now+(p.between as i64) };
    }
    return -1;
}

// Ready to run independently from a guest. Bound each turn so a busy
// connection cannot postpone a timer or cancellation in the host loop.
fn p3_h2_poll(c: P3H2Connection&) -> i64 {
    for _ in 32 {
        var e = wh2::ClientEvent {};
        let rc = h2_client_poll(c.io,clock_ns(),e);
        if rc <= 0 { return rc; }
        if e.kind == wh2::ClientEventKind.None || e.kind == wh2::ClientEventKind.Drain ||
           e.kind == wh2::ClientEventKind.Pong || e.kind == wh2::ClientEventKind.Writable { continue; }
        for i in c.pending.len {
            if c.pending[i].id != e.id { continue; }
            let p = c.pending[i];
            let m = &c.pending[i].response;
            if !m.finished {
                let code = p3_h2_accept(c,p,m,e);
                if code >= 0 {
                    m.error = code;
                    let _ = wh2::client_cancel(c.io.client,e.id);
                }
                m.finished = code >= 0 || e.finish;
            }
            break;
        }
    }
    return 1;
}

fn p3_h2_submit(c: P3H2Connection&, ctx: Preview2&, store: u64, reply: u64,
                req: const HttpMessage&, msg: HttpMessage&) -> i64 {
    let scheme = http_bytes(ctx,req.scheme);
    if (scheme.len > 0 && !http_eq(scheme,"http")) || !http_eq(http_bytes(ctx,req.authority),c.authority) { return 15; }
    if c.io.closed || c.io.client.draining { return 7; }
    if c.io.client.streams.len >= c.io.client.peer_streams || c.io.client.wire.len > 131072 {
        return if clock_ns() >= msg.exchange.deadline { 10 } else { -2 };
    }
    var h = wh2::Headers {};
    let method = http_bytes(ctx,req.method);
    wh2::add_field(h,":method",method);
    if method != "CONNECT" {
        wh2::add_field(h,":scheme","http");
        wh2::add_field(h,":path",if req.path.len > 0 { http_bytes(ctx,req.path) } else { "/" });
    }
    wh2::add_field(h,":authority",c.authority);
    let req_hdrs = http_bytes(ctx,req.headers);
    var hp: i64 = 0;
    while hp < req_hdrs.len {
        let ne, ve = header_bounds(req_hdrs, hp);
        wh2::add_field(h, req_hdrs[hp..ne], req_hdrs[ne+1..ve]);
        hp = ve + 1;
    }
    let done = req.body.len == 0 && req.trailers.len == 0;
    let id = wh2::client_open(c.io.client,h,done,if done { http_deadline(ctx,msg,1) } else { msg.exchange.deadline });
    if id == 0 { return 35; }
    let between = if msg.configured[2] && msg.timeouts[2] < ctx.io_timeout_ns { msg.timeouts[2] } else { ctx.io_timeout_ns };
    c.pending.push(P3Pending { store: store, reply: reply, id: id, between: between,
        header_limit: ctx.max_http_headers, header_bytes: ctx.max_http_header_bytes, body_limit: ctx.max_http_body_bytes, .. });
    return -1;
}

fn p3_h2_step(c: P3H2Connection&, ctx: Preview2&, store: u64, reply: u64, msg: HttpMessage&) -> i64 {
    let req = ctx.messages.get(msg.exchange.request);
    if !req { return 35; }
    let _ = p3_h2_poll(c);
    var i = p3_h2_find(c,store,reply);
    if i < 0 {
        let rc = p3_h2_submit(c,ctx,store,reply,req,msg);
        if rc != -1 { return rc; }
        i = c.pending.len-1;
    }
    let id = c.pending[i].id;
    let response = c.pending[i].response;
    if response.finished {
        if response.error >= 0 { return response.error; }
        msg.status = response.status;
        http_put(ctx,msg.headers,http_bytes(c.arena,response.headers));
        http_put(ctx,msg.trailers,http_bytes(c.arena,response.trailers));
        http_put(ctx,msg.body,http_bytes(c.arena,response.body));
        return -1;
    }
    let slot = wh2::client_index(c.io.client,id);
    if slot < 0 { return 7; }
    if !c.io.client.streams[slot].sent && !c.io.client.streams[slot].received {
        let data = http_bytes(ctx,req.body);
        if msg.exchange.sent < data.len {
            let n = wh2::client_send(c.io.client,id,data[msg.exchange.sent..],req.trailers.len == 0);
            if n < 0 { return 35; }
            msg.exchange.sent += n;
        }
        if msg.exchange.sent == data.len {
            if req.trailers.len > 0 {
                if c.io.client.wire.len > 131072 { return -2; }
                var trailers = wh2::Headers {};
                let req_tr = http_bytes(ctx,req.trailers);
                var tp: i64 = 0;
                while tp < req_tr.len {
                    let ne, ve = header_bounds(req_tr, tp);
                    wh2::add_field(trailers, req_tr[tp..ne], req_tr[ne+1..ve]);
                    tp = ve + 1;
                }
                if !wh2::client_trailers(c.io.client,id,trailers) { return 35; }
            }
            c.io.client.streams[slot].deadline = http_deadline(ctx,msg,1);
        }
    }
    return -2;
}

// Keep socket and compression state outside the guest callback. A parked
// send only owns the original request and a slot for its finished reply.
let H2_WAITING: i64 = 4;
let H2_FINISHED: i64 = 5;

fn p3_h2_drive(c: P3H2Connection&, ctx: Preview2&, s: const wrt::Store&) {
    var i = c.pending.len;
    while i > 0 {
        i -= 1;
        let p = c.pending[i];
        if p.store != s.store_id { continue; }
        let m = ctx.messages.get(p.reply);
        if !m { p3_h2_remove(c,i); }
    }
    var keys: u64[>..] = [];
    ctx.messages.each() { id,m =>
        if m.exchange.active && m.exchange.phase == H2_WAITING { keys.push(id); }
    };
    for key in keys {
        let msg = ctx.messages.get(key);
        if msg {
            let code = p3_h2_step(c,ctx,s.store_id,key,msg);
            if code == -2 { continue; }
            let slot = p3_h2_find(c,s.store_id,key);
            if slot >= 0 { p3_h2_remove(c,slot); }
            msg.exchange.phase = H2_FINISHED;
            if code >= 0 { http_failure(ctx,msg,code); }
        }
    }
}

fn p3_h2_ready(ctx: Preview2&, reply: u64, cooperative: bool) -> bool {
    let msg = ctx.messages.get(reply);
    if !msg { return true; }
    if cooperative && msg.exchange.phase != H2_FINISHED {
        msg.exchange.phase = H2_WAITING;
        return false;
    }
    if !cooperative { http_failure(ctx,msg,35); }
    let key = msg.exchange.request;
    free_http_block(ctx,msg.exchange.alternatives);
    msg.exchange = HttpExchange {};
    ctx.inflight_http -= 1;
    unref_message(ctx,key);
    return true;
}

fn preview3_h2c_call(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&,
    event: wcomp::ComponentHostCall, args: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    if event.id != HTTP_HANDLE || event.returned || event.destructor.callback.kind == wcomp::DestructorKind.Payload {
        return preview3_call(ctx,s,inst,event,args,result);
    }
    let err = p3_exchange_with(ctx,s,inst,event,args[0],result) { reply => p3_h2_ready(ctx,reply,event.poll >= 0) };
    if epoch_expired(ctx) { return epoch_error(); }
    return err;
}
