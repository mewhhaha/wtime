namespace wwasi;

import std;
import os;
import dictionary;
import runtime.store;
import component.linker;
import component.channels;
import component.error;
import component.indirect;
import wasi.context;
import wasi.filesystem;
import wasi.http;
import wasi.http_types;
import wasi.http_fields;
import wasi.http_client;
import wasi.http_send;
import wasi.http_upload;
import wasi.socket_io;
import wasi.p3_files;
import wasi.fs_types;
import wasi.p3_sockets;
import wasi.p3_stdio;
import wasi.preview2;

// A producer's completion writer outlives the request/response itself.
// Sending resolves it with the exchange outcome. Local consumption hands
// it off to the consumer's status future, including a late write or drop.
fn p3_status(inst: wcomp::ComponentInstance&, done: i64, failure: wcomp::ComponentVal) -> wcomp::ComponentError {
    if done < 0 { return wcomp::ComponentError {}; }
    let ty = wcomp::channel_element(inst, inst.channels[done].ty);
    var result = wcomp::ComponentVal { ty: ty, .. };
    if failure.ty != 0 { result = wcomp::variant_value(inst, ty, 1, failure); }
    return p3_http_complete(inst, done, result);
}

// Consume the optional fields resource exactly once, even when discarding
// trailers on cancellation. A dropped writer supplies no trailers.
fn p3_trailers(ctx: Preview2&, inst: wcomp::ComponentInstance&, i: i64, key: u64) -> i64 {
    if i < 0 { return -1; }
    if !inst.channels[i].ready { wcomp::close_endpoint(inst, i, true); return -1; }
    let val, e = wcomp::take_future(inst, i);
    wcomp::close_endpoint(inst, i, true);
    if e.kind != wcomp::ComponentErrorKind.None || val.first < 0 { return 35; }
    let child = inst.children[val.first];
    if val.bits == 1 { return child.bits as i64; }
    if child.bits == 0 { return -1; }
    let fields, taken = http_key(ctx, inst, inst.children[child.first], HR_FIELDS, true);
    if taken.kind != wcomp::ComponentErrorKind.None { return 35; }
    if key != 0 {
        let m = ctx.messages.get(key);
        let source = ctx.messages.get(fields);
        if m && source {
            m.trailers = source.headers;
            source.headers = HttpBuf {};
        }
    }
    unref_message(ctx, fields);
    return -1;
}

// A request may adopt a reader from another interface. Drive its original
// producer both on reads and when abandoning an unfinished upload.
fn p3_input_progress(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, stream: i64,
    count: i64) -> wcomp::ComponentError {
    let source = inst.channels[stream].host;
    // The exchange owns the timeout and cancellation checks. Leave the
    // producer open on EAGAIN so the next poll can resume the same read.
    if source == P3_INPUT { return drive_stdio(ctx, s, inst, stream, count, false); }
    if source == P3_RECEIVE { return p3_drive_tcp(ctx, s, inst, stream, count, false); }
    if source == FS_READ {
        var out = wcomp::ComponentVal {};
        return drive_file(ctx, inst, stream, count, out);
    }
    if source == HTTP_RES_CONSUME { return p3_body(ctx, inst, stream, count); }
    return wcomp::canon_error("unknown HTTP body producer");
}

fn p3_discard_body(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, key: u64) {
    let m = ctx.messages.get(key);
    if m {
        let stream = m.contents;
        let trailer = m.trailer_future;
        m.contents = -1;
        m.trailer_future = -1;
        if stream >= 0 {
            wcomp::close_endpoint(inst, stream, true);
            if inst.channels[stream].host != 0 { let _ = p3_input_progress(ctx, s, inst, stream, 0); }
        }
        let _ = p3_trailers(ctx, inst, trailer, 0);
    }
}

fn p3_http_drop(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, key: u64) -> wcomp::ComponentError {
    let m = ctx.messages.get(key);
    if !m { return wcomp::resource_error("missing HTTP message"); }
    let done = m.producer;
    p3_discard_body(ctx, s, inst, key);
    unref_message(ctx, key);
    return p3_status(inst, done, wcomp::ComponentVal {});
}

// Return -2 when the producer must make progress, -1 when ready to send,
// or a WASI HTTP error code. Always check trailers before connecting.
fn p3_upload(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, key: u64) -> i64 {
    let req = ctx.messages.get(key);
    if !req { return 35; }
    let stream = req.contents;
    if stream >= 0 {
        if inst.channels[stream].host != 0 && !inst.channels[stream].host_reads && inst.channels[stream].length == 0 {
            let pumped = p3_input_progress(ctx, s, inst, stream, 16384);
            if pumped.kind != wcomp::ComponentErrorKind.None { return 7; }
        }
        let ch = inst.channels[stream];
        if ch.length > 0 {
            let rc = http_write(ctx, key, inst.channel_bytes[ch.first..ch.first+ch.length]);
            if rc < 0 { return 17; }
            wcomp::consume_bytes(inst, stream, ch.length);
        }
        if ch.writer != 0 { return -2; }
        wcomp::close_endpoint(inst, stream, true);
        let request = ctx.messages.get(key);
        if request { request.contents = -1; }
    }
    let message = ctx.messages.get(key);
    if !message { return 35; }
    let trailer = message.trailer_future;
    if trailer < 0 { return -1; }
    if !inst.channels[trailer].ready && inst.channels[trailer].writer != 0 { return -2; }
    message.trailer_future = -1;
    return p3_trailers(ctx, inst, trailer, key);
}

fn p3_exchange(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, event: wcomp::ComponentHostCall,
    arg: wcomp::ComponentVal, out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    return p3_exchange_with(ctx,s,inst,event,arg,out) { reply => http_progress(ctx,reply) };
}

fn p3_exchange_with<Progress>(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, event: wcomp::ComponentHostCall,
    arg: wcomp::ComponentVal, out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let ty = ctx.http.results[HTTP_HANDLE-HTTP_ERR];
    var reply = event.token;
    var key: u64 = 0;
    var code: i64 = -1;
    if reply == 0 {
        let k, e = http_key(ctx, inst, arg, HR_REQUEST, true);
        if e.kind != wcomp::ComponentErrorKind.None { return e; }
        key = k;
        var msg = HttpMessage {};
        let request = ctx.messages.get(key);
        if request { msg.configured = request.configured; msg.timeouts = request.timeouts; }
        let id, rc = start_http_exchange(ctx, key, msg, true);
        reply = id;
        code = rc;
    } else {
        let exchange = ctx.messages.get(reply);
        if !exchange { return wcomp::resource_error("missing pending HTTP exchange"); }
        key = exchange.exchange.request;
    }
    let req = ctx.messages.get(key);
    if !req { return wcomp::resource_error("missing HTTP request"); }
    let done = req.producer;
    while code < 0 {
        if s.cancelled || epoch_expired(ctx) { code = 7; break; }
        let resolved = http_resolve(ctx,reply);
        if resolved >= 0 { code = resolved; break; }
        let ready = if resolved == -2 { -2 } else { p3_upload(ctx, s, inst, key) };
        if ready >= 0 { code = ready; break; }
        if ready == -1 && Progress(reply) { break; }
        let m = ctx.messages.get(reply);
        if !m { return wcomp::resource_error("missing HTTP exchange"); }
        if resolved != -2 && ready == -2 && clock_ns() >= m.exchange.deadline { code = 10; break; }
        if event.poll >= 0 {
            out.pending = true;
            out.bits = reply;
            inst.wake_ns = clock_ns()+1000000;
            return wcomp::ComponentError {};
        }
        if m.exchange.fd < 0 { sleep_ms(1); }
        else { let _ = wait_socket(m.exchange.fd, if m.exchange.phase == 3 { 1 } else { 4 }, 10); }
    }
    var failure = wcomp::ComponentVal {};
    if code >= 0 {
        p3_discard_body(ctx, s, inst, key);
        failure = http_error_value(ctx, inst, code);
    } else {
        let m = ctx.messages.get(reply);
        if !m { return wcomp::resource_error("missing HTTP response"); }
        if m.error >= 0 { failure = http_error_value(ctx, inst, m.error, m.error_limit, http_bytes(ctx, m.error_text)); }
    }
    let completed = p3_status(inst, done, failure);
    if failure.ty != 0 || completed.kind != wcomp::ComponentErrorKind.None {
        unref_message(ctx, if reply == 0 { key } else { reply });
        if s.cancelled { return wcomp::component_error(wcomp::ComponentErrorKind.Runtime, "execution cancelled"); }
        out = wcomp::variant_value(inst, ty, 1, failure);
        return completed;
    }
    var response = wcomp::ComponentVal {};
    let owned = http_own(ctx, inst, response, HR_RESPONSE, reply);
    if owned.kind != wcomp::ComponentErrorKind.None { return owned; }
    out = wcomp::variant_value(inst, ty, 0, response);
    return wcomp::ComponentError {};
}

fn p3_http_complete(inst: wcomp::ComponentInstance&, i: i64, v: wcomp::ComponentVal) -> wcomp::ComponentError {
    let status, e = wcomp::resolve_future(inst, i, v);
    wcomp::close_endpoint(inst, i, false);
    if status == wcomp::CHANNEL_BLOCKED { return wcomp::component_error(wcomp::ComponentErrorKind.LimitExceeded, "async buffer full"); }
    return e;
}

fn p3_body(ctx: Preview2&, inst: wcomp::ComponentInstance&, i: i64, want: i64) -> wcomp::ComponentError {
    let ch = inst.channels[i];
    let m = ctx.messages.get(ch.host_key);
    if !m { return wcomp::resource_error("missing response body"); }
    if m.exchange.streaming && ch.reader != 0 {
        let _ = http_upload(ctx,m,true);
        if m.error >= 0 {
            let code = http_error_value(ctx,inst,m.error,m.error_limit);
            wcomp::close_endpoint(inst,i,false);
            inst.channels[i].host = 0;
            unref_message(ctx,ch.host_key);
            return p3_status(inst,ch.completion,code);
        }
    }
    if ch.reader != 0 && m.pos < m.body.len {
        let room = wcomp::channel_capacity(inst);
        var count = if want < room { want } else { room };
        if count > m.body.len-m.pos { count = m.body.len-m.pos; }
        if count <= 0 { return wcomp::ComponentError {}; }
        let offset = wcomp::reserve_bytes(inst, i, count);
        let start = m.body.start+m.pos;
        for n in count { inst.channel_bytes[offset+n] = ctx.http_pool[start+n]; }
        m.pos += count;
        if m.pos < m.body.len || (m.exchange.streaming && ctx.transport.reading) { return wcomp::ComponentError {}; }
    }
    let ty = wcomp::channel_element(inst, inst.channels[ch.completion].ty);
    var opt = wcomp::ComponentVal { ty: field_type(inst, ty, 0), .. };
    if m.trailers.len > 0 && inst.channels[ch.completion].reader != 0 {
        var fields = wcomp::ComponentVal {};
        let e = http_snapshot(ctx, inst, m.trailers, fields);
        if e.kind != wcomp::ComponentErrorKind.None { return e; }
        opt = wcomp::variant_value(inst, opt.ty, 1, fields);
    }
    let result = wcomp::variant_value(inst, ty, 0, opt);
    wcomp::close_endpoint(inst, i, false);
    inst.channels[i].host = 0;
    unref_message(ctx, ch.host_key);
    return p3_http_complete(inst, ch.completion, result);
}

fn p3_consume(ctx: Preview2&, inst: wcomp::ComponentInstance&, id: u32, args: const wcomp::ComponentVal[:],
    out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let done = wcomp::find_channel(inst, args[1].ty, args[1].bits as u32, true);
    if done < 0 { return wcomp::canon_error("missing body status"); }
    let kind = if id == HTTP_CONSUME { HR_REQUEST } else { HR_RESPONSE };
    let key, e = http_key(ctx, inst, args[0], kind);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    let pair = ctx.http.results[id-HTTP_ERR];
    let m = ctx.messages.get(key);
    if !m { return wcomp::resource_error("missing HTTP message"); }
    var stream = m.contents;
    let trailer = m.trailer_future;
    if m.producer >= 0 {
        if stream < 0 {
            let i, created = wcomp::new_channel(inst, ctx.cli.stream);
            if created.kind != wcomp::ComponentErrorKind.None { return created; }
            stream = i;
            wcomp::close_endpoint(inst, i, false);
        }
        let forwarded = wcomp::forward_future(inst, done, m.producer);
        if forwarded.kind != wcomp::ComponentErrorKind.None {
            if m.contents < 0 { wcomp::close_endpoint(inst, stream, true); }
            return forwarded;
        }
        let _, taken = http_key(ctx, inst, args[0], kind, true);
        if taken.kind != wcomp::ComponentErrorKind.None { return taken; }
        unref_message(ctx, key);
        out = wcomp::ComponentVal { ty: pair, length: 2, first: inst.children.len, .. };
        for i in [stream,trailer] {
            inst.channels[i].held = false;
            inst.children.push(wcomp::ComponentVal { ty: inst.channels[i].ty, bits: inst.channels[i].reader as u64, .. });
        }
        return wcomp::ComponentError {};
    }
    let _, taken = http_key(ctx, inst, args[0], kind, true);
    if taken.kind != wcomp::ComponentErrorKind.None { return taken; }
    wcomp::close_endpoint(inst, done, true);
    let trailers = field_type(inst, pair, 1);
    let index, err = connect_stream(inst, ctx.cli.stream, trailers, pair, HTTP_RES_CONSUME, true, 0, out);
    if err.kind != wcomp::ComponentErrorKind.None { unref_message(ctx, key); return err; }
    inst.channels[index].host_key = key;
    return wcomp::ComponentError {};
}

fn p3_new_message(ctx: Preview2&, inst: wcomp::ComponentInstance&, id: u32, args: const wcomp::ComponentVal[:],
    out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let trailer = wcomp::find_channel(inst, args[2].ty, args[2].bits as u32, true);
    if trailer < 0 { return wcomp::canon_error("invalid trailers future"); }
    var stream: i64 = -1;
    if args[1].bits == 1 {
        let v = inst.children[args[1].first];
        stream = wcomp::find_channel(inst, v.ty, v.bits as u32, true);
        if stream < 0 { return wcomp::canon_error("invalid request body stream"); }
    }
    let request = id == HTTP_REQUEST;
    let pair = ctx.http.results[id-HTTP_ERR];
    let done = field_type(inst, pair, 1);
    let future, e = wcomp::new_channel(inst, done);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    fn abandon() {
        wcomp::close_endpoint(inst, future, true);
        wcomp::close_endpoint(inst, future, false);
    }
    let fields, err = http_key(ctx, inst, args[0], HR_FIELDS, true);
    if err.kind != wcomp::ComponentErrorKind.None { abandon(); return err; }
    let m = ctx.messages.get(fields);
    if !m { abandon(); return wcomp::resource_error("missing HTTP fields"); }
    m.immutable = false;
    if request { http_put(ctx, m.method, "GET"); }
    if request && args[3].bits != 0 {
        let options, taken = http_key(ctx, inst, inst.children[args[3].first], HR_OPTIONS, true);
        if taken.kind != wcomp::ComponentErrorKind.None { abandon(); unref_message(ctx, fields); return taken; }
        let opts = ctx.messages.get(options);
        if opts {
            m.has_options = true;
            m.configured = opts.configured;
            m.timeouts = opts.timeouts;
        }
        unref_message(ctx, options);
    }
    var req = wcomp::ComponentVal {};
    let created = http_own(ctx, inst, req, if request { HR_REQUEST } else { HR_RESPONSE }, fields);
    if created.kind != wcomp::ComponentErrorKind.None { abandon(); return created; }
    let message = ctx.messages.get(fields);
    if message {
        message.contents = stream;
        message.trailer_future = trailer;
        message.producer = future;
    }
    if stream >= 0 { inst.channels[stream].held = true; }
    inst.channels[trailer].held = true;
    inst.channels[future].host = id;
    out = wcomp::ComponentVal { ty: pair, length: 2, first: inst.children.len, .. };
    inst.children.push(req);
    inst.children.push(wcomp::ComponentVal { ty: done, bits: inst.channels[future].reader as u64, .. });
    return wcomp::ComponentError {};
}

fn p3_http_call(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, event: wcomp::ComponentHostCall,
    args: const wcomp::ComponentVal[:], out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    if event.channel >= 0 && event.id == HTTP_RESPONSE { return p3_drain_response(ctx,s,inst,ctx.transport.key); }
    if event.channel >= 0 { return p3_body(ctx, inst, event.channel, event.requested); }
    if event.id == HTTP_REQ_OPTIONS || event.id == HTTP_CLONE_OPTIONS {
        let get = event.id == HTTP_REQ_OPTIONS;
        let key, e = http_key(ctx, inst, args[0], if get { HR_REQUEST } else { HR_OPTIONS });
        if e.kind != wcomp::ComponentErrorKind.None { return e; }
        var copy = HttpMessage { immutable: get, .. };
        {
            let src = ctx.messages.get(key);
            if !src { return wcomp::resource_error("missing request options"); }
            if get && !src.has_options {
                out.ty = ctx.http.results[event.id-HTTP_ERR];
                return wcomp::ComponentError {};
            }
            copy.configured = src.configured;
            copy.timeouts = src.timeouts;
        }
        var val = wcomp::ComponentVal {};
        let made = http_own(ctx, inst, val, HR_OPTIONS, new_message(ctx, copy));
        if made.kind != wcomp::ComponentErrorKind.None { return made; }
        out = if get { wcomp::variant_value(inst, ctx.http.results[event.id-HTTP_ERR], 1, val) } else { val };
        return wcomp::ComponentError {};
    }
    if event.id == HTTP_SET_CONNECT || event.id == HTTP_SET_FIRST || event.id == HTTP_SET_BETWEEN {
        let key, e = http_key(ctx, inst, args[0], HR_OPTIONS);
        if e.kind != wcomp::ComponentErrorKind.None { return e; }
        let opts = ctx.messages.get(key);
        if opts && opts.immutable {
            let ty = ctx.http.results[event.id-HTTP_ERR];
            let immutable = wcomp::ComponentVal { ty: field_type(inst, ty, 1), bits: 1, .. };
            out = wcomp::variant_value(inst, ty, 1, immutable);
            return wcomp::ComponentError {};
        }
    }
    if event.id == HTTP_REQUEST || event.id == HTTP_RESPONSE { return p3_new_message(ctx, inst, event.id, args, out); }
    if event.id == HTTP_HANDLE { return p3_exchange(ctx, s, inst, event, args[0], out); }
    if event.id == HTTP_CONSUME || event.id == HTTP_RES_CONSUME { return p3_consume(ctx, inst, event.id, args, out); }
    return http_call(ctx, inst, event.id, args, out);
}

// The guest can publish a response before writing the body. Attach the
// consumer at task.return so the guest can await completion before exit.
fn p3_claim(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&,
    result: wcomp::ComponentVal) -> wcomp::ComponentError {
    if result.ty != ctx.http.results[HTTP_HANDLE-HTTP_ERR] {
        return wcomp::canon_error("unexpected HTTP handler result type");
    }
    if result.bits != 0 || result.first < 0 { return wcomp::canon_error("handler returned HTTP error"); }
    let key, e = http_key(ctx, inst, inst.children[result.first], HR_RESPONSE, true);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    ctx.transport.key = key;
    let msg = ctx.messages.get(key);
    if !msg { return wcomp::resource_error("missing HTTP response"); }
    for i in [msg.contents,msg.trailer_future] {
        if i >= 0 && inst.channels[i].host == 0 {
            inst.channels[i].host = HTTP_RESPONSE;
            inst.channels[i].host_reads = true;
        }
    }
    return p3_drain_response(ctx,s,inst,key);
}

fn p3_drain_response(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, key: u64) -> wcomp::ComponentError {
    // A guest writer will wake us on its next write. A producer from
    // another host interface must be driven here until it reaches EOF.
    var code = p3_upload(ctx, s, inst, key);
    while code == -2 {
        let active = ctx.messages.get(key);
        if !active || active.contents < 0 { break; }
        let ch = inst.channels[active.contents];
        if ch.host == 0 || ch.host_reads || wcomp::channel_capacity(inst) == 0 { break; }
        if s.cancelled || epoch_expired(ctx) { code = 7; break; }
        if active.body.len != 0 && http_flush(ctx,key) < 0 { code = 7; break; }
        code = p3_upload(ctx, s, inst, key);
    }
    let msg = ctx.messages.get(key);
    if !msg { return wcomp::resource_error("missing active response"); }
    if code == -2 {
        if msg.contents >= 0 && msg.body.len != 0 && http_flush(ctx,key) < 0 { return wcomp::canon_error("failed HTTP response write"); }
        return wcomp::ComponentError {};
    }
    msg.finished = true;
    msg.error = code;
    let done = msg.producer;
    msg.producer = -1;
    var failure = wcomp::ComponentVal {};
    if code >= 0 {
        p3_discard_body(ctx,s,inst,key);
        failure = http_error_value(ctx,inst,code);
    }
    return p3_status(inst,done,failure);
}
