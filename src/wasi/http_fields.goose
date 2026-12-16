namespace wwasi;

import std;
import dictionary;
import component.linker;
import component.indirect;
import component.resource;
import component.error;
import wasi.context;
import wasi.filesystem;
import wasi.http_types;
import wasi.resolver;

fn http_bytes(ctx: const Preview2&, buf: HttpBuf) -> const u8[:] {
    return ctx.http_pool[buf.start..buf.start+buf.len];
}

fn free_http_block(ctx: Preview2&, buf: HttpBuf) {
    if buf.cap <= 0 { return; }
    for i in ctx.http_free.len {
        if ctx.http_free[i].cap == 0 {
            ctx.http_free[i] = FreeHttpBlock { start: buf.start, cap: buf.cap };
            return;
        }
    }
    ctx.http_free.push(FreeHttpBlock { start: buf.start, cap: buf.cap });
}

// The adapter's byte arena is transient. Keep message bytes in reusable
// power-of-two blocks, owned by the Preview2 context across guest calls.
fn http_put(ctx: Preview2&, buf: HttpBuf&, data: const u8[:], append: bool = false) {
    if !append { buf.len = 0; }
    let need = buf.len+data.len;
    if need > buf.cap {
        var cap: i64 = 32;
        while cap < need { cap *= 2; }
        var start = ctx.http_pool.len;
        for i in ctx.http_free.len {
            if ctx.http_free[i].cap == cap {
                start = ctx.http_free[i].start;
                ctx.http_free[i].cap = 0;
                break;
            }
        }
        if start == ctx.http_pool.len {
            let zeros: u8[1024] = [0; 1024];
            var left = cap;
            while left >= 1024 { ctx.http_pool.append(zeros); left -= 1024; }
            ctx.http_pool.append(zeros[..left]);
        }
        if buf.cap > 0 {
            ctx.http_pool[start..start+buf.len].move_from(http_bytes(ctx,buf));
            free_http_block(ctx, buf);
        }
        buf.cap = cap;
        buf.start = start;
    }
    ctx.http_pool[buf.start+buf.len..buf.start+need].move_from(data);
    buf.len = need;
}

fn new_message(ctx: Preview2&, msg: HttpMessage) -> u64 {
    ctx.next_http += 1;
    let _ = ctx.messages.insert(ctx.next_http, msg);
    return ctx.next_http;
}

fn recycle_message(ctx: Preview2&, m: const HttpMessage&) {
    for b in [m.headers,m.trailers,m.body,m.path,m.method,m.scheme,m.authority,m.error_text,m.exchange.line,m.exchange.wire,m.exchange.alternatives] {
        free_http_block(ctx, b);
    }
}

fn unref_message(ctx: Preview2&, key: u64) {
    var current = key;
    while current != 0 {
        let m = ctx.messages.get(current);
        if m {
            m.refs -= 1;
            if m.refs > 0 { return; }
            dns_cancel(ctx,m.exchange.dns_token);
            recycle_message(ctx,m);
            if m.exchange.active { close_file(m.exchange.fd); ctx.inflight_http -= 1; }
            let request = m.exchange.request;
            let _ = ctx.messages.remove(current);
            current = request;
        } else { return; }
    }
}

fn release_http(ctx: Preview2&, kind: u32, key: u64) {
    if kind == ctx.http.ids[HR_WRITER] {
        // Dropping an unfinished body aborts the request even if a derived
        // output stream or an outstanding future still holds its message.
        let m = ctx.messages.get(key);
        if m {
            if !m.finished { m.finished = true; m.error = 7; }
        }
        unref_message(ctx,key);
    } else if kind == ctx.http.wait { unref_message(ctx,key); }
    else if kind == ctx.input {
        let p = ctx.http_inputs.get(key);
        if p { unref_message(ctx, p); let _ = ctx.http_inputs.remove(key); }
    } else if kind == ctx.output {
        let p = ctx.outputs.get(key);
        if p { unref_message(ctx, p.http); }
    } else {
        for rid in ctx.http.ids {
            if rid == kind { unref_message(ctx,key); return; }
        }
    }
}

fn http_own(ctx: Preview2&, inst: wcomp::ComponentInstance&, out: wcomp::ComponentVal&, index: i64, key: u64) -> wcomp::ComponentError {
    let e = p2_handle(inst, out, ctx.http.ids[index], ctx.http.own[index], key);
    if e.kind != wcomp::ComponentErrorKind.None { unref_message(ctx, key); }
    return e;
}

fn http_key(ctx: Preview2&, inst: wcomp::ComponentInstance&, v: wcomp::ComponentVal, index: i64, take: bool = false) -> u64, wcomp::ComponentError {
    let kind = ctx.http.ids[index];
    let h = v.bits as u32;
    let k, e = wcomp::get_payload(inst.resources,kind,h,kind);
    if take && e.kind == wcomp::ComponentErrorKind.None {
        let _, drop_err = wcomp::drop_handle(inst.resources,kind,h);
        return k, drop_err;
    }
    return k, e;
}

fn http_lower(c: u8) -> u8 { return if c >= 'A' && c <= 'Z' { c+32 } else { c }; }

fn http_eq(a: const u8[:], b: const u8[:]) -> bool {
    if a.len != b.len { return false; }
    for i in a.len { if http_lower(a[i]) != http_lower(b[i]) { return false; } }
    return true;
}

fn http_token(name: const u8[:]) -> bool {
    if name.len == 0 || name.len > 256 { return false; }
    for c in name {
        let x = http_lower(c);
        if (x >= 'a' && x <= 'z') || (x >= '0' && x <= '9') { continue; }
        var valid = false;
        for p in "!#$%&'*+-.^_|~" { if c == p { valid = true; break; } }
        if !valid && c != 96 { return false; }
    }
    return true;
}

fn http_value(value: const u8[:]) -> bool {
    for c in value { if (c < 32 && c != 9) || c == 127 { return false; } }
    return true;
}

fn http_trailer(name: const u8[:]) -> bool {
    for field in ["content-length","transfer-encoding","host","trailer","connection","te","upgrade",
        "keep-alive","proxy-connection","proxy-authenticate","proxy-authorization","authorization",
        "www-authenticate","cookie","set-cookie","age","cache-control","expires","date","location",
        "retry-after","vary","warning","content-encoding","content-type","content-range","range",
        "if-match","if-none-match","if-modified-since","if-unmodified-since","if-range","max-forwards",
        "expect","from","pragma"] {
        if http_eq(name, field) { return false; }
    }
    return true;
}

// Names and values cannot contain NUL. Keep the two delimiters out of
// the byte quota and preserve the insertion order of repeated fields.
fn each_header<H>(data: const u8[:]) {
    var p: i64 = 0;
    while p < data.len {
        let start = p;
        while data[p] != 0 { p += 1; }
        let name = data[start..p];
        p += 1;
        let value = p;
        while data[p] != 0 { p += 1; }
        H(name, data[value..p]);
        p += 1;
    }
}

fn add_header(ctx: const Preview2&, data: u8[>..]&, count: i64&, name: const u8[:], value: const u8[:]) -> i64 {
    if !http_token(name) || !http_value(value) { return 0; }
    // Preview 3 charges the colon, space and CRLF as well as field data.
    let bytes = data.len-2*count+name.len+value.len+(if ctx.preview3 { 4*(count+1) } else { 0 });
    if count >= ctx.max_http_headers || bytes > ctx.max_http_header_bytes { return if ctx.preview3 { 3 } else { 1 }; }
    for c in name { data.push(http_lower(c)); }
    data.push(0);
    data.append(value);
    data.push(0);
    count += 1;
    return -1;
}

fn http_scalar(inst: wcomp::ComponentInstance&, ty: i64, bytes: const u8[:]) -> wcomp::ComponentVal {
    let pos = inst.bytes.len;
    inst.bytes.append(bytes);
    return wcomp::ComponentVal { ty: ty, bits: pos as u64, length: bytes.len, .. };
}

fn http_fields(ctx: Preview2&, inst: wcomp::ComponentInstance&, id: u32, args: const wcomp::ComponentVal[:],
    out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let ty = ctx.http.results[id-HTTP_ERR];
    out.ty = ty;
    var fields = HttpBuf {};
    var key: u64 = 0;
    var code: i64 = -1;
    var data: u8[>..] = [];
    var count: i64 = 0;
    if id == HTTP_FROM {
        for i in args[0].length {
            let item = inst.children[args[0].first+i];
            code = add_header(ctx, data, count, wcomp::byte_contents(inst,inst.children[item.first]),
                wcomp::byte_contents(inst,inst.children[item.first+1]));
            if code >= 0 { break; }
        }
        if code < 0 { http_put(ctx,fields,data); }
    } else if id != HTTP_FIELDS {
        let k, err = http_key(ctx, inst, args[0], HR_FIELDS);
        if err.kind != wcomp::ComponentErrorKind.None { return err; }
        key = k;
        let msg = ctx.messages.get(key);
        if msg {
            fields = msg.headers;
            if id >= HTTP_SET && id <= HTTP_APPEND && msg.immutable { code = 2; }
        } else { return wcomp::resource_error("missing HTTP fields"); }
    }
    if id == HTTP_CLONE {
        var copy = HttpBuf {};
        http_put(ctx,copy,http_bytes(ctx,fields));
        fields = copy;
    }
    if code < 0 && (id == HTTP_FIELDS || id == HTTP_FROM || id == HTTP_CLONE) {
        var v = wcomp::ComponentVal {};
        let e = http_own(ctx, inst, v, HR_FIELDS, new_message(ctx, HttpMessage { headers: fields, .. }));
        if e.kind != wcomp::ComponentErrorKind.None { return e; }
        out = if id == HTTP_FROM { wcomp::variant_value(inst,ty,0,v) } else { v };
        return wcomp::ComponentError {};
    }
    if id == HTTP_ENTRIES || id == HTTP_GET || id == HTTP_HAS {
        let name = if id == HTTP_ENTRIES { "" } else { wcomp::byte_contents(inst,args[1]) };
        let raw = http_bytes(ctx,fields);
        each_header(raw) { k, v => let _ = v; if id == HTTP_ENTRIES || http_eq(k,name) { count += 1; } };
        if id == HTTP_HAS { out.bits = if count > 0 { 1 } else { 0 }; return wcomp::ComponentError {}; }
        out.first = inst.children.len;
        out.length = count;
        if id == HTTP_ENTRIES { inst.children.resize(out.first+count,wcomp::ComponentVal {}); }
        var index = out.first;
        each_header(raw) { k, v =>
            if id == HTTP_ENTRIES {
                inst.children[index] = wcomp::ComponentVal { ty: ctx.http.pair, first: inst.children.len, length: 2, .. };
                index += 1;
                p2_string(inst,k);
            }
            if id == HTTP_ENTRIES || http_eq(k,name) { inst.children.push(http_scalar(inst,ctx.bytes_ty,v)); }
        };
        return wcomp::ComponentError {};
    }
    if code < 0 {
        let name = wcomp::byte_contents(inst,args[1]);
        if !http_token(name) { code = 0; }
        else {
            each_header(http_bytes(ctx,fields)) { k, v =>
                if id == HTTP_APPEND || !http_eq(name,k) {
                    data.append(k); data.push(0); data.append(v); data.push(0); count += 1;
                }
            };
            if id == HTTP_APPEND { code = add_header(ctx,data,count,name,wcomp::byte_contents(inst,args[2])); }
            if id == HTTP_SET {
                for i in args[2].length {
                    let v = wcomp::byte_contents(inst,inst.children[args[2].first+i]);
                    if !http_value(v) { code = 0; break; }
                    if code < 0 { code = add_header(ctx,data,count,name,v); }
                }
            }
        }
        if code < 0 {
            let m = ctx.messages.get(key);
            if m { http_put(ctx,m.headers,data); }
        }
    }
    if code >= 0 {
        out = wcomp::variant_value(inst,ty,1,wcomp::ComponentVal { ty: ctx.http.header_error, bits: code as u64, .. });
    }
    return wcomp::ComponentError {};
}
