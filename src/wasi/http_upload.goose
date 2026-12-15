namespace wwasi;

import os;
import wasi.context;
import wasi.h2_transport;
import wasi.http_fields;
import wasi.http_send;
import wasi.http_wire;
import wasi.native;
import wasi.socket_io;

// Advance a live request to the next readable byte, EOF or failure. A
// subscribed pollable uses the same decoder as a blocking stream read.
// Consume only one receive buffer at a time. When the guest requests
// trailers, skip unread content but still validate every chunk and field.
fn http_upload(ctx: Preview2&, m: HttpMessage&, blocking: bool) -> bool {
    if ctx.transport.h2 { return h2_read_upload(ctx,m,blocking); }
    var data: u8[8192] = [0;8192];
    var empty: u8[0] = [];
    let tx = &ctx.transport;
    var code: i64 = -1;
    loop {
        if m.exchange.discard { m.pos = m.body.len; }
        if m.pos < m.body.len || !tx.reading { return true; }
        m.exchange.consumed += m.body.len;
        m.body.len = 0;
        m.pos = 0;
        // A client may wait for a flushed response chunk before sending
        // the next request bytes. Service both directions on this fd.
        let writing = blocking && tx.key != 0 && !http_output_ready(ctx,tx.key);
        let deadline = io_deadline(ctx,tx.read_deadline);
        let n = native_recv(tx.fd,data,empty);
        if n == -4 { continue; }
        if n == -11 {
            let now = clock_ns();
            if now >= deadline { code = 9; break; }
            if !blocking { return false; }
            let left = (if writing && tx.write_deadline < deadline { tx.write_deadline } else { deadline })-now;
            if left <= 0 { continue; }
            let rc = wait_socket(tx.fd,if writing { 5 } else { 1 },if left > 1000000000 { 1000 } else { (left+999999)/1000000 });
            if rc < 0 && rc != -4 { code = 35; break; }
            continue;
        }
        if n == 0 { code = 25; break; }
        if n < 0 { code = if n == -104 || n == -103 || n == -32 { 7 } else { 38 }; break; }
        var used: i64 = 0;
        code = http_feed(ctx,m,data[..n],used);
        tx.wire_in += used;
        if code == -2 {
            if used < n { http_put(ctx,tx.pending,data[used..n]); }
            if m.exchange.discard { m.pos = m.body.len; }
            tx.reading = false;
            return true;
        }
        if code >= 0 { break; }
    }
    http_failure(ctx,m,code);
    tx.read_error = code;
    tx.reading = false;
    return true;
}
