namespace wwasi;

import std;
import os;
import decode.reader;
import wasi.context;
import wasi.http_fields;

// HTTP/1.x framing is incremental. Only the unfinished line is retained
// between reads. Content bytes go directly into the bounded body buffer.
let HTTP_STATUS_LINE: i64 = 0;
let HTTP_HEADER_LINE: i64 = 1;
let HTTP_FIXED: i64 = 2;
let HTTP_UNTIL_EOF: i64 = 3;
let HTTP_CHUNK_SIZE: i64 = 4;
let HTTP_CHUNK_DATA: i64 = 5;
let HTTP_CHUNK_END: i64 = 6;
let HTTP_TRAILER_LINE: i64 = 7;

fn http_trim(s: const u8[:]) -> const u8[:] {
    var a: i64 = 0;
    var b = s.len;
    while a < b && (s[a] == 32 || s[a] == 9) { a += 1; }
    while b > a && (s[b-1] == 32 || s[b-1] == 9) { b -= 1; }
    return s[a..b];
}

fn http_persistent(headers: const u8[:], old: bool) -> bool {
    var keep = !old;
    var close = false;
    var hp: i64 = 0;
    while hp < headers.len {
        let ne, ve = header_bounds(headers, hp);
        let k = headers[hp..ne];
        let v = headers[ne+1..ve];
        hp = ve + 1;
        if k == "connection" {
            var start: i64 = 0;
            for i in v.len+1 {
                if i == v.len || v[i] == ',' {
                    let token = http_trim(v[start..i]);
                    if http_eq(token,"close") { close = true; }
                    if http_eq(token,"keep-alive") { keep = true; }
                    start = i+1;
                }
            }
        }
    }
    return keep && !close;
}

fn http_number(s: const u8[:], radix: i64) -> i64 {
    if s.len == 0 { return -1; }
    var n: i64 = 0;
    for c in s {
        let v = ascii::hex_value(c);
        if v < 0 || v >= radix || n > (9223372036854775807-v)/radix { return -1; }
        n = n*radix+v;
    }
    return n;
}

fn http_target(text: const u8[:], authority: bool) -> bool {
    if text.len == 0 || text.len > 8192 || (authority && text.len > 512) { return false; }
    for c in text {
        if c < 33 || c > 126 || (authority && (c == '/' || c == '?' || c == '#' || c == 92)) { return false; }
    }
    return true;
}

fn http_authority(raw: const u8[:], secure: bool = false) -> const u8[:], i64 {
    if !http_target(raw,true) { return "",-1; }
    let bracket = raw[0] == '[';
    let start: i64 = if bracket { 1 } else { 0 };
    var end = start;
    let delim: u8 = if bracket { ']' } else { ':' };
    while end < raw.len && raw[end] != delim { end += 1; }
    if end == start || (bracket && end == raw.len) { return "",-1; }
    let host = raw[start..end];
    if bracket { end += 1; }
    var port: i64 = if secure { 443 } else { 80 };
    if end < raw.len {
        if raw[end] != ':' { return "",-1; }
        port = http_number(raw[end+1..],10);
        if port < 1 || port > 65535 { return "",-1; }
    }
    return host,port;
}

fn http_chunk_data(out: u8[>..]&, body: const u8[:]) {
    if body.len != 0 {
        var hex: u8[16] = [0;16];
        var i: i64 = 16;
        var n = body.len;
        while n > 0 {
            i -= 1;
            hex[i] = "0123456789abcdef"[n%16];
            n /= 16;
        }
        out.append(hex[i..]);
        out.append("\r\n");
        out.append(body);
        out.append("\r\n");
    }
}

fn http_chunk(out: u8[>..]&, body: const u8[:], trailers: const u8[:]) {
    http_chunk_data(out,body);
    out.append("0\r\n");
    var tp: i64 = 0;
    while tp < trailers.len {
        let ne, ve = header_bounds(trailers, tp);
        format(out, trailers[tp..ne], ": ", trailers[ne+1..ve], "\r\n");
        tp = ve + 1;
    }
    out.append("\r\n");
}

fn http_serialize(ctx: Preview2&, req: HttpMessage&, x: HttpExchange&) -> i64 {
    let path = if req.path.len > 0 { http_bytes(ctx,req.path) } else { "/" };
    let method = http_bytes(ctx,req.method);
    x.head = method == "HEAD";
    x.connect = method == "CONNECT";
    var buf: u8[>..] = [];
    var host = false;
    var connection = false;
    var length = false;
    var transfer = false;
    let headers = http_bytes(ctx,req.headers);
    x.persistent = !x.connect && http_persistent(headers,false);
    // RFC 9110 methods are case sensitive, including custom WIT variants.
    x.retryable = x.head || method == "GET" || method == "OPTIONS" || method == "PUT" ||
        method == "DELETE" || method == "TRACE";
    var hp: i64 = 0;
    while hp < headers.len {
        let ne, ve = header_bounds(headers, hp);
        let k = headers[hp..ne];
        hp = ve + 1;
        if k == "host" { host = true; }
        if k == "connection" { connection = true; }
        if k == "content-length" { length = true; }
        if k == "transfer-encoding" { transfer = true; }
    }
    if length && transfer { return 35; }
    format(buf,method," ",path," HTTP/1.1\r\n");
    if !host { format(buf,"host: ",http_bytes(ctx,req.authority),"\r\n"); }
    hp = 0;
    while hp < headers.len {
        let ne, ve = header_bounds(headers, hp);
        let k = headers[hp..ne];
        let v = headers[ne+1..ve];
        hp = ve + 1;
        if k != "content-length" && k != "transfer-encoding" { format(buf,k,": ",v,"\r\n"); }
    }
    if req.trailers.len > 0 { buf.append("transfer-encoding: chunked\r\n"); }
    else if req.body.len > 0 || length { format(buf,"content-length: ",req.body.len,"\r\n"); }
    if !connection && !x.connect { buf.append("connection: keep-alive\r\n"); }
    buf.append("\r\n");
    if req.trailers.len > 0 { http_chunk(buf,http_bytes(ctx,req.body),http_bytes(ctx,req.trailers)); }
    else { buf.append(http_bytes(ctx,req.body)); }
    http_put(ctx,x.wire,buf);
    return -1;
}

fn http_failure(ctx: const Preview2&, m: HttpMessage&, code: i64) {
    m.error = code;
    if code == 14 { m.error_limit = m.exchange.tls.alert; }
    if code == 17 || code == 28 { m.error_limit = ctx.max_http_body_bytes; }
    if code == 26 || code == 29 { m.error_limit = ctx.max_http_header_bytes; }
}

fn http_parse_field(ctx: Preview2&, m: HttpMessage&, dest: HttpBuf&, line: const u8[:], trailer: bool) -> i64 {
    let x = &m.exchange;
    x.total += line.len;
    x.count += 1;
    if x.total > ctx.max_http_header_bytes || x.count > ctx.max_http_headers { return if trailer { 29 } else { 26 }; }
    var i: i64 = 0;
    while i < line.len && line[i] != ':' { i += 1; }
    if i == line.len { return 35; }
    let name = line[..i];
    let value = http_trim(line[i+1..]);
    if !http_token(name) || !http_value(value) { return 35; }
    if !trailer {
        if http_eq(name,"content-length") {
            let n = http_number(value,10);
            if n < 0 || x.chunked || (x.remaining >= 0 && x.remaining != n) { return 35; }
            x.remaining = n;
        }
        if http_eq(name,"transfer-encoding") {
            if !http_eq(value,"chunked") {
                if !wdec::is_valid_utf8(value) { return 35; }
                http_put(ctx,m.error_text,value);
                return 31;
            }
            if x.remaining >= 0 { return 35; }
            x.chunked = true;
        }
    }
    var key: u8[..257] = "";
    for c in name { key.push(http_lower(c)); }
    key.push(0);
    http_put(ctx,dest,key,true);
    http_put(ctx,dest,value,true);
    let zero: u8[1] = [0];
    http_put(ctx,dest,zero,true);
    return -1;
}

// -1 needs input, -2 is complete, -3 requests a 100 Continue before
// consuming the body, -4 rejects an expectation. Nonnegative codes are WASI errors.
fn http_line(ctx: Preview2&, m: HttpMessage&, line: const u8[:]) -> i64 {
    let state = m.exchange.framing;
    if state == HTTP_STATUS_LINE && m.exchange.incoming {
        var i: i64 = 0;
        while i < line.len && line[i] != ' ' { i += 1; }
        if i == line.len || !http_token(line[..i]) { return 35; }
        var j = i+1;
        while j < line.len && line[j] != ' ' { j += 1; }
        if j == line.len || !http_target(line[i+1..j],false) { return 35; }
        let version = line[j+1..];
        if version != "HTTP/1.1" && version != "HTTP/1.0" { return 35; }
        m.exchange.http10 = version == "HTTP/1.0";
        http_put(ctx,m.method,line[..i]);
        http_put(ctx,m.path,line[i+1..j]);
        http_put(ctx,m.scheme,if m.exchange.secure { "https" } else { "http" });
        m.exchange.framing = HTTP_HEADER_LINE;
    } else if state == HTTP_STATUS_LINE {
        if line.len < 12 || (line[..9] != "HTTP/1.1 " && line[..9] != "HTTP/1.0 ") ||
            (line.len > 12 && line[12] != ' ') { return 35; }
        let status = http_number(line[9..12],10);
        if status < 100 || status > 599 { return 35; }
        m.exchange.http10 = line[..8] == "HTTP/1.0";
        m.status = status as u64;
        m.exchange.framing = HTTP_HEADER_LINE;
    } else if state == HTTP_HEADER_LINE {
        if line.len > 0 { return http_parse_field(ctx,m,m.headers,line,false); }
        m.exchange.count = 0;
        m.exchange.total = 0;
        var expect = false;
        if m.exchange.incoming {
            var hosts: i64 = 0;
            let hdrs = http_bytes(ctx,m.headers);
            var hp: i64 = 0;
            while hp < hdrs.len {
                let ne, ve = header_bounds(hdrs, hp);
                let key = hdrs[hp..ne];
                let value = hdrs[ne+1..ve];
                hp = ve + 1;
                if key == "host" {
                    hosts += 1;
                    let _, port = http_authority(value);
                    if port < 0 { hosts += 1; }
                    http_put(ctx,m.authority,value);
                }
            }
            if hosts > 1 || (hosts == 0 && !m.exchange.http10) { return 35; }
            if hosts == 0 { http_put(ctx,m.authority,"localhost"); }
            if m.exchange.remaining > ctx.max_http_body_bytes { return 35; }
            var invalid = false;
            hp = 0;
            while hp < hdrs.len {
                let ne, ve = header_bounds(hdrs, hp);
                let k = hdrs[hp..ne];
                let v = hdrs[ne+1..ve];
                hp = ve + 1;
                if k == "expect" {
                    var start: i64 = 0;
                    for i in v.len+1 {
                        if i == v.len || v[i] == ',' {
                            let token = http_trim(v[start..i]);
                            if token.len != 0 {
                                if http_eq(token,"100-continue") { expect = true; } else { invalid = true; }
                            }
                            start = i+1;
                        }
                    }
                }
            }
            if invalid { return -4; }
            if !m.exchange.chunked && m.exchange.remaining < 0 { return -2; }
        }
        if m.status < 200 {
            m.exchange.interim += 1;
            if m.status == 101 { return 34; }
            if m.exchange.interim > 8 { return 35; }
            m.exchange.framing = HTTP_STATUS_LINE;
            m.exchange.chunked = false;
            m.exchange.remaining = -1;
            m.headers.len = 0;
        } else if m.exchange.head || (m.exchange.connect && m.status < 300) ||
            m.status == 204 || m.status == 304 || m.exchange.remaining == 0 { return -2; }
        else if m.exchange.chunked { m.exchange.framing = HTTP_CHUNK_SIZE; }
        else if m.exchange.remaining < 0 { m.exchange.framing = HTTP_UNTIL_EOF; }
        else if m.exchange.remaining > ctx.max_http_body_bytes { return 28; }
        else { m.exchange.framing = HTTP_FIXED; }
        if expect && !m.exchange.http10 { return -3; }
    } else if state == HTTP_CHUNK_SIZE {
        var end: i64 = 0;
        while end < line.len && line[end] != ';' { end += 1; }
        let size = http_number(http_trim(line[..end]),16);
        if size < 0 { return 35; }
        if size > ctx.max_http_body_bytes-m.exchange.consumed-m.body.len {
            return if m.exchange.incoming { 17 } else { 28 };
        }
        m.exchange.remaining = size;
        m.exchange.framing = if size == 0 { HTTP_TRAILER_LINE } else { HTTP_CHUNK_DATA };
    } else if state == HTTP_CHUNK_END {
        if line.len != 0 { return 35; }
        m.exchange.framing = HTTP_CHUNK_SIZE;
    } else if state == HTTP_TRAILER_LINE {
        if line.len == 0 { return -2; }
        return http_parse_field(ctx,m,m.trailers,line,true);
    }
    return -1;
}

// Leave p on the first byte of a pipelined request or unread response.
fn http_feed(ctx: Preview2&, m: HttpMessage&, data: const u8[:], p: i64&) -> i64 {
    while p < data.len {
        let state = m.exchange.framing;
        if state == HTTP_CHUNK_DATA || state == HTTP_FIXED || state == HTTP_UNTIL_EOF {
            let left = m.exchange.remaining;
            let n = if left < 0 || left > data.len-p { data.len-p } else { left };
            if n > ctx.max_http_body_bytes-m.exchange.consumed-m.body.len {
                return if m.exchange.incoming { 17 } else { 28 };
            }
            http_put(ctx,m.body,data[p..p+n],true);
            p += n;
            if left >= 0 {
                m.exchange.remaining -= n;
                if m.exchange.remaining == 0 {
                    if state == HTTP_FIXED { return -2; }
                    m.exchange.framing = HTTP_CHUNK_END;
                }
            }
        } else {
            let first = p;
            while p < data.len && data[p] != 10 { p += 1; }
            let limit = if state == HTTP_CHUNK_SIZE { 1024 } else { ctx.max_http_header_bytes };
            if m.exchange.line.len+p-first > limit+1 {
                if state == HTTP_CHUNK_SIZE { return 35; }
                return if state == HTTP_TRAILER_LINE { 29 } else { 26 };
            }
            http_put(ctx,m.exchange.line,data[first..p],true);
            if p == data.len { return -1; }
            p += 1;
            let raw = http_bytes(ctx,m.exchange.line);
            if raw.len == 0 || raw[raw.len-1] != 13 { return 35; }
            let rc = http_line(ctx,m,raw[..raw.len-1]);
            m.exchange.line.len = 0;
            if rc != -1 { return rc; }
        }
    }
    return -1;
}

fn http_deadline(ctx: const Preview2&, m: const HttpMessage&, index: i64) -> i64 {
    let now = clock_ns();
    var timeout = if index == 0 { ctx.connect_timeout_ns } else { ctx.io_timeout_ns };
    let slot = if index == 3 { if m.configured[2] { 2 } else { 1 } } else { index };
    if m.configured[slot] && m.timeouts[slot] < timeout { timeout = m.timeouts[slot]; }
    if timeout > (9223372036854775807-now) as u64 { return 9223372036854775807; }
    return now+(timeout as i64);
}
