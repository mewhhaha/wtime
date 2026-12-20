namespace wwasi;

import wasi.http_backend;

import std;
import os;
import binary;
import wasi.native;
import wasi.context;
import wasi.http_fields;
import wasi.http_workers;
import wasi.socket_io;

// Private seqpackets between one handler and its connection owner. Only
// the owner mutates HPACK state and flow-control windows. A pull permits
// exactly one upload packet so a slow guest cannot stall other streams.
let H2_PULL: u8 = 1;
let H2_BODY: u8 = 2;
let H2_FINISH: u8 = 3;
let H2_HEAD: u8 = 4;
let H2_ABORT: u8 = 5;

fn h2_publish(tx: HttpTransport&, status: u64, headers: const u8[:], body: const u8[:],
    trailers: const u8[:], finish: bool) -> bool {
    if tx.complete { return true; }
    var packet: u8[>..] = [];
    let suppress = tx.head || status == 204 || status == 304;
    if !tx.committed {
        packet.push(H2_HEAD);
        binary::write_u16le(packet,status as u16);
        packet.append(headers);
        if tx.head && status != 204 && status != 304 {
            var length = false;
            var hp: i64 = 0;
            while hp < headers.len {
                let ne, ve = header_bounds(headers, hp);
                if headers[hp..ne] == "content-length" { length = true; }
                hp = ve + 1;
            }
            if !length {
                packet.append("content-length");
                packet.push(0);
                format(packet,body.len);
                packet.push(0);
            }
        }
        if !send_packet(tx.fd,packet) { return false; }
        tx.status = status;
        tx.committed = true;
    }
    if !suppress {
        var offset: i64 = 0;
        while offset < body.len {
            let end = if body.len-offset > 16384 { offset+16384 } else { body.len };
            packet.clear();
            packet.push(H2_BODY);
            packet.append(body[offset..end]);
            if !send_packet(tx.fd,packet) { return false; }
            tx.written += end-offset;
            offset = end;
        }
    }
    if finish {
        packet.clear();
        packet.push(H2_FINISH);
        if !suppress { packet.append(trailers); }
        if !send_packet(tx.fd,packet) { return false; }
        tx.complete = true;
    }
    return true;
}

// HTTP/1 uses its completion channel. HTTP/2 shares the stream channel
// with upload pulls. At most one upload packet can precede the reply.
fn request_http_bridge(ctx: Preview2&) -> bool {
    let fd = ctx.bridge_channel;
    if !send_packet(fd,[BRIDGE_REQUEST]) { return false; }
    let tx = &ctx.transport;
    var packet: u8[>..] = [];
    packet.resize(if tx.pull_pending { 65537 } else { 2 },0);
    loop {
        let n = read_packet(fd,packet);
        if n == 2 && packet[0] == BRIDGE_REQUEST { return packet[1] == 1; }
        if n <= 0 || !tx.pull_pending || tx.queued_upload.len > 0 { return false; }
        if packet[0] != H2_BODY && packet[0] != H2_FINISH { return false; }
        http_put(ctx,tx.queued_upload,packet[..n]);
    }
}

fn h2_read_upload(ctx: Preview2&, m: HttpMessage&, blocking: bool) -> bool {
    let tx = &ctx.transport;
    var packet: u8[>..] = [];
    while tx.reading {
        if m.exchange.discard { m.pos = m.body.len; }
        if m.pos < m.body.len { return true; }
        m.exchange.consumed += m.body.len;
        m.body.len = 0;
        m.pos = 0;
        if !tx.pull_pending {
            if !send_packet(tx.fd,[H2_PULL]) { break; }
            tx.pull_pending = true;
        }
        var n: i64 = 0;
        if tx.queued_upload.len != 0 {
            packet.clear();
            packet.append(http_bytes(ctx,tx.queued_upload));
            n = packet.len;
            free_http_block(ctx,tx.queued_upload);
            tx.queued_upload = HttpBuf {};
        } else {
            let left = io_deadline(ctx,tx.read_deadline)-clock_ns();
            if left <= 0 { tx.read_error = 9; break; }
            let ready = wait_socket(tx.fd,1,if !blocking { 0 } else if left > 1000000000 { 1000 } else { (left+999999)/1000000 });
            if ready == -4 { continue; }
            if ready < 0 { break; }
            if ready == 0 {
                if !blocking { return false; }
                continue;
            }
            if packet.len < 65537 { packet.resize(65537,0); }
            n = read_packet(tx.fd,packet);
            if n < 1 { break; }
        }
        tx.pull_pending = false;
        if packet[0] == H2_FINISH {
            http_put(ctx,m.trailers,packet[1..n]);
            tx.reading = false;
            return true;
        }
        if packet[0] != H2_BODY { break; }
        http_put(ctx,m.body,packet[1..n]);
    }
    if tx.reading {
        if tx.read_error < 0 { tx.read_error = 7; }
        m.error = tx.read_error;
        tx.reading = false;
    }
    return true;
}
