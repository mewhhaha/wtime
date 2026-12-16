namespace wwasi;

import std;
import binary;
import http2.hpack;
import http2.frame;
import http2.client;
import wasi.h2_client;
import wasi.http_arena;
import wasi.context;
import wasi.filesystem;
import wasi.tls;

fn https_busy(ctx: const Preview2&, slot: i64) -> bool {
    // Also count requests waiting for SETTINGS_MAX_CONCURRENT_STREAMS.
    return ctx.https[slot].users != 0;
}

fn https_shutdown(ctx: Preview2&, slot: i64) {
    var origin = ctx.https[slot];
    if origin.fd < 0 { return; }
    tls_close(origin.tls,origin.failure == 0);
    close_file(origin.fd);
    for buf in [origin.input,origin.wire,origin.partial_headers,origin.resets,origin.encoder.entries,origin.decoder.entries] {
        free_http_block(ctx,buf);
    }
    ctx.https[slot] = HttpsOrigin {};
}

// A reset or credit update can be the last frame on the connection.
// Do not wait for an unrelated future to start before trying to send it.
// Keep the original write prefix intact across WANT_READ/WANT_WRITE.
fn https_flush_control(ctx: Preview2&, slot: i64) {
    let o = &ctx.https[slot];
    while o.failure == 0 && o.wire.len > 0 {
        if o.retry == 0 { o.retry = o.wire.len; }
        let n = tls_write(o.tls,http_bytes(ctx,o.wire)[..o.retry]);
        if n == -11 { return; }
        if n <= 0 { o.failure = 2; return; }
        o.retry = 0;
        o.wire.len -= n;
        let pos = o.wire.start;
        if o.wire.len > 0 { ctx.http_pool[pos..pos+o.wire.len].move_from(ctx.http_pool[pos+n..pos+n+o.wire.len]); }
    }
}

// A cancelled future owns one stream, never the whole connection.
fn https_forget(ctx: Preview2&, ex: const HttpExchange&) {
    ctx.https[ex.h2_slot].users -= 1;
    if ex.h2_id == 0 { return; }
    for i in ctx.https_live.len {
        let stream = ctx.https_live[i];
        if stream.slot != ex.h2_slot || stream.id != ex.h2_id { continue; }
        if stream.active {
            var rst: u8[>..] = [];
            let _ = wh2::write_frame(rst,wh2::RST_STREAM,0,stream.id,"\x00\x00\x00\x08");
            http_put(ctx,ctx.https[stream.slot].wire,rst,true);
        }
        ctx.https_live[i] = ctx.https_live[ctx.https_live.len-1];
        let _ = ctx.https_live.pop();
        https_flush_control(ctx,ex.h2_slot);
        return;
    }
}

// Goose root objects are local owners. Preserve only live HPACK entries
// and incomplete bytes across poll calls. Never retain a decoded field
// or a reference to a caller's response arena.
fn https_load_table(ctx: const Preview2&, source: HttpsTable, h: wh2::Hpack&) {
    h.maximum = source.maximum;
    h.capacity = source.capacity;
    h.required = source.required;
    h.pending_min = source.pending_min;
    let data = http_bytes(ctx,source.entries);
    var pos: i64 = 0;
    while pos < data.len {
        let name = binary::u32le(data,pos) as i64;
        let size = binary::u32le(data,pos+4) as i64;
        pos += 8;
        let at = h.bytes.len;
        h.bytes.append(data[pos..pos+size]);
        h.fields.push(wh2::Field { start: at, split: at+name, end: at+size });
        h.size += size+32;
        pos += size;
    }
}

fn https_store_table(ctx: Preview2&, dest: HttpsTable&, h: const wh2::Hpack&) {
    dest.maximum = h.maximum;
    dest.capacity = h.capacity;
    dest.required = h.required;
    dest.pending_min = h.pending_min;
    var data: u8[>..] = [];
    for i in h.first..h.fields.len {
        let f = h.fields[i];
        binary::write_u32le(data,(f.split-f.start) as u32);
        binary::write_u32le(data,(f.end-f.start) as u32);
        data.append(h.bytes[f.start..f.end]);
    }
    http_put(ctx,dest.entries,data);
}

fn https_load(ctx: const Preview2&, slot: i64, io: H2ClientSocket&) {
    let o = &ctx.https[slot];
    let c = &io.client;
    io.authority.append(o.authority);
    io.tls = o.tls;
    if !o.opened { let _ = wh2::client_start(c,65535,1048576); return; }
    io.input.append(http_bytes(ctx,o.input));
    c.wire.append(http_bytes(ctx,o.wire));
    c.assembler.bytes.append(http_bytes(ctx,o.partial_headers));
    let resets = http_bytes(ctx,o.resets);
    for i in resets.len/8 {
        let t,_ = binary::read_i64le(resets,i*8);
        c.limits.resets.push(t);
    }
    https_load_table(ctx,o.encoder,c.encoder);
    https_load_table(ctx,o.decoder,c.decoder);
    for stream in ctx.https_live {
        if stream.slot != slot { continue; }
        io.replies.push(H2Exchange { key: stream.key, id: stream.id });
        if stream.active { c.streams.push(stream.state); }
    }
    io.closed = o.failure != 0;
    io.retry = o.retry;
    c.opened = true;
    c.settings = o.settings;
    c.draining = o.draining;
    c.failure = o.failure;
    c.last = o.last;
    c.peer_last = o.peer_last;
    c.peer_streams = o.peer_streams;
    c.initial = o.initial;
    c.send_window = o.send_window;
    c.max_frame = o.max_frame;
    c.max_headers = o.max_headers;
    c.assembler.continuations = o.continuations;
    c.assembler.pending = o.pending;
    c.assembler.stream = o.stream;
    c.assembler.finish = o.finish;
    c.assembler.rejected = o.rejected;
    c.limits.empty_data = o.empty_data;
    c.limits.control = o.control;
}

fn https_store(ctx: Preview2&, slot: i64, io: const H2ClientSocket&) {
    let o = &ctx.https[slot];
    let c = &io.client;
    o.tls = io.tls;
    o.last_use = io.last_use;
    o.retry = if io.retry > 0 { io.retry-io.written } else { 0 };
    o.opened = true;
    o.settings = c.settings;
    o.draining = c.draining;
    o.failure = c.failure;
    o.last = c.last;
    o.peer_last = c.peer_last;
    o.peer_streams = c.peer_streams;
    o.initial = c.initial;
    o.send_window = c.send_window;
    o.max_frame = c.max_frame;
    o.max_headers = c.max_headers;
    o.continuations = c.assembler.continuations;
    o.pending = c.assembler.pending;
    o.stream = c.assembler.stream;
    o.finish = c.assembler.finish;
    o.rejected = c.assembler.rejected;
    o.empty_data = c.limits.empty_data;
    o.control = c.limits.control;
    http_put(ctx,o.input,io.input[io.offset..]);
    http_put(ctx,o.wire,c.wire[io.written..]);
    o.partial_headers.len = 0;
    if o.pending { http_put(ctx,o.partial_headers,c.assembler.bytes); }
    var resets: u8[>..] = [];
    for i in c.limits.first..c.limits.resets.len { binary::write_i64le(resets,c.limits.resets[i]); }
    http_put(ctx,o.resets,resets);
    https_store_table(ctx,o.encoder,c.encoder);
    https_store_table(ctx,o.decoder,c.decoder);
    var n: i64 = 0;
    for stream in ctx.https_live {
        if stream.slot != slot { ctx.https_live[n] = stream; n += 1; }
    }
    while ctx.https_live.len > n { let _ = ctx.https_live.pop(); }
    for reply in io.replies {
        let idx = wh2::client_index(c,reply.id);
        var item = HttpsStream { slot: slot, id: reply.id, key: reply.key, active: idx >= 0, .. };
        if idx >= 0 { item.state = c.streams[idx]; }
        ctx.https_live.push(item);
    }
}
