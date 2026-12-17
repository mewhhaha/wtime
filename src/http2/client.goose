namespace wh2;

import binary;
import http2.frame;
import http2.headers;
import http2.hpack;
import http2.huffman;

// The transport drains wire in order and feeds complete or partial input
// to client_receive. Response fields and DATA borrow a single poll turn.
// Only release stream credit after the application has consumed the bytes.
struct ClientStream {
    id: u32,
    send_window: i64,
    receive_window: i64 = 65535,
    sent: bool = false,
    received: bool = false,
    head: bool = false,
    status: u16 = 0,
    request_length: bool = false,
    to_send: u64 = 0,
    response_length: bool = false,
    remaining: u64 = 0,
    deadline: i64 = 0,
}

root struct Client {
    encoder: Hpack&,
    decoder: Hpack&,
    fields: Headers&,
    assembler: Assembler&,
    limits: FrameLimits&,
    streams: ClientStream[>..<] = [],
    wire: u8[>..] = [],
    encoded: u8[>..] = [],
    opened: bool = false,
    settings: bool = false,
    draining: bool = false,
    failure: i64 = 0,
    last: u32 = 0,
    peer_last: u32 = 0x7fffffff,
    peer_streams: i64 = 0x7fffffff,
    initial: i64 = 65535,
    receive_initial: i64 = 65535,
    send_window: i64 = 65535,
    max_frame: i64 = 16384,
    receive_frame: i64 = 16384,
    max_headers: i64 = 65536,
}

enum ClientEventKind { None, Response, Trailers, Data, Reset, Timeout, Drain, Pong, Writable }

struct ClientEvent {
    kind: ClientEventKind = ClientEventKind.None,
    id: u32 = 0,
    status: u16 = 0,
    code: u32 = 0,
    start: i64 = 0,
    end: i64 = 0,
    finish: bool = false,
}

fn client_start(c: Client&, receive_initial: i64 = 65535, connection: i64 = 65535, maximum: i64 = 16384) -> bool {
    if c.opened || maximum < 16384 || maximum > 16777215 || receive_initial <= 0 || receive_initial > 0x7fffffff ||
       connection < 65535 || connection > 0x7fffffff { return false; }
    c.receive_frame = maximum;
    c.receive_initial = receive_initial;
    c.opened = true;
    c.wire.append(PREFACE);
    // Disable server push. Each request owns an odd-numbered stream.
    var settings: u8[>..] = [];
    binary::write_u16be(settings,2);
    binary::write_u32be(settings,0);
    binary::write_u16be(settings,4);
    binary::write_u32be(settings,receive_initial as u32);
    binary::write_u16be(settings,5);
    binary::write_u32be(settings,maximum as u32);
    let _ = write_frame(c.wire,SETTINGS,0,0,settings);
    if connection > 65535 { client_control(c,WINDOW_UPDATE,0,(connection-65535) as u32); }
    return true;
}

fn client_index(c: const Client&, id: u32) -> i64 {
    for i in c.streams.len { if c.streams[i].id == id { return i; } }
    return -1;
}

fn client_remove(c: Client&, i: i64) {
    let last = c.streams.pop();
    if i < c.streams.len { c.streams[i] = last; }
}

fn client_control(c: Client&, kind: u8, id: u32, code: u32) {
    var payload: u8[>..] = [];
    if kind == GOAWAY {
        c.draining = true;
        binary::write_u32be(payload,0);
    }
    binary::write_u32be(payload,code);
    let _ = write_frame(c.wire,kind,0,id,payload);
}

fn client_cancel(c: Client&, id: u32) -> bool {
    let i = client_index(c,id);
    if i < 0 { return false; }
    client_control(c,RST_STREAM,id,8);
    client_remove(c,i);
    return true;
}

// The poller arms this deadline even when unrelated sockets are active.
fn client_deadline(c: const Client&) -> i64 {
    var until: i64 = 0;
    for s in c.streams {
        if s.deadline != 0 && (until == 0 || s.deadline < until) { until = s.deadline; }
    }
    return until;
}

// Call until false after a GOAWAY or timer wake. Preserve lower-numbered
// streams through a graceful drain. Never retry a request in the driver.
fn client_expire(c: Client&, now: i64, e: ClientEvent&) -> bool {
    for i in c.streams.len {
        let s = c.streams[i];
        if s.id > c.peer_last || c.failure != 0 {
            e = ClientEvent { kind: ClientEventKind.Reset, id: s.id, code: if c.failure != 0 { c.failure as u32 } else { 7 }, .. };
            client_remove(c,i);
            return true;
        }
        if s.deadline != 0 && now >= s.deadline {
            e = ClientEvent { kind: ClientEventKind.Timeout, id: s.id, code: 8, .. };
            return client_cancel(c,s.id);
        }
    }
    return false;
}

fn client_headers(c: Client&, id: u32, h: const Headers&, finish: bool) -> bool {
    if h.bytes.len + 32*h.fields.len > c.max_headers || c.wire.len > 131072 { return false; }
    c.encoded.clear();
    encode_block(c.encoder,h,c.encoded);
    return write_headers(c.wire,id,c.encoded,finish,c.max_frame);
}

fn client_open(c: Client&, h: const Headers&, finish: bool, deadline: i64 = 0) -> u32 {
    if !c.opened || c.draining || c.last >= 0x7fffffff || c.streams.len >= c.peer_streams || c.streams.len >= 1024 { return 0; }
    var head = Head {};
    if !validate_headers(h,MessageKind.Request,finish,head) { return 0; }
    let id: u32 = if c.last == 0 { 1 } else { c.last+2 };
    if !client_headers(c,id,h,finish) { return 0; }
    c.last = id;
    c.streams.push(ClientStream { id: id, send_window: c.initial, receive_window: c.receive_initial, sent: finish,
        head: field_value(h,head.method) == "HEAD",
        request_length: head.has_length, to_send: head.length, deadline: deadline, .. });
    return id;
}

// Queue at most one frame so the caller can rotate between producers.
// Zero with nonempty input indicates backpressure. A short write never
// emits END_STREAM. Empty final writes are legal even with no credit.
fn client_send(c: Client&, id: u32, data: const u8[:], finish: bool) -> i64 {
    let i = client_index(c,id);
    if i < 0 || c.streams[i].sent || id > c.peer_last || c.failure != 0 { return -1; }
    let s = c.streams[i];
    if s.request_length && ((data.len as u64) > s.to_send || (finish && data.len != s.to_send)) { return -1; }
    if c.wire.len > 131072 { return if data.len == 0 { -1 } else { 0 }; }
    var n = data.len;
    if n > c.max_frame { n = c.max_frame; }
    if n > c.send_window { n = c.send_window; }
    if n > s.send_window { n = s.send_window; }
    if n <= 0 {
        if data.len > 0 || !finish { return 0; }
        n = 0;
    }
    let done = n == data.len && finish;
    let _ = write_frame(c.wire,DATA,if done { END_STREAM } else { 0 },id,data[..n]);
    c.send_window -= n;
    c.streams[i].send_window -= n;
    if s.request_length { c.streams[i].to_send -= n as u64; }
    c.streams[i].sent = done;
    if done && s.received { client_remove(c,i); }
    record_progress(c.limits,true);
    return n;
}

fn client_trailers(c: Client&, id: u32, h: const Headers&) -> bool {
    let i = client_index(c,id);
    if i < 0 || c.streams[i].sent || c.streams[i].to_send != 0 || id > c.peer_last || c.failure != 0 { return false; }
    var head = Head {};
    if !validate_headers(h,MessageKind.Trailers,true,head) || !client_headers(c,id,h,true) { return false; }
    c.streams[i].sent = true;
    if c.streams[i].received { client_remove(c,i); }
    return true;
}

fn client_release(c: Client&, id: u32, n: i64) -> bool {
    let i = client_index(c,id);
    if i < 0 || c.streams[i].received || n <= 0 || n > c.receive_initial-c.streams[i].receive_window { return false; }
    c.streams[i].receive_window += n;
    client_control(c,WINDOW_UPDATE,id,n as u32);
    return true;
}

fn client_settings(c: Client&, raw: const u8[:], e: ClientEvent&) -> i64 {
    for j in (raw.len-9)/6 {
        let id = binary::u16be(raw,9+6*j);
        let value = binary::u32be(raw,11+6*j) as i64;
        if id == 1 { set_encoder_capacity(c.encoder,if value > 4096 { 4096 } else { value }); }
        else if id == 2 { return PROTOCOL_ERROR; }
        else if id == 3 { c.peer_streams = value; }
        else if id == 4 {
            for i in c.streams.len {
                let err = change_window(c.streams[i].send_window,value-c.initial);
                if err != 0 { return err; }
            }
            c.initial = value;
        } else if id == 5 { c.max_frame = value; }
        else if id == 6 { c.max_headers = if value > 65536 { 65536 } else { value }; }
    }
    c.settings = true;
    let _ = write_frame(c.wire,SETTINGS,ACK,0,"");
    e.kind = ClientEventKind.Writable;
    return 0;
}

fn client_reset(c: Client&, id: u32, code: u32, e: ClientEvent&) -> i64 {
    client_control(c,RST_STREAM,id,code);
    let i = client_index(c,id);
    if i >= 0 {
        client_remove(c,i);
        e = ClientEvent { kind: ClientEventKind.Reset, id: id, code: code, .. };
    }
    return 0;
}

fn client_response(c: Client&, i: i64, data: bool, f: Frame, e: ClientEvent&) -> i64 {
    var s = c.streams[i];
    let id = s.id;
    if s.received { return client_reset(c,id,5,e); }
    e.id = id;
    if data {
        let n = f.end-f.start;
        let size = f.consumed-9;
        if s.receive_window < size { return client_reset(c,id,3,e); }
        if s.status == 0 || s.head || s.status == 204 || s.status == 304 ||
           (s.response_length && (n as u64) > s.remaining) { return client_reset(c,id,1,e); }
        if s.response_length { s.remaining -= n as u64; }
        e.kind = ClientEventKind.Data;
        e.start = f.start;
        e.end = f.end;
        e.finish = (f.flags & END_STREAM) != 0;
        s.receive_window -= n;
        // Padding doesn't belong to the application. Return it immediately.
        if size > n && !e.finish { client_control(c,WINDOW_UPDATE,id,(size-n) as u32); }
    } else {
        let trailers = s.status != 0;
        let kind = if trailers { MessageKind.Trailers } else { MessageKind.Response };
        e.finish = c.assembler.finish;
        var head = Head {};
        if c.assembler.rejected || !validate_headers(c.fields,kind,e.finish,head) {
            return client_reset(c,id,1,e);
        }
        if trailers {
            if !e.finish || head.has_length { return client_reset(c,id,1,e); }
            e.kind = ClientEventKind.Trailers;
        } else {
            e.kind = ClientEventKind.Response;
            e.status = head.status;
            if head.status < 200 {
                if e.finish || head.has_length { return client_reset(c,id,1,e); }
                return record_control(c.limits);
            }
            if head.status == 204 && head.has_length { return client_reset(c,id,1,e); }
            s.status = head.status;
            s.response_length = head.has_length && !s.head && head.status != 304;
            if s.response_length { s.remaining = head.length; }
        }
    }
    if e.finish && s.remaining != 0 { return client_reset(c,id,1,e); }
    if !data || e.finish || f.end != f.start { record_progress(c.limits,false); }
    else if record_empty(c.limits) != 0 { return ENHANCE_YOUR_CALM; }
    s.received = e.finish;
    if s.received && s.sent { client_remove(c,i); }
    else { c.streams[i] = s; }
    return 0;
}

fn client_frame(c: Client&, raw: const u8[:], f: Frame, err: i64, now: i64, e: ClientEvent&) -> i64 {
    let k = f.kind;
    let id = f.stream;
    if !c.settings && (k != SETTINGS || (f.flags & ACK) != 0) { return PROTOCOL_ERROR; }
    if k == PUSH_PROMISE { return PROTOCOL_ERROR; }
    let a = assemble(c.assembler,f,raw);
    if a < 0 { return 0; }
    if a > 0 { return a; }
    if k == HEADERS || k == CONTINUATION {
        // Even a cancelled stream can insert entries used by siblings.
        let rc = decode_block(c.decoder,c.assembler.bytes,c.fields);
        if rc != 0 { return rc; }
    } else if k != DATA && record_control(c.limits) != 0 { return ENHANCE_YOUR_CALM; }
    if err > 0 { return client_reset(c,id,err as u32,e); }
    if k == SETTINGS {
        if (f.flags & ACK) != 0 { return 0; }
        return client_settings(c,raw,e);
    }
    if k == PING {
        if (f.flags & ACK) != 0 { e = ClientEvent { kind: ClientEventKind.Pong, start: f.start, end: f.end, .. }; }
        else { let _ = write_frame(c.wire,PING,ACK,0,raw[f.start..f.end]); }
        return 0;
    }
    if k == GOAWAY {
        if f.last > c.peer_last { return PROTOCOL_ERROR; }
        c.draining = true;
        c.peer_last = f.last;
        e = ClientEvent { kind: ClientEventKind.Drain, id: f.last, code: f.code, .. };
        return 0;
    }
    if k == WINDOW_UPDATE && id == 0 {
        e.kind = ClientEventKind.Writable;
        return change_window(c.send_window,f.increment);
    }
    if k == PRIORITY || k > CONTINUATION { return 0; }
    if id%2 == 0 || id > c.last { return PROTOCOL_ERROR; }
    let i = client_index(c,id);
    if k == RST_STREAM {
        if record_reset(c.limits,now) != 0 { return ENHANCE_YOUR_CALM; }
        if i >= 0 {
            // A server can stop an unfinished upload after replying.
            if !c.streams[i].received || f.code != 0 {
                e = ClientEvent { kind: ClientEventKind.Reset, id: id, code: f.code, .. };
            }
            client_remove(c,i);
        }
        return 0;
    }
    if k == WINDOW_UPDATE {
        if i < 0 { return 0; }
        if change_window(c.streams[i].send_window,f.increment) != 0 { return client_reset(c,id,3,e); }
        e = ClientEvent { kind: ClientEventKind.Writable, id: id, .. };
        return 0;
    }
    // Return connection credit independently of stream backpressure.
    // The consumer holds at most one stream window of outstanding DATA per slot.
    if k == DATA && f.consumed > 9 { client_control(c,WINDOW_UPDATE,0,(f.consumed-9) as u32); }
    if i < 0 || id > c.peer_last { return record_control(c.limits); }
    return client_response(c,i,k == DATA,f,e);
}

// Return bytes consumed, zero for partial input, or -1 on connection
// failure. Flush GOAWAY before closing and notify all outstanding callers.
fn client_receive(c: Client&, raw: const u8[:], now: i64, e: ClientEvent&) -> i64 {
    e = ClientEvent {};
    if c.failure != 0 || !c.opened { return -1; }
    var f = Frame {};
    let err = parse_frame(raw,c.receive_frame,f);
    if err < 0 { return 0; }
    var rc = err;
    if err == 0 || f.error_stream != 0 { rc = client_frame(c,raw[..f.consumed],f,err,now,e); }
    if rc == 0 { return f.consumed; }
    c.failure = rc;
    client_control(c,GOAWAY,0,rc as u32);
    return -1;
}
