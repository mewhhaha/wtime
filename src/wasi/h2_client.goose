namespace wwasi;

import http2.client;
import wasi.native;
import wasi.tls;
import wasi.tls_types;

struct H2Exchange {
    key: u64,
    id: u32,
}

// Borrow a connected nonblocking socket. The caller owns its lifetime and
// supplies the wakeup policy. No other request waits for a body consumer.
root struct H2ClientSocket {
    client: wh2::Client&,
    fd: i64,
    input: u8[>..] = [],
    offset: i64 = 0,
    written: i64 = 0,
    closed: bool = false,
    // These are empty for an externally supplied h2c transport.
    tls: TlsStream = TlsStream {},
    retry: i64 = 0,
    authority: u8[..512] = "",
    replies: H2Exchange[>..<] = [],
    last_use: i64 = 0,
}

fn h2_client_interest(io: const H2ClientSocket&) -> u32 {
    if io.closed { return 0; }
    if io.retry != 0 { return io.tls.interest; }
    var events: u32 = if io.client.wire.len < 262144 && io.client.failure == 0 { 1 } else { 0 };
    if io.written < io.client.wire.len { events |= 4; }
    events |= io.tls.interest;
    return events;
}

fn h2_client_flush(io: H2ClientSocket&) -> i64 {
    if io.written == io.client.wire.len { return 0; }
    var n: i64 = 0;
    if io.tls.session != 0 {
        // Retrying SSL_write must not include frames added in the interim.
        if io.retry == 0 { io.retry = io.client.wire.len; }
        n = tls_write(io.tls,io.client.wire[io.written..io.retry]);
        if n != -11 { io.retry = 0; }
    } else { n = native_send(io.fd,io.client.wire[io.written..],""); }
    if n == -11 || n == -4 { return 0; }
    if n <= 0 { return -1; }
    io.written += n;
    if io.written == io.client.wire.len {
        io.client.wire.clear();
        io.written = 0;
    }
    return 1;
}

// 1 means progress (poll again), 0 means arm the socket and timer, -1
// means disconnect. DATA and PONG use offsets into input until next poll.
fn h2_client_step(io: H2ClientSocket&, now: i64, e: wh2::ClientEvent&) -> i64 {
    e = wh2::ClientEvent {};
    if io.closed { return -1; }
    if wh2::client_expire(io.client,now,e) { return 1; }
    let stalled = io.client.wire.len > 131072;
    let progress = h2_client_flush(io);
    if stalled && io.client.wire.len == 0 && io.client.failure == 0 {
        e.kind = wh2::ClientEventKind.Writable;
        return 1;
    }
    if progress < 0 { return -1; }
    if io.retry != 0 { return 0; }
    if (h2_client_interest(io)&1) == 0 {
        if io.client.wire.len == 0 { return -1; }
        return progress;
    }
    let consumed = wh2::client_receive(io.client,io.input[io.offset..],now,e);
    if consumed < 0 { e = wh2::ClientEvent {}; return 1; }
    if consumed > 0 {
        e.start += io.offset;
        e.end += io.offset;
        io.offset += consumed;
        return 1;
    }
    if io.offset > 0 {
        let n = io.input.len-io.offset;
        if n > 0 { io.input[..n].move_from(io.input[io.offset..]); }
        io.input.resize(n,0);
        io.offset = 0;
    }
    var empty: u8[0] = [];
    let start = io.input.len;
    io.input.resize(start+16384,0);
    let read = if io.tls.session != 0 { tls_read(io.tls,io.input[start..]) }
        else { native_recv(io.fd,io.input[start..],empty) };
    if read > 0 { io.input.resize(start+read,0); return 1; }
    io.input.resize(start,0);
    if read == -11 || read == -4 { return progress; }
    return -1;
}

fn h2_client_poll(io: H2ClientSocket&, now: i64, e: wh2::ClientEvent&) -> i64 {
    if !io.closed {
        let rc = h2_client_step(io,now,e);
        if rc >= 0 { return rc; }
        io.closed = true;
        if io.client.failure == 0 { io.client.failure = 2; }
    }
    if wh2::client_expire(io.client,now,e) { return 1; }
    return -1;
}
