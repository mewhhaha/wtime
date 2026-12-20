namespace wwasi;

import wasi.http_backend;
import wasi.http_job;

import std;
import os;
import binary;
import http2.frame;
import http2.config;
import http2.hpack;
import http2.huffman;
import http2.headers;
import wasi.context;
import wasi.http_fields;
import wasi.native;
import wasi.pool;
import wasi.filesystem;
import wasi.socket_io;
import wasi.http_workers;
import wasi.h2_transport;

struct H2Stream {
    id: u32,
    started: i64,
    request: HttpMessage = HttpMessage {},
    deadline: i64 = 0,
    pid: i64 = 0,
    dispatched: bool = false,
    bridge: bool = false,
    channel: i64 = -1,
    pull: bool = false,
    input_done: bool = false,
    output_done: bool = false,
    closed: bool = false,
    received: i64 = 0,
    sent: i64 = 0,
    status: u16 = 0,
    reason: u8[..320] = "",
    expected: i64 = -1,
    uploaded: i64 = 0,
    receive_window: i64 = 65535,
    send_window: i64,
    pending: HttpBuf = HttpBuf {},
    offset: i64 = 0,
}

root struct H2Session {
    decoder: wh2::Hpack&,
    encoder: wh2::Hpack&,
    fields: wh2::Headers&,
    assembler: wh2::Assembler&,
    limits: wh2::FrameLimits&,
    arena: Preview2&,
    worker: HttpWorker&,
    fd: i64,
    options: HttpServerConfig,
    streams: H2Stream[>..] = [],
    wire: u8[>..] = [],
    encoded: u8[>..] = [],
    written: i64 = 0,
    last: u32 = 0,
    max_frame: i64 = 16384,
    initial_window: i64 = 65535,
    send_window: i64 = 65535,
    receive_window: i64 = 65535,
    settings: bool = false,
    draining: bool = false,
}

fn h2_control(c: H2Session&, kind: u8, stream: u32, code: u32) {
    var payload: u8[>..] = [];
    if kind == wh2::GOAWAY {
        binary::write_u32be(payload,c.last);
        c.draining = true;
    }
    binary::write_u32be(payload,code);
    let _ = wh2::write_frame(c.wire,kind,0,stream,payload);
}

fn h2_index(c: const H2Session&, id: u32) -> i64 {
    for i in c.streams.len { if c.streams[i].id == id { return i; } }
    return -1;
}

fn h2_metrics(c: H2Session&, s: H2Stream&, reason: const u8[:]) {
    if !c.worker.collect || s.started == 0 { return; }
    let m = HttpRequestMetrics {
        method: http_bytes(c.arena,s.request.method), path: http_bytes(c.arena,s.request.path),
        status: s.status, duration_ns: clock_ns()-s.started, bytes_in: s.received, bytes_out: s.sent,
        protocol: "HTTP/2", worker_id: c.worker.id, error: reason,
    };
    if !send_metrics(c.worker.channel,m) { c.worker.failed = true; }
    s.started = 0;
}

fn h2_close(c: H2Session&, s: H2Stream&) {
    if s.closed { return; }
    if s.pid > 0 {
        close_file(s.channel);
        let _ = native_cancel_worker(s.pid);
        release_http_slot(c.worker,s.bridge);
        s.pid = 0;
        s.channel = -1;
    }
    if s.output_done { h2_metrics(c,s,s.reason); }
    else {
        s.status = 499;
        if !s.dispatched { s.received = 0; }
        s.sent = 0;
        h2_metrics(c,s,"request cancelled before completion");
    }
    recycle_message(c.arena,s.request);
    free_http_block(c.arena,s.pending);
    s.closed = true;
}

fn h2_reset(c: H2Session&, id: u32, code: u32) {
    h2_control(c,wh2::RST_STREAM,id,code);
    let i = h2_index(c,id);
    if i >= 0 { h2_close(c,c.streams[i]); }
}

fn h2_emit_headers(c: H2Session&, id: u32, finish: bool) {
    c.encoded.clear();
    wh2::encode_block(c.encoder,c.fields,c.encoded);
    let _ = wh2::write_headers(c.wire,id,c.encoded,finish,c.max_frame);
}

fn h2_response_fields(c: H2Session&, s: H2Stream&, status: u16, raw: const u8[:], finish: bool) -> bool {
    wh2::clear_headers(c.fields);
    var size: i64 = 0;
    if status != 0 {
        var text: u8[..5] = "";
        format(text,status);
        wh2::add_field(c.fields,":status",text);
        s.status = status;
        size = 16;
    }
    var hp: i64 = 0;
    while hp < raw.len {
        let ne, ve = header_bounds(raw, hp);
        let k = raw[hp..ne];
        let v = raw[ne+1..ve];
        hp = ve + 1;
        if !wh2::forbidden(k,v,wh2::MessageKind.Response) {
            wh2::add_field(c.fields,k,v);
            size += k.len+v.len+4;
        }
    }
    var head = wh2::Head {};
    let kind = if status == 0 { wh2::MessageKind.Trailers } else { wh2::MessageKind.Response };
    if !wh2::validate_headers(c.fields,kind,finish,head) { return false; }
    h2_emit_headers(c,s.id,finish);
    s.sent += size;
    return true;
}

fn h2_reject(c: H2Session&, s: H2Stream&, status: u16, message: const u8[:]) {
    var headers: u8[>..] = [];
    format(headers,"content-type\x00text/plain\x00content-length\x00",message.len);
    headers.push(0);
    let _ = h2_response_fields(c,s,status,headers,false);
    s.reason.append(message[..if message.len > 320 { 320 } else { message.len }]);
    if http_bytes(c.arena,s.request.method) != "HEAD" {
        http_put(c.arena,s.pending,message);
    }
    s.output_done = true;
}

// The handler can produce at most one buffered DATA packet beyond its
// available windows. Don't read its next packet until this one drains.
fn h2_output(c: H2Session&, s: H2Stream&) {
    while s.pending.len > s.offset && c.send_window > 0 && s.send_window > 0 {
        var n = s.pending.len-s.offset;
        if n > c.max_frame { n = c.max_frame; }
        if n > s.send_window { n = s.send_window; }
        if n > c.send_window { n = c.send_window; }
        let finish = s.output_done && s.offset+n == s.pending.len;
        let _ = wh2::write_frame(c.wire,wh2::DATA,if finish { wh2::END_STREAM } else { 0 },s.id,http_bytes(c.arena,s.pending)[s.offset..s.offset+n]);
        s.offset += n;
        s.sent += n;
        s.send_window -= n;
        c.send_window -= n;
        wh2::record_progress(c.limits,true);
    }
    if s.offset != s.pending.len { return; }
    if s.output_done && s.pid == 0 {
        if s.pending.len == 0 { let _ = wh2::write_frame(c.wire,wh2::DATA,wh2::END_STREAM,s.id,""); }
        if !s.input_done { h2_control(c,wh2::RST_STREAM,s.id,0); }
        h2_close(c,s);
    }
    s.offset = 0;
    s.pending.len = 0;
}

fn h2_pull(c: H2Session&, s: H2Stream&) -> bool {
    if !s.pull { return true; }
    var reply: u8[>..] = [];
    let m = &s.request;
    if m.body.len > m.pos {
        let n = if m.body.len-m.pos > 16384 { 16384 } else { m.body.len-m.pos };
        reply.push(H2_BODY);
        reply.append(http_bytes(c.arena,m.body)[m.pos..m.pos+n]);
        m.pos += n;
        if m.pos == m.body.len { m.pos = 0; m.body.len = 0; }
        if !s.input_done {
            s.receive_window += n;
            h2_control(c,wh2::WINDOW_UPDATE,s.id,n as u32);
        }
    } else if s.input_done {
        reply.push(H2_FINISH);
        reply.append(http_bytes(c.arena,m.trailers));
    } else { return true; }
    s.pull = false;
    return send_packet(s.channel,reply);
}

fn h2_handler_event(c: H2Session&, s: H2Stream&, packet: u8[:]) -> bool {
    let n = read_packet(s.channel,packet);
    if n <= 0 {
        if !s.output_done { return false; }
        h2_close(c,s);
        return true;
    }
    if n == 1 && packet[0] == BRIDGE_REQUEST { return grant_bridge(c.worker,s.channel,s.bridge); }
    if packet[0] == H2_PULL {
        s.pull = true;
        return h2_pull(c,s);
    }
    if s.output_done { return false; }
    if packet[0] == H2_HEAD && n >= 3 && s.status == 0 {
        let status,_ = binary::read_u16le(packet,1);
        return h2_response_fields(c,s,status,packet[3..n],false);
    }
    if s.status == 0 { return false; }
    if packet[0] == H2_BODY {
        http_put(c.arena,s.pending,packet[1..n]);
        h2_output(c,s);
        return true;
    }
    if packet[0] == H2_FINISH {
        if n == 1 { let _ = wh2::write_frame(c.wire,wh2::DATA,wh2::END_STREAM,s.id,""); }
        else if !h2_response_fields(c,s,0,packet[1..n],true) { return false; }
        s.output_done = true;
        return true;
    }
    return false;
}

fn h2_fields(c: H2Session&, s: H2Stream&, head: wh2::Head, trailers: bool) -> i64 {
    let m = &s.request;
    if !trailers {
        let method = wh2::field_value(c.fields,head.method);
        let path = wh2::field_value(c.fields,head.path);
        let scheme = wh2::field_value(c.fields,head.scheme);
        let auth = wh2::field_value(c.fields,head.authority);
        if method.len > 256 || path.len > 8192 { return 400; }
        http_put(c.arena,m.method,method);
        http_put(c.arena,m.path,if path.len == 0 { "/" } else { path });
        http_put(c.arena,m.scheme,if scheme.len == 0 { "http" } else { scheme });
        http_put(c.arena,m.authority,if auth.len == 0 { "localhost" } else { auth });
        s.received = 32+method.len+path.len+scheme.len+auth.len;
        if head.has_length {
            if head.length > (c.arena.max_http_body_bytes as u64) { return 413; }
            s.expected = head.length as i64;
        }
    }
    var headers: u8[>..] = [];
    var cookies: u8[>..] = [];
    var cookie: i64 = -1;
    var size: i64 = 0;
    var expect = false;
    if c.fields.fields.len-head.regular > c.arena.max_http_headers { return 400; }
    for i in head.regular..c.fields.fields.len {
        let k,v = wh2::field_at(c.fields,i);
        size += k.len+v.len+4;
        if size > c.arena.max_http_header_bytes || size > 65536 { return 400; }
        if !trailers && k == "expect" {
            if !wh2::insensitive(v,"100-continue") { return 417; }
            expect = true;
        }
        if !trailers && k == "cookie" {
            if cookie < 0 { cookie = i; }
            else { cookies.append("; "); }
            cookies.append(v);
        }
    }
    for i in head.regular..c.fields.fields.len {
        let k,v = wh2::field_at(c.fields,i);
        if cookie >= 0 && k == "cookie" && i != cookie { continue; }
        headers.append(k);
        headers.push(0);
        if i == cookie { headers.append(cookies); } else { headers.append(v); }
        headers.push(0);
    }
    s.received += size;
    if trailers { http_put(c.arena,m.trailers,headers); }
    else { http_put(c.arena,m.headers,headers); }
    if expect && !head.end_stream {
        wh2::clear_headers(c.fields);
        wh2::add_field(c.fields,":status","100");
        h2_emit_headers(c,s.id,false);
    }
    return 0;
}

fn h2_headers(c: H2Session&) -> i64 {
    let a = &c.assembler;
    let err = wh2::decode_block(c.decoder,a.bytes,c.fields);
    if err != 0 { return err; }
    let id = a.stream;
    if id%2 == 0 { return wh2::PROTOCOL_ERROR; }
    let i = h2_index(c,id);
    let trailers = id <= c.last;
    if !trailers {
        if c.draining { h2_control(c,wh2::RST_STREAM,id,7); return 0; }
        c.last = id;
    }
    if trailers && (i < 0 || c.streams[i].closed || c.streams[i].input_done) {
        h2_reset(c,id,5);
        return 0;
    }
    var head = wh2::Head {};
    let kind = if trailers { wh2::MessageKind.Trailers } else { wh2::MessageKind.Request };
    if a.rejected || (trailers && !a.finish) || !wh2::validate_headers(c.fields,kind,a.finish,head) {
        h2_reset(c,id,1);
        return 0;
    }
    if trailers {
        let s = &c.streams[i];
        if (s.expected >= 0 && s.uploaded != s.expected) || h2_fields(c,s,head,true) != 0 {
            h2_reset(c,id,1);
        } else {
            s.input_done = true;
            if !h2_pull(c,s) { h2_reset(c,id,2); }
        }
        return 0;
    }
    if c.streams.len >= c.options.http2.max_concurrent_streams || !claim_request(c.worker,c.options.max_requests) {
        h2_control(c,wh2::RST_STREAM,id,7);
        return 0;
    }
    let now = clock_ns();
    var s = H2Stream { id: id, started: now,
        deadline: now+c.options.read_timeout_ns, input_done: a.finish,
        receive_window: c.options.http2.initial_window_size, send_window: c.initial_window, .. };
    let code = h2_fields(c,s,head,false);
    if code != 0 {
        s.received = 0;
        h2_reject(c,s,code as u16,if code == 413 { "Payload Too Large" } else if code == 417 { "Expectation Failed" } else { "Bad Request" });
    }
    c.streams.push(s);
    if c.worker.capped {
        h2_control(c,wh2::GOAWAY,0,0);
    }
    return 0;
}

fn h2_data(c: H2Session&, f: wh2::Frame, raw: const u8[:]) -> i64 {
    if f.stream > c.last || f.stream%2 == 0 { return wh2::PROTOCOL_ERROR; }
    let flow = f.consumed-9;
    if flow > c.receive_window { return wh2::FLOW_CONTROL_ERROR; }
    c.receive_window -= flow;
    // Connection credit is independent of the per-stream read permit.
    let target: i64 = c.options.http2.connection_window_size;
    if c.receive_window <= target/2 {
        h2_control(c,wh2::WINDOW_UPDATE,0,(target-c.receive_window) as u32);
        c.receive_window = target;
    }
    let i = h2_index(c,f.stream);
    if i < 0 || c.streams[i].closed || c.streams[i].input_done {
        h2_reset(c,f.stream,5);
        return 0;
    }
    let s = &c.streams[i];
    if s.output_done && s.pid == 0 { return 0; }
    if flow > s.receive_window { h2_reset(c,f.stream,3); return 0; }
    let n = f.end-f.start;
    s.receive_window -= n;
    if n < flow { h2_control(c,wh2::WINDOW_UPDATE,f.stream,(flow-n) as u32); }
    s.uploaded += n;
    s.received += n;
    s.input_done = (f.flags & wh2::END_STREAM) != 0;
    if s.expected >= 0 && (s.uploaded > s.expected || (s.input_done && s.uploaded != s.expected)) {
        h2_reset(c,f.stream,1);
        return 0;
    }
    if s.uploaded > c.arena.max_http_body_bytes {
        if s.status != 0 { h2_reset(c,f.stream,8); return 0; }
        if s.pid > 0 {
            close_file(s.channel);
            let _ = native_cancel_worker(s.pid);
            release_http_slot(c.worker,s.bridge);
            s.pid = 0;
            s.channel = -1;
        }
        h2_reject(c,s,413,"Payload Too Large");
        return 0;
    }
    if n == 0 && !s.input_done { return wh2::record_empty(c.limits); }
    wh2::record_progress(c.limits,false);
    // Compact the unread prefix before appending. The outstanding body
    // stays bounded by this stream's advertised receive window.
    let m = &s.request;
    if m.pos > 0 {
        let start = m.body.start;
        c.arena.http_pool[start..start+m.body.len-m.pos].move_from(c.arena.http_pool[start+m.pos..start+m.body.len]);
        m.body.len -= m.pos;
        m.pos = 0;
    }
    http_put(c.arena,m.body,raw[f.start..f.end],true);
    if !h2_pull(c,s) { h2_reset(c,f.stream,2); }
    return 0;
}

fn h2_settings(c: H2Session&, raw: const u8[:]) -> i64 {
    for i in (raw.len-9)/6 {
        let key = binary::u16be(raw,9+6*i);
        let value = binary::u32be(raw,11+6*i) as i64;
        if key == 1 {
            let limit = if value > 4096 { 4096 } else { value };
            if limit != c.encoder.capacity { wh2::set_encoder_capacity(c.encoder,limit); }
        } else if key == 4 {
            for j in c.streams.len {
                let rc = wh2::change_window(c.streams[j].send_window,value-c.initial_window);
                if rc != 0 { return rc; }
            }
            c.initial_window = value;
        } else if key == 5 { c.max_frame = value; }
    }
    let _ = wh2::write_frame(c.wire,wh2::SETTINGS,wh2::ACK,0,"");
    c.settings = true;
    return 0;
}

fn h2_frame(c: H2Session&, f: wh2::Frame, raw: const u8[:], parse_error: i64) -> i64 {
    let ack = (f.flags & wh2::ACK) != 0;
    if !c.settings && (f.kind != wh2::SETTINGS || ack) { return wh2::PROTOCOL_ERROR; }
    let rc = wh2::assemble(c.assembler,f,raw);
    if rc > 0 { return rc; }
    if rc < 0 { return 0; }
    if f.kind == wh2::HEADERS || f.kind == wh2::CONTINUATION {
        wh2::record_progress(c.limits,false);
        return h2_headers(c);
    }
    if parse_error != 0 {
        h2_reset(c,f.error_stream,parse_error as u32);
        return 0;
    }
    if f.kind == wh2::DATA { return h2_data(c,f,raw); }
    if f.kind == wh2::PUSH_PROMISE { return wh2::PROTOCOL_ERROR; }
    if f.kind == wh2::GOAWAY {
        if !c.draining { h2_control(c,wh2::GOAWAY,0,0); }
        return 0;
    }
    if f.kind == wh2::RST_STREAM {
        if f.stream > c.last || f.stream%2 == 0 { return wh2::PROTOCOL_ERROR; }
        let i = h2_index(c,f.stream);
        if i >= 0 { h2_close(c,c.streams[i]); }
        return wh2::record_reset(c.limits,clock_ns());
    }
    let count = wh2::record_control(c.limits);
    if count != 0 { return count; }
    if f.kind == wh2::SETTINGS && !ack { return h2_settings(c,raw); }
    if f.kind == wh2::PING && !ack {
        let _ = wh2::write_frame(c.wire,wh2::PING,wh2::ACK,0,raw[9..]);
    }
    if f.kind == wh2::WINDOW_UPDATE {
        if f.stream == 0 { return wh2::change_window(c.send_window,f.increment); }
        if f.stream > c.last || f.stream%2 == 0 { return wh2::PROTOCOL_ERROR; }
        let i = h2_index(c,f.stream);
        if i >= 0 && wh2::change_window(c.streams[i].send_window,f.increment) != 0 { h2_reset(c,f.stream,3); }
    }
    return 0;
}

fn h2_parse(c: H2Session&, input: u8[>..]&) -> i64 {
    var p: i64 = 0;
    while p < input.len {
        var f = wh2::Frame {};
        let e = wh2::parse_frame(input[p..],c.options.http2.max_frame_size,f);
        if e < 0 { break; }
        if e > 0 && f.error_stream == 0 { return e; }
        let rc = h2_frame(c,f,input[p..p+f.consumed],e);
        if rc != 0 { return rc; }
        p += f.consumed;
    }
    if p > 0 {
        input[..input.len-p].move_from(input[p..]);
        input.resize(input.len-p,0);
    }
    return 0;
}

// A connection owns the socket. Stream children inherit only their private
// channel and the pristine component template. They never write HTTP/2
// frames or read other streams' packets.
fn h2_spawn<Handle>(c: H2Session&, s: H2Stream&) {
    var failure: u8[>..] = [];
    if !acquire_http_slot(c.worker,failure) {
        h2_reject(c,s,500,failure);
        return;
    }
    var channel: u8[4] = [0;4];
    var req = s.request;
    req.exchange.streaming = !s.input_done || req.body.len != 0 || req.trailers.len != 0;
    req.body = HttpBuf {};
    req.trailers = HttpBuf {};
    var job: u8[>..] = [];
    if HTTP_REEXEC {
        job_header(job,STREAM_JOB,c.worker.id,c.worker.digest);
        job_message(job,c.arena,req,HttpBuf {},false,s.deadline,0,0);
    }
    let child = worker_begin(-1,job,channel);
    if child < 0 {
        release_http_slot(c.worker,s.bridge);
        h2_reject(c,s,503,"Service Unavailable");
        return;
    }
    let fd,_ = binary::read_u32le(channel,0);
    if child > 0 {
        s.dispatched = true;
        s.pid = child;
        s.channel = fd;
        return;
    }
    close_file(c.fd);
    close_file(c.worker.channel);
    close_slot_pool(c.worker.shared_pool);
    for other in c.streams { if other.channel >= 0 { close_file(other.channel); } }
    Handle(c.arena,req,fd as i64,s.deadline);
    close_file(fd);
    exit(0);
}

fn h2_poll_fd(poll: u8[>..]&, fd: i64, events: u32) {
    binary::write_u32le(poll,fd as! u32);
    binary::write_u32le(poll,events);
}

fn h2_write(c: H2Session&) -> bool {
    if c.wire.len == c.written { return true; }
    let n = native_send(c.fd,c.wire[c.written..],"");
    if n == -4 || n == -11 { return true; }
    if n <= 0 { return false; }
    c.written += n;
    if c.written == c.wire.len {
        c.wire.clear();
        c.written = 0;
    } else if c.written > 65536 {
        c.wire[..c.wire.len-c.written].move_from(c.wire[c.written..]);
        c.wire.resize(c.wire.len-c.written,0);
        c.written = 0;
    }
    return true;
}

fn h2_run<Handle>(c: H2Session&, initial: const u8[:]) {
    var input: u8[>..] = [];
    input.append(initial);
    var packet: u8[>..] = [];
    packet.resize(69632,0);
    var empty: u8[0] = [];
    var poll: u8[>..] = [];
    var settings: u8[>..] = [];
    var local = c.options.http2;
    let cap = c.arena.max_http_header_bytes;
    if cap < local.max_header_list_size {
        local.max_header_list_size = if cap < 0 { 0 } else { cap as u32 };
    }
    let cfg = wh2::normalized(local);
    c.options.http2 = cfg;
    c.decoder.list_limit = cfg.max_header_list_size;
    wh2::server_settings(settings,cfg);
    let _ = wh2::write_frame(c.wire,wh2::SETTINGS,0,0,settings);
    if cfg.connection_window_size > 65535 {
        h2_control(c,wh2::WINDOW_UPDATE,0,cfg.connection_window_size-65535);
    }
    c.receive_window = cfg.connection_window_size;
    var idle = clock_ns()+c.options.read_timeout_ns;
    var write_until: i64 = -1;
    var parse = initial.len != 0;
    loop {
        if c.worker.failed { break; }
        if parse {
            let code = h2_parse(c,input);
            if code != 0 {
                h2_control(c,wh2::GOAWAY,0,code as u32);
                let _ = h2_write(c);
                break;
            }
            parse = false;
        }
        let now = clock_ns();
        if (c.worker.stop_at >= 0 || c.worker.capped) && !c.draining { h2_control(c,wh2::GOAWAY,0,0); }
        if c.worker.stop_at >= 0 && now >= c.worker.stop_at { break; }
        var i: i64 = 0;
        while i < c.streams.len {
            let s = &c.streams[i];
            if !s.closed {
                if s.pid == 0 && !s.output_done { h2_spawn(c,s,Handle); }
                if !s.input_done && now >= s.deadline { h2_reset(c,s.id,8); }
                if !s.closed { h2_output(c,s); }
            }
            if s.closed {
                c.streams[i] = c.streams[c.streams.len-1];
                c.streams.resize(c.streams.len-1,H2Stream { id: 0, started: 0, send_window: 0, .. });
                idle = now+c.options.keep_alive_ns;
            } else { i += 1; }
        }
        if c.wire.len > 0 {
            if write_until < 0 { write_until = now+c.options.write_timeout_ns; }
            if now >= write_until || !h2_write(c) { break; }
        }
        if c.wire.len == 0 {
            write_until = -1;
            if c.streams.len == 0 && (c.draining || now >= idle) { break; }
        }
        poll.clear();
        let capacity = c.wire.len-c.written < 1048576;
        var events: u32 = if capacity { 1 } else { 0 };
        if c.wire.len > 0 { events |= 4; }
        h2_poll_fd(poll,c.fd,events);
        h2_poll_fd(poll,if c.worker.stop_at < 0 { c.worker.channel } else { -1 },1);
        var wake = now+1000000000;
        if c.streams.len == 0 && c.wire.len == 0 && idle < wake { wake = idle; }
        if c.worker.stop_at >= 0 && c.worker.stop_at < wake { wake = c.worker.stop_at; }
        for s in c.streams {
            if !s.input_done && s.deadline < wake { wake = s.deadline; }
            h2_poll_fd(poll,if capacity && s.pending.len == 0 { s.channel } else { -1 },1);
        }
        let wait = wake-clock_ns();
        let ready = poll_network(poll,if wait > 0 { (wait+999999)/1000000 } else { 0 });
        if ready == -4 { continue; }
        if ready < 0 { break; }
        if poll[14] != 0 {
            let _ = http_admission(c.worker,false);
            if c.worker.failed { break; }
        }
        for j in c.streams.len {
            if poll[22+j*8] == 0 { continue; }
            if !h2_handler_event(c,c.streams[j],packet) { h2_reset(c,c.streams[j].id,2); }
        }
        if (poll[6]&1) != 0 {
            let n = native_recv(c.fd,packet[..16384],empty);
            if n == -4 || n == -11 { continue; }
            if n <= 0 { break; }
            input.append(packet[..n]);
            parse = true;
        } else if (poll[6]&56) != 0 { break; }
    }
    for i in c.streams.len { h2_close(c,c.streams[i]); }
}

fn h2_serve<Handle>(fd: i64, worker: HttpWorker&, options: HttpServerConfig, arena: Preview2&, initial: const u8[:]) {
    var decoder = wh2::Hpack {};
    var encoder = wh2::Hpack {};
    var fields = wh2::Headers {};
    var assembler = wh2::Assembler {};
    var limits = wh2::FrameLimits {};
    var c = H2Session { decoder: decoder, encoder: encoder, fields: fields, assembler: assembler,
        limits: limits, arena: arena, worker: worker, fd: fd, options: options, .. };
    h2_run(c,initial,Handle);
}
