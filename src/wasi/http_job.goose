namespace wwasi;

import std;
import binary;
import wasi.context;
import wasi.http_arena;
import wasi.http_backend;

let LISTENER_JOB: u8 = 1;
let HANDLER_JOB: u8 = 2;
let CONNECTION_JOB: u8 = 3;
let STREAM_JOB: u8 = 4;
let JOB_HEADER: i64 = 41;

fn job_header(out: u8[>..]&, kind: u8, id: i64, digest: const u8[:]) {
    out.push(kind);
    binary::write_i64le(out,id);
    out.append(digest);
}

// Only transfer the parsed request and parser state. A worker reconstructs
// its own arena and never receives pointers or handles into a parent Store.
fn job_message(out: u8[>..]&, ctx: const Preview2&, req: HttpMessage, pending: HttpBuf,
    keep: bool, deadline: i64, received: i64, sent: i64) {
    let ex = req.exchange;
    let flags: bool[6] = [keep,ex.http10,ex.incoming,ex.streaming,ex.chunked,ex.secure];
    for flag in flags { out.push(if flag { 1 } else { 0 }); }
    let counts: i64[8] = [deadline,received,sent,ex.framing,ex.remaining,ex.count,ex.total,ex.interim];
    for n in counts { binary::write_i64le(out,n); }
    let fields: HttpBuf[9] = [req.method,req.path,req.scheme,req.authority,req.headers,
        req.body,req.trailers,ex.line,pending];
    for field in fields {
        binary::write_u32le(out,field.len as u32);
        out.append(http_bytes(ctx,field));
    }
}

fn job_decode(data: const u8[:], ctx: Preview2&, req: HttpMessage&, pending: HttpBuf&,
    keep: bool&, deadline: i64&, received: i64&, sent: i64&) -> bool {
    if data.len < 70 { return false; }
    keep = data[0] != 0;
    req.exchange.http10 = data[1] != 0;
    req.exchange.incoming = data[2] != 0;
    req.exchange.streaming = data[3] != 0;
    req.exchange.chunked = data[4] != 0;
    req.exchange.secure = data[5] != 0;
    deadline = binary::u64le(data,6) as! i64;
    received = binary::u64le(data,14) as! i64;
    sent = binary::u64le(data,22) as! i64;
    req.exchange.framing = binary::u64le(data,30) as! i64;
    req.exchange.remaining = binary::u64le(data,38) as! i64;
    req.exchange.count = binary::u64le(data,46) as! i64;
    req.exchange.total = binary::u64le(data,54) as! i64;
    req.exchange.interim = binary::u64le(data,62) as! i64;
    var fields: HttpBuf[9] = [HttpBuf {};9];
    var pos: i64 = 70;
    for i in fields.len {
        if data.len-pos < 4 { return false; }
        let n = binary::u32le(data,pos) as i64;
        pos += 4;
        if n > data.len-pos { return false; }
        http_put(ctx,fields[i],data[pos..pos+n]);
        pos += n;
    }
    req.method = fields[0];
    req.path = fields[1];
    req.scheme = fields[2];
    req.authority = fields[3];
    req.headers = fields[4];
    req.body = fields[5];
    req.trailers = fields[6];
    req.exchange.line = fields[7];
    pending = fields[8];
    return pos == data.len;
}
