namespace wh2;

import http2.hpack;

enum MessageKind { Request, Response, Trailers }

// Pseudo-header indices borrow the decoded block. Regular fields occupy
// [regular..fields.len], including any host header used for the authority.
struct Head {
    method: i64 = -1,
    scheme: i64 = -1,
    path: i64 = -1,
    authority: i64 = -1,
    status: u16 = 0,
    regular: i64 = 0,
    has_length: bool = false,
    length: u64 = 0,
    end_stream: bool = false,
}

fn field_value(h: const Headers&, i: i64) -> const u8[:] {
    if i < 0 { return ""; }
    let f = h.fields[i];
    return h.bytes[f.split..f.end];
}

fn alpha(b: u8) -> bool {
    return (b >= 'a' && b <= 'z') || (b >= 'A' && b <= 'Z');
}

fn digit(b: u8) -> bool { return b >= '0' && b <= '9'; }

fn insensitive(a: const u8[:], b: const u8[:]) -> bool {
    if a.len != b.len { return false; }
    for i in a.len {
        if a[i] != b[i] && (!alpha(a[i]) || (a[i]^b[i]) != 32) { return false; }
    }
    return true;
}

fn token(name: const u8[:], lowercase: bool) -> bool {
    if name.len == 0 { return false; }
    for b in name {
        if alpha(b) {
            if lowercase && b < 'a' { return false; }
        } else if !digit(b) {
            var valid = false;
            for x in "!#$%&'*+-.^_`|~" { if b == x { valid = true; break; } }
            if !valid { return false; }
        }
    }
    return true;
}

fn valid_value(v: const u8[:]) -> bool {
    if v.len > 0 && (v[0] <= 32 || v[v.len-1] <= 32) { return false; }
    for b in v { if (b < 32 && b != 9) || b == 127 { return false; } }
    return true;
}

fn forbidden(k: const u8[:], v: const u8[:], kind: MessageKind) -> bool {
    if k == "te" { return kind != MessageKind.Request || !insensitive(v,"trailers"); }
    return k == "connection" || k == "keep-alive" || k == "proxy-connection" ||
        k == "transfer-encoding" || k == "upgrade";
}

fn decimal(v: const u8[:]) -> u64, bool {
    if v.len == 0 { return 0,false; }
    var n: u64 = 0;
    for b in v {
        if !digit(b) { return 0,false; }
        let d = (b-'0') as u64;
        if n > (0xffffffffffffffff-d)/10 { return 0,false; }
        n = n*10+d;
    }
    return n,true;
}

fn valid_scheme(v: const u8[:]) -> bool {
    if v.len == 0 || !alpha(v[0]) { return false; }
    for b in v { if !alpha(b) && !digit(b) && b != '+' && b != '-' && b != '.' { return false; } }
    return true;
}

fn valid_authority(v: const u8[:]) -> bool {
    for b in v { if b < 33 || b > 126 || b == '@' { return false; } }
    return v.len != 0;
}

fn tunnel(v: const u8[:]) -> bool {
    if !valid_authority(v) { return false; }
    var i: i64 = 0;
    if v[0] == '[' {
        while i < v.len && v[i] != ']' { i += 1; }
        if i <= 1 || i == v.len { return false; }
        i += 1;
    } else {
        while i < v.len && v[i] != ':' {
            if v[i] == '[' || v[i] == ']' { return false; }
            i += 1;
        }
    }
    if i == 0 || i >= v.len || v[i] != ':' { return false; }
    let port,ok = decimal(v[i+1..]);
    return ok && port > 0 && port <= 65535;
}

fn valid_path(path: const u8[:], method: const u8[:], scheme: const u8[:]) -> bool {
    if path.len == 0 { return false; }
    for b in path { if b < 33 || b > 126 || b == '#' { return false; } }
    if insensitive(scheme,"http") || insensitive(scheme,"https") {
        return path[0] == '/' || (method == "OPTIONS" && path == "*");
    }
    return true;
}

// Perform stream-level validation only after decoding the complete block,
// so a rejected stream cannot desynchronize the connection's HPACK table.
fn validate_headers(h: const Headers&, kind: MessageKind, end_stream: bool, head: Head&) -> bool {
    head = Head { regular: h.fields.len, end_stream: end_stream, .. };
    var host: i64 = -1;
    for i in h.fields.len {
        let k,v = field_at(h,i);
        if !valid_value(v) { return false; }
        if k.len > 0 && k[0] == ':' {
            if head.regular < i || kind == MessageKind.Trailers { return false; }
            if kind == MessageKind.Response {
                if k != ":status" || head.status != 0 || v.len != 3 { return false; }
                let code,ok = decimal(v);
                if !ok || code < 100 || code > 599 || code == 101 { return false; }
                head.status = code as u16;
            } else if k == ":method" {
                if head.method >= 0 || !token(v,false) { return false; }
                head.method = i;
            } else if k == ":scheme" {
                if head.scheme >= 0 || !valid_scheme(v) { return false; }
                head.scheme = i;
            } else if k == ":path" {
                if head.path >= 0 { return false; }
                head.path = i;
            } else if k == ":authority" {
                if head.authority >= 0 || (v.len > 0 && !valid_authority(v)) { return false; }
                head.authority = i;
            } else { return false; }
            continue;
        }
        if head.regular > i { head.regular = i; }
        if !token(k,true) || forbidden(k,v,kind) { return false; }
        if k == "content-length" {
            let n,ok = decimal(v);
            if !ok || (head.has_length && n != head.length) { return false; }
            head.has_length = true;
            head.length = n;
        }
        if k == "host" && kind == MessageKind.Request {
            if host >= 0 || !valid_authority(v) { return false; }
            host = i;
        }
    }
    if kind == MessageKind.Response { return head.status != 0; }
    if kind == MessageKind.Trailers { return true; }
    if head.method < 0 { return false; }
    let method = field_value(h,head.method);
    if method == "CONNECT" {
        return head.scheme < 0 && head.path < 0 && tunnel(field_value(h,head.authority));
    }
    if head.scheme < 0 || !valid_path(field_value(h,head.path),method,field_value(h,head.scheme)) { return false; }
    if head.authority < 0 { head.authority = host; }
    else if host >= 0 && !insensitive(field_value(h,head.authority),field_value(h,host)) { return false; }
    return !end_stream || head.length == 0;
}
