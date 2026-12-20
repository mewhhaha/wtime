namespace wwasi;

import std;
import dictionary;
import component.linker;
import component.indirect;
import component.resource;
import component.error;
import wasi.context;
import wasi.http_arena;
import wasi.https_pool;
import wasi.tls;
import wasi.filesystem;
import wasi.http_types;
import wasi.resolver;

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
            if m.exchange.active {
                if m.exchange.phase == 5 {
                    https_forget(ctx,m.exchange);
                } else {
                    tls_close(m.exchange.tls);
                    close_file(m.exchange.fd);
                }
                ctx.inflight_http -= 1;
            }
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
        if p { unref_message(ctx, p as u64); let _ = ctx.http_inputs.remove(key); }
    } else if kind == ctx.output {
        let slot = slot_get(ctx.slot_map, SLOT_TAG_OUTPUT, key);
        if slot >= 0 { unref_message(ctx, ctx.outputs.items[slot].http); }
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
fn header_bounds(data: const u8[:], pos: i64) -> i64, i64 {
    var p = pos;
    while data[p] != 0 { p += 1; }
    let name_end = p;
    p += 1;
    while data[p] != 0 { p += 1; }
    return name_end, p;
}

fn each_header<H>(data: const u8[:]) {
    var pos: i64 = 0;
    while pos < data.len {
        let name_end, val_end = header_bounds(data, pos);
        H(data[pos..name_end], data[name_end+1..val_end]);
        pos = val_end + 1;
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
        var hp: i64 = 0;
        while hp < raw.len {
            let ne, ve = header_bounds(raw, hp);
            if id == HTTP_ENTRIES || http_eq(raw[hp..ne], name) { count += 1; }
            hp = ve + 1;
        }
        if id == HTTP_HAS { out.bits = if count > 0 { 1 } else { 0 }; return wcomp::ComponentError {}; }
        out.first = inst.children.len;
        out.length = count;
        if id == HTTP_ENTRIES { inst.children.resize(out.first+count,wcomp::ComponentVal {}); }
        var index = out.first;
        hp = 0;
        while hp < raw.len {
            let ne, ve = header_bounds(raw, hp);
            let k = raw[hp..ne];
            let v = raw[ne+1..ve];
            hp = ve + 1;
            if id == HTTP_ENTRIES {
                inst.children[index] = wcomp::ComponentVal { ty: ctx.http.pair, first: inst.children.len, length: 2, .. };
                index += 1;
                p2_string(inst,k);
            }
            if id == HTTP_ENTRIES || http_eq(k,name) { inst.children.push(http_scalar(inst,ctx.bytes_ty,v)); }
        }
        return wcomp::ComponentError {};
    }
    if code < 0 {
        let name = wcomp::byte_contents(inst,args[1]);
        if !http_token(name) { code = 0; }
        else {
            let raw = http_bytes(ctx,fields);
            var hp: i64 = 0;
            while hp < raw.len {
                let ne, ve = header_bounds(raw, hp);
                let k = raw[hp..ne];
                let v = raw[ne+1..ve];
                hp = ve + 1;
                if id == HTTP_APPEND || !http_eq(name,k) {
                    data.append(k); data.push(0); data.append(v); data.push(0); count += 1;
                }
            }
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
