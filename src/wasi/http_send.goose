namespace wwasi;

import std;
import os;
import dictionary;
import wasi.context;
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
    each_header(headers) { k,v =>
        if k == "content-length" {
            if !length && code != 204 && (head || code == 304) {
                format(out,"content-length: ",v,"\r\n");
                length = true;
            }
        } else if k != "transfer-encoding" && k != "connection" { format(out,k,": ",v,"\r\n"); }
    };
    if code != 204 && code != 304 && !length {
        if chunked { out.append("transfer-encoding: chunked\r\n"); }
        else if size >= 0 { format(out,"content-length: ",size,"\r\n"); }
    }
    out.append(if keep { "connection: keep-alive\r\n\r\n" } else { "connection: close\r\n\r\n" });
}

// A blocking flush must reach the client before control returns to the
// handler, even if the handler subsequently blocks on a pollable.
fn http_flush(ctx: Preview2&, key: u64) -> i64 {
    let tx = &ctx.transport;
    if tx.fd < 0 || tx.key != key || tx.head { return 0; }
    if tx.failed { return -32; }
    let m = ctx.messages.get(key);
    if m {
        if m.status == 204 || m.status == 304 { return 0; }
        if m.status < 200 || m.error >= 0 { return -32; }
        var wire: u8[>..] = [];
        if !tx.committed {
            let headers = http_bytes(ctx,m.headers);
            var fixed: i64 = -1;
            var valid = true;
            var trailers = false;
            each_header(headers) { name,value =>
                if name == "content-length" {
                    let n = http_number(http_trim(value),10);
                    if n < 0 || fixed >= 0 { valid = false; }
                    fixed = n;
                }
                if name == "trailer" { trailers = true; }
            };
            if !valid { m.error = 35; return -22; }
            tx.fixed = if trailers && !tx.old { -1 } else { fixed };
            tx.keep = tx.keep && http_persistent(headers,tx.old);
            http_response_head(wire,m.status,headers,false,tx.keep,tx.fixed,!tx.old && tx.fixed < 0);
        }
        let body = http_bytes(ctx,m.body);
        if tx.fixed >= 0 && body.len > tx.fixed-tx.written { m.error = 35; return -27; }
        if !tx.old && tx.fixed < 0 { http_chunk_data(wire,body); }
        else { wire.append(body); }
        let deadline = clock_ns()+tx.timeout_ns;
        var pos: i64 = 0;
        tx.committed = true;
        while pos < wire.len {
            if clock_ns() >= deadline { tx.failed = true; return -110; }
            let n = native_send(tx.fd,wire[pos..],"");
            if n == -4 { continue; }
            if n == -11 { let _ = wait_socket(tx.fd,4,10); continue; }
            if n <= 0 { tx.failed = true; return -32; }
            pos += n;
        }
        tx.written += m.body.len;
        m.body.len = 0;
        return 0;
    }
    return -9;
}
