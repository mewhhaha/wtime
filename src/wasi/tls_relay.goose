namespace wwasi;

import std;
import binary;
import os;
import wasi.context;
import wasi.tls;
import wasi.native;
import wasi.filesystem;
import wasi.http_fields;

// Only the listener drives the encrypted connection. Each request worker
// receives the opposite end of the plain socket pair and closes its copies
// of the listener's descriptors. In particular, keep-alive never transfers
// record counters or partially processed records between processes.
struct TlsRelay {
    stream: TlsStream = TlsStream {},
    net: i64 = -1,
    local: i64 = -1,
    ready: bool = false,
    ending: bool = false,
    truncated: bool = false,
    drained: bool = false,
    peer_eof: bool = false,
    incoming: HttpBuf = HttpBuf {},
    outgoing: HttpBuf = HttpBuf {},
    read_at: i64 = 0,
    write_at: i64 = 0,
    read_event: u32 = 1,
    write_event: u32 = 4,
    write_deadline: i64 = 0,
    poll_start: i64 = 0,
}

fn relay_open(r: TlsRelay&, config: const TlsConfig&, net: i64) -> i64 {
    if !tls_accept(r.stream,config,net) { return -1; }
    var pair: u8[8] = [0;8];
    if tls_pair(pair) != 0 { tls_close(r.stream); return -1; }
    r.net = net;
    r.local = binary::u32le(pair,0);
    return binary::u32le(pair,4);
}

fn relay_detach(r: const TlsRelay&) {
    if r.net >= 0 { close_file(r.net); close_file(r.local); }
}

fn relay_close(ctx: Preview2&, r: TlsRelay&) {
    if r.net < 0 { return; }
    // A close-delimited HTTP/1.0 body has no length or final chunk.
    // close_notify would tell the client an aborted body was complete.
    tls_close(r.stream,r.drained && !r.truncated);
    relay_detach(r);
    free_http_block(ctx,r.incoming);
    free_http_block(ctx,r.outgoing);
    r = TlsRelay {};
}

fn relay_poll(r: TlsRelay&, poll: u8[>..]&, wake: i64&) {
    r.poll_start = poll.len;
    var net: u32 = 0;
    var local: u32 = 0;
    if !r.ready {
        net = if r.stream.interest == 0 { 1 } else { r.stream.interest };
    } else {
        if r.outgoing.len == 0 { local = 1; }
        else {
            net = r.write_event;
            if r.write_deadline < wake { wake = r.write_deadline; }
        }
        if !r.ending && !r.peer_eof {
            if r.incoming.len != 0 { local |= 4; }
            else if r.outgoing.len == 0 {
                net |= r.read_event;
                if tls_pending(r.stream) { wake = 0; }
            }
        }
    }
    binary::write_u32le(poll,if net == 0 { 0xffffffff } else { r.net as u32 });
    binary::write_u32le(poll,net);
    binary::write_u32le(poll,if local == 0 { 0xffffffff } else { r.local as u32 });
    binary::write_u32le(poll,local);
}

// Keep at most one plaintext record queued in either direction. Never
// append to an outstanding SSL_write. Its retry has the same bytes and
// length, even when the arena has moved since the previous poll.
fn relay_step(ctx: Preview2&, r: TlsRelay&, poll: const u8[:], now: i64, timeout: i64) -> bool {
    let net = poll[r.poll_start+6];
    let local = poll[r.poll_start+14];
    if r.outgoing.len > 0 && now >= r.write_deadline { return false; }
    if local == 0 && net == 0 && !tls_pending(r.stream) { return true; }
    if !r.ready {
        let status = tls_handshake(r.stream,true);
        if status == -2 { return true; }
        if status != -1 { return false; }
        r.ready = true;
    }
    var buf: u8[16384] = [0;16384];
    var empty: u8[0] = [];
    if r.outgoing.len == 0 && local != 0 {
        let n = native_recv(r.local,buf,empty);
        if n == 0 { r.drained = r.ending; return false; }
        if n < 0 && n != -11 && n != -4 { return false; }
        if n > 0 {
            http_put(ctx,r.outgoing,buf[..n]);
            r.write_at = 0;
            r.write_deadline = now+timeout;
        }
    }
    if r.outgoing.len != 0 {
        let n = tls_write(r.stream,http_bytes(ctx,r.outgoing)[r.write_at..]);
        if n == -11 { r.write_event = r.stream.interest; }
        else if n <= 0 { return false; }
        else {
            r.write_at += n;
            if r.write_at == r.outgoing.len { r.outgoing.len = 0; }
            r.write_event = 4;
        }
    }
    if r.ending || r.peer_eof { return true; }
    if r.incoming.len == 0 && r.outgoing.len == 0 && (net != 0 || tls_pending(r.stream)) {
        let n = tls_read(r.stream,buf);
        if n == -11 { r.read_event = r.stream.interest; }
        else if n < 0 { return false; }
        else if n == 0 {
            // TLS close_notify ends the peer's write direction. A response
            // already in progress may still have bytes to send.
            var addr: u8[28] = [0;28];
            let _ = native_socket(7,r.local,1,addr);
            r.peer_eof = true;
            return true;
        } else {
            r.read_event = 1;
            http_put(ctx,r.incoming,buf[..n]);
            r.read_at = 0;
        }
    }
    if r.incoming.len != 0 {
        let n = native_send(r.local,http_bytes(ctx,r.incoming)[r.read_at..],"");
        if n == -11 || n == -4 { return true; }
        if n <= 0 { return false; }
        r.read_at += n;
        if r.read_at == r.incoming.len { r.incoming.len = 0; }
    }
    return true;
}
