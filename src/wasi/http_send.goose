namespace wwasi;

import std;
import os;
import dictionary;
import wasi.context;
import wasi.h2_transport;
import wasi.http_fields;
import wasi.http_wire;
import wasi.native;
import wasi.socket_io;

fn http_reason(status: u64) -> const u8[:] {
    match status {
        200 => "OK", 201 => "Created", 204 => "No Content", 301 => "Moved Permanently", 302 => "Found",
        304 => "Not Modified", 400 => "Bad Request", 401 => "Unauthorized", 403 => "Forbidden",
        404 => "Not Found", 405 => "Method Not Allowed", 413 => "Payload Too Large", 417 => "Expectation Failed",
        500 => "Internal Server Error", 502 => "Bad Gateway", 503 => "Service Unavailable", _ => "Status",
    }
}

fn http_response_head(out: u8[>..]&, code: u64, headers: const u8[:], head: bool,
    keep: bool, size: i64, chunked: bool) {
    format(out,"HTTP/1.1 ",code," ",http_reason(code),"\r\n");
    var length = false;
    var hp: i64 = 0;
    while hp < headers.len {
        let ne, ve = header_bounds(headers, hp);
        let k = headers[hp..ne];
        let v = headers[ne+1..ve];
        hp = ve + 1;
        if k == "content-length" {
            if !length && code != 204 && (head || code == 304) {
                format(out,"content-length: ",v,"\r\n");
                length = true;
            }
        } else if k != "transfer-encoding" && k != "connection" { format(out,k,": ",v,"\r\n"); }
    }
    if code != 204 && code != 304 && !length {
        if chunked { out.append("transfer-encoding: chunked\r\n"); }
        else if size >= 0 { format(out,"content-length: ",size,"\r\n"); }
    }
    out.append(if keep { "connection: keep-alive\r\n\r\n" } else { "connection: close\r\n\r\n" });
}

// A flush request invalidates the current permit. Coalesce repeated
// requests until a poll or check-write advances the response. A handler
// that finishes immediately can still send one fixed-length response.
fn http_request_flush(ctx: Preview2&, key: u64) -> i64 {
    let tx = &ctx.transport;
    if tx.fd < 0 || tx.key != key || tx.head || tx.h2 { return 0; }
    if tx.failed { return -32; }
    let m = ctx.messages.get(key);
    if m {
        if m.body.len > 0 && !tx.flush_requested && m.status != 204 && m.status != 304 {
            tx.flush_requested = true;
            tx.write_deadline = io_deadline(ctx,clock_ns()+tx.timeout_ns);
        }
    }
    return 0;
}

fn http_drain(ctx: Preview2&, blocking: bool) -> i64 {
    let tx = &ctx.transport;
    if tx.failed { return -32; }
    if tx.outgoing.len == 0 { return 0; }
    let rc = http_send_from(tx.fd,http_bytes(ctx,tx.outgoing),tx.write_deadline,tx.wire_out,tx.sent,blocking);
    if rc == -11 { return rc; }
    if rc < 0 { tx.failed = true; }
    tx.outgoing.len = 0;
    tx.sent = 0;
    return rc;
}

fn http_output_ready(ctx: Preview2&, key: u64) -> bool {
    let tx = &ctx.transport;
    if tx.fd < 0 || tx.key != key || tx.head || tx.h2 || tx.failed { return true; }
    if tx.outgoing.len != 0 { return http_drain(ctx,false) != -11; }
    let m = ctx.messages.get(key);
    if m {
        if m.finished || m.error >= 0 { return true; }
        if m.body.len >= 65536 && !tx.flush_requested { let _ = http_request_flush(ctx,key); }
    }
    if tx.flush_requested { return http_flush(ctx,key,false) != -11; }
    return true;
}

// Keep at most one partially sent frame. The next blocking operation
// must finish it before starting another frame on this connection.
fn http_flush(ctx: Preview2&, key: u64, blocking: bool = true) -> i64 {
    let tx = &ctx.transport;
    if tx.fd < 0 || tx.key != key || tx.head { return 0; }
    let pending = http_drain(ctx,blocking);
    if pending != 0 { return pending; }
    let m = ctx.messages.get(key);
    if m {
        if m.status == 204 || m.status == 304 { return 0; }
        if m.status < 200 || m.error >= 0 { return -32; }
        if tx.h2 {
            if !h2_publish(tx,m.status,http_bytes(ctx,m.headers),http_bytes(ctx,m.body),"",false) {
                tx.failed = true;
                return -32;
            }
            m.body.len = 0;
            return 0;
        }
        var wire: u8[>..] = [];
        if !tx.committed {
            let headers = http_bytes(ctx,m.headers);
            var fixed: i64 = -1;
            var valid = true;
            var trailers = false;
            var hp: i64 = 0;
            while hp < headers.len {
                let ne, ve = header_bounds(headers, hp);
                let name = headers[hp..ne];
                let value = headers[ne+1..ve];
                hp = ve + 1;
                if name == "content-length" {
                    let n = http_number(http_trim(value),10);
                    if n < 0 || fixed >= 0 { valid = false; }
                    fixed = n;
                }
                if name == "trailer" { trailers = true; }
            }
            if !valid { m.error = 35; return -22; }
            tx.fixed = if trailers && !tx.old { -1 } else { fixed };
            tx.keep = tx.keep && http_persistent(headers,tx.old);
            http_response_head(wire,m.status,headers,false,tx.keep,tx.fixed,!tx.old && tx.fixed < 0);
        }
        let body = http_bytes(ctx,m.body);
        if tx.fixed >= 0 && body.len > tx.fixed-tx.written { m.error = 35; return -27; }
        if !tx.old && tx.fixed < 0 { http_chunk_data(wire,body); }
        else { wire.append(body); }
        tx.status = m.status;
        tx.committed = true;
        if !tx.flush_requested { tx.write_deadline = io_deadline(ctx,clock_ns()+tx.timeout_ns); }
        tx.flush_requested = false;
        tx.written += m.body.len;
        m.body.len = 0;
        if !blocking {
            http_put(ctx,tx.outgoing,wire);
            return http_drain(ctx,false);
        }
        let rc = http_send_until(tx.fd,wire,tx.write_deadline,tx.wire_out);
        if rc < 0 { tx.failed = true; }
        return rc;
    }
    return -9;
}

fn http_send_until(fd: i64, data: const u8[:], deadline: i64, sent: i64&) -> i64 {
    var pos: i64 = 0;
    return http_send_from(fd,data,deadline,sent,pos,true);
}

fn http_send_from(fd: i64, data: const u8[:], deadline: i64, sent: i64&, pos: i64&, blocking: bool) -> i64 {
    while pos < data.len {
        if clock_ns() >= deadline { return -110; }
        let n = native_send(fd,data[pos..],"");
        if n == -4 { continue; }
        if n == -11 {
            if !blocking { return n; }
            let _ = wait_socket(fd,4,10);
            continue;
        }
        if n <= 0 { return -32; }
        pos += n;
        sent += n;
    }
    return 0;
}

// A finished response can precede the end of the request. Keep the
// descriptor live for the handler's subsequent input and trailer reads.
fn http_early_reply(ctx: Preview2&, key: u64) {
    let tx = &ctx.transport;
    if !tx.reading || tx.key != key || tx.committed || tx.read_error >= 0 { return; }
    let m = ctx.messages.get(key);
    if m {
        if !m.finished || m.error >= 0 || m.status < 200 { return; }
        let headers = http_bytes(ctx,m.headers);
        if tx.h2 {
            tx.failed = !h2_publish(tx,m.status,headers,http_bytes(ctx,m.body),http_bytes(ctx,m.trailers),true);
            return;
        }
        let chunked = !tx.head && !tx.old && m.trailers.len > 0;
        tx.keep = tx.keep && http_persistent(headers,tx.old);
        var wire: u8[>..] = [];
        http_response_head(wire,m.status,headers,tx.head,tx.keep,m.body.len,chunked);
        if !tx.head && m.status != 204 && m.status != 304 {
            if chunked { http_chunk(wire,http_bytes(ctx,m.body),http_bytes(ctx,m.trailers)); }
            else { wire.append(http_bytes(ctx,m.body)); }
        }
        tx.status = m.status;
        tx.committed = true;
        tx.complete = true;
        tx.failed = http_send_until(tx.fd,wire,io_deadline(ctx,clock_ns()+tx.timeout_ns),tx.wire_out) < 0;
    }
}
