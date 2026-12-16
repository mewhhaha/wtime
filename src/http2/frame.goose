namespace wh2;

import binary;
import http2.huffman;

let PREFACE: const u8[:] = "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
let PROTOCOL_ERROR: i64 = 1;
let FLOW_CONTROL_ERROR: i64 = 3;
let FRAME_SIZE_ERROR: i64 = 6;
let DATA: u8 = 0;
let HEADERS: u8 = 1;
let PRIORITY: u8 = 2;
let RST_STREAM: u8 = 3;
let SETTINGS: u8 = 4;
let PUSH_PROMISE: u8 = 5;
let PING: u8 = 6;
let GOAWAY: u8 = 7;
let WINDOW_UPDATE: u8 = 8;
let CONTINUATION: u8 = 9;
let END_STREAM: u8 = 1;
let ACK: u8 = 1;
let END_HEADERS: u8 = 4;

fn is_h2c_preface_prefix(data: const u8[:]) -> bool {
    let n = if data.len < PREFACE.len { data.len } else { PREFACE.len };
    return data[..n] == PREFACE[..n];
}

fn is_h2c_preface(data: const u8[:]) -> bool {
    return data.len >= PREFACE.len && is_h2c_preface_prefix(data);
}

// Protocol preferences only. The transport performs negotiation.
fn alpn_protocols_with_h2() -> const u8[:], const u8[:] {
    return "h2","http/1.1";
}

// start..end borrows the unpadded data or header fragment in the
// original input. consumed includes all padding and the nine-byte header.
struct Frame {
    kind: u8 = 0,
    flags: u8 = 0,
    stream: u32 = 0,
    consumed: i64 = 0,
    start: i64 = 9,
    end: i64 = 9,
    error_stream: u32 = 0,
    dependency: u32 = 0,
    exclusive: bool = false,
    weight: u16 = 0,
    promised: u32 = 0,
    increment: u32 = 0,
    last: u32 = 0,
    code: u32 = 0,
    settings: i64 = 0,
}

fn parse_settings(raw: const u8[:], f: Frame&) -> i64 {
    if (f.flags & ACK) != 0 && f.end != 9 { return FRAME_SIZE_ERROR; }
    if (f.end-9)%6 != 0 { return FRAME_SIZE_ERROR; }
    for i in (f.end-9)/6 {
        let id = binary::u16be(raw,9+i*6);
        let val = binary::u32be(raw,11+i*6);
        if id < 1 || id > 6 { continue; }
        if id == 2 && val > 1 { return PROTOCOL_ERROR; }
        if id == 4 && val > 0x7fffffff { return FLOW_CONTROL_ERROR; }
        if id == 5 && (val < 16384 || val > 16777215) { return PROTOCOL_ERROR; }
        f.settings += 1;
    }
    return 0;
}

// -1 means incomplete input. Positive error codes apply to the connection
// unless error_stream is set. Consume even a rejected stream's header block
// to keep the shared compression state synchronized.
fn parse_frame(raw: const u8[:], maximum: i64, f: Frame&) -> i64 {
    f = Frame {};
    if raw.len < 9 { return -1; }
    let n = (binary::u32be(raw,0) >> 8) as i64;
    if n > maximum { return FRAME_SIZE_ERROR; }
    if raw.len-9 < n { return -1; }
    let kind = raw[3];
    let flags = raw[4];
    let sid = binary::u32be(raw,5) & 0x7fffffff;
    f = Frame { kind: kind, flags: flags, stream: sid, consumed: n+9, end: n+9, .. };
    if kind > CONTINUATION { return 0; }
    if kind == PING || kind == GOAWAY || kind == SETTINGS {
        if sid != 0 { return PROTOCOL_ERROR; }
    } else if sid == 0 && kind != WINDOW_UPDATE { return PROTOCOL_ERROR; }
    if (kind == DATA || kind == HEADERS || kind == PUSH_PROMISE) && (flags & 8) != 0 {
        if n == 0 || raw[9] >= n { return PROTOCOL_ERROR; }
        f.start += 1;
        f.end -= raw[9];
    }
    if kind == PRIORITY || (kind == HEADERS && (flags & 32) != 0) {
        if kind == PRIORITY && n != 5 { f.error_stream = sid; return FRAME_SIZE_ERROR; }
        if f.end-f.start < 5 { return PROTOCOL_ERROR; }
        let dep = binary::u32be(raw,f.start);
        f.exclusive = dep >= 0x80000000;
        f.dependency = dep & 0x7fffffff;
        f.weight = (raw[f.start+4] as u16)+1;
        f.start += 5;
        if f.dependency == sid { f.error_stream = sid; return PROTOCOL_ERROR; }
    } else if kind == RST_STREAM {
        if n != 4 { return FRAME_SIZE_ERROR; }
        f.code = binary::u32be(raw,9);
    } else if kind == SETTINGS {
        return parse_settings(raw,f);
    } else if kind == PUSH_PROMISE {
        if f.end-f.start < 4 { return PROTOCOL_ERROR; }
        f.promised = binary::u32be(raw,f.start) & 0x7fffffff;
        f.start += 4;
        if f.promised == 0 || f.promised%2 != 0 { return PROTOCOL_ERROR; }
    } else if kind == PING {
        if n != 8 { return FRAME_SIZE_ERROR; }
    } else if kind == GOAWAY {
        if n < 8 { return FRAME_SIZE_ERROR; }
        f.last = binary::u32be(raw,9) & 0x7fffffff;
        f.code = binary::u32be(raw,13);
        f.start += 8;
    } else if kind == WINDOW_UPDATE {
        if n != 4 { return FRAME_SIZE_ERROR; }
        f.increment = binary::u32be(raw,9) & 0x7fffffff;
        if f.increment == 0 { f.error_stream = sid; return PROTOCOL_ERROR; }
    }
    return 0;
}

fn write_frame(out: u8[>..]&, kind: u8, flags: u8, stream: u32, payload: const u8[:]) -> bool {
    if payload.len > 16777215 { return false; }
    binary::write_u32be(out,((payload.len as u32) << 8) | (kind as u32));
    out.push(flags);
    binary::write_u32be(out,stream & 0x7fffffff);
    out.append(payload);
    return true;
}

fn write_headers(out: u8[>..]&, stream: u32, data: const u8[:], finish: bool, maximum: i64) -> bool {
    if stream == 0 || maximum > 16777215 { return false; }
    let limit = if maximum < 16384 { 16384 } else { maximum };
    var p: i64 = 0;
    loop {
        let n = if data.len-p > limit { limit } else { data.len-p };
        var flags: u8 = if finish && p == 0 { END_STREAM } else { 0 };
        if p+n == data.len { flags |= END_HEADERS; }
        if !write_frame(out,if p == 0 { HEADERS } else { CONTINUATION },flags,stream,data[p..p+n]) { return false; }
        p += n;
        if p == data.len { return true; }
    }
}

// Both connection and stream windows are signed. A SETTINGS reduction
// may legitimately put a stream in debt until a later WINDOW_UPDATE.
fn change_window(window: i64&, delta: i64) -> i64 {
    if delta > 0x7fffffff-window { return FLOW_CONTROL_ERROR; }
    window += delta;
    return 0;
}

root struct Assembler {
    bytes: u8[>..] = [],
    limit: i64 = 131072,
    max_continuations: i64 = 16,
    continuations: i64 = 0,
    pending: bool = false,
    stream: u32 = 0,
    finish: bool = false,
    rejected: bool = false,
}

// Returns -1 for a partial header block and 0 for a complete one or a
// non-header frame. All other results are connection errors.
fn assemble(a: Assembler&, f: Frame, raw: const u8[:]) -> i64 {
    if a.pending {
        if f.kind != CONTINUATION || f.stream != a.stream { return PROTOCOL_ERROR; }
        a.continuations += 1;
        if a.continuations > a.max_continuations { return ENHANCE_YOUR_CALM; }
    } else {
        if f.kind == CONTINUATION { return PROTOCOL_ERROR; }
        if f.kind != HEADERS { return 0; }
        a.bytes.clear();
        a.continuations = 0;
        a.stream = f.stream;
        a.finish = (f.flags & END_STREAM) != 0;
        a.rejected = f.error_stream != 0;
    }
    if f.end-f.start > a.limit-a.bytes.len { return ENHANCE_YOUR_CALM; }
    a.bytes.append(raw[f.start..f.end]);
    a.pending = (f.flags & END_HEADERS) == 0;
    return if a.pending { -1 } else { 0 };
}

root struct FrameLimits {
    resets: i64[>..] = [],
    first: i64 = 0,
    window_ns: i64 = 10000000000,
    max_resets: i64 = 100,
    empty_data: i64 = 0,
    max_empty_data: i64 = 32,
    control: i64 = 0,
    max_control: i64 = 1000,
}

fn record_reset(l: FrameLimits&, now: i64) -> i64 {
    while l.first < l.resets.len && now-l.resets[l.first] >= l.window_ns { l.first += 1; }
    let count = l.resets.len-l.first;
    if count >= l.max_resets { return ENHANCE_YOUR_CALM; }
    if l.first > 0 && l.first >= count {
        l.resets[..count].move_from(l.resets[l.first..]);
        l.resets.resize(count,0);
        l.first = 0;
    }
    l.resets.push(now);
    return 0;
}

fn record_progress(l: FrameLimits&, outbound: bool) {
    l.control = 0;
    if !outbound { l.empty_data = 0; }
}

fn record_empty(l: FrameLimits&) -> i64 {
    l.empty_data += 1;
    return if l.empty_data > l.max_empty_data { ENHANCE_YOUR_CALM } else { 0 };
}

fn record_control(l: FrameLimits&) -> i64 {
    l.control += 1;
    return if l.control > l.max_control { ENHANCE_YOUR_CALM } else { 0 };
}
