namespace wwasi;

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
            each_header(headers) { k,v => if k == "content-length" { length = true; } };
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
        let left = io_deadline(ctx,tx.read_deadline)-clock_ns();
        if left <= 0 { tx.read_error = 9; break; }
        let ready = wait_socket(tx.fd,1,if !blocking { 0 } else if left > 1000000000 { 1000 } else { (left+999999)/1000000 });
        if ready == -4 { continue; }
        if ready < 0 { break; }
        if ready == 0 {
            if !blocking { return false; }
            continue;
        }
        if packet.len == 0 { packet.resize(65537,0); }
        let n = read_packet(tx.fd,packet);
        tx.pull_pending = false;
        if n < 1 { break; }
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
