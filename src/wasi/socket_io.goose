namespace wwasi;

import std;
import os;
import binary;
import dictionary;
import runtime.store;
import wasi.context;
import wasi.native;

fn wait_socket(fd: i64, events: u32, timeout: i64) -> i64 {
    var buf: u8[>..] = [];
    binary::write_u32le(buf, fd as u32);
    binary::write_u32le(buf, events);
    return native_socket(9, 0, timeout, buf);
}

// Rust's nonblocking writer allows one outstanding 64 KiB window. Allocate
// storage only when a send is short, and recycle it with the socket slot.
fn drain_tcp(ctx: Preview2&, sock: Socket&, blocking: bool) -> i64 {
    if sock.write_error != 0 { return sock.write_error; }
    var sent: i64 = 0;
    let limit = io_deadline(ctx,clock_ns()+30000000000);
    while sent < sock.pending {
        let start = sock.buffer;
        let rc = native_send(sock.fd, ctx.send_buffers[start+sent..start+sock.pending], "");
        if rc > 0 { sent += rc; continue; }
        if rc == -4 { continue; }
        if rc == -11 {
            if !blocking { break; }
            if clock_ns() >= limit { break; }
            let _ = wait_socket(sock.fd, 4, 10);
            continue;
        }
        sock.write_error = if rc == 0 { -32 } else { rc };
        sock.pending = 0;
        return sock.write_error;
    }
    sock.pending -= sent;
    if sent != 0 {
        for i in sock.pending { ctx.send_buffers[sock.buffer+i] = ctx.send_buffers[sock.buffer+i+sent]; }
    }
    if sock.pending == 0 { sock.flushing = false; }
    else if blocking { return -110; }
    return 0;
}

fn tcp_capacity(ctx: Preview2&, key: u64) -> i64 {
    let sock = ctx.sockets.get(key);
    if sock {
        let rc = drain_tcp(ctx, sock, false);
        if rc < 0 { return rc; }
        return if sock.flushing { 0 } else { 65536-sock.pending };
    }
    return -9;
}

fn tcp_write(ctx: Preview2&, key: u64, data: const u8[:], blocking: bool, flush: bool) -> i64 {
    let sock = ctx.sockets.get(key);
    if sock {
        if flush { sock.flushing = true; }
        let status = drain_tcp(ctx, sock, blocking);
        if status < 0 { return status; }
        var sent: i64 = 0;
        let limit = io_deadline(ctx,clock_ns()+30000000000);
        while sock.pending == 0 && sent < data.len {
            let rc = native_send(sock.fd, data[sent..], "");
            if rc > 0 { sent += rc; continue; }
            if rc == -4 { continue; }
            if rc == -11 {
                if !blocking { break; }
                if clock_ns() >= limit { return -110; }
                let _ = wait_socket(sock.fd, 4, 10);
                continue;
            }
            sock.write_error = if rc == 0 { -32 } else { rc };
            return sock.write_error;
        }
        if sent < data.len {
            if data.len-sent > 65536-sock.pending { return -11; }
            if sock.buffer < 0 {
                if ctx.free_buffers.len > 0 { sock.buffer = ctx.free_buffers.pop(); }
                else {
                    sock.buffer = ctx.send_buffers.len;
                    ctx.send_buffers.resize(sock.buffer+65536, 0);
                }
            }
            for b in data[sent..] {
                ctx.send_buffers[sock.buffer+sock.pending] = b;
                sock.pending += 1;
            }
        }
        return 0;
    }
    return -9;
}

fn tcp_read(ctx: Preview2&, s: const wrt::Store&, key: u64, data: u8[:], blocking: bool) -> i64 {
    let sock = ctx.sockets.get(key);
    if sock {
        let limit = io_deadline(ctx,clock_ns()+30000000000);
        var empty: u8[0] = [];
        loop {
            let rc = native_recv(sock.fd, data, empty);
            if rc == -4 { continue; }
            if rc == -104 || rc == -32 { return 0; }
            if rc != -11 || !blocking { return rc; }
            if s.cancelled { return -4; }
            if clock_ns() >= limit { return -110; }
            let _ = wait_socket(sock.fd, 1, 10);
        }
    }
    return -9;
}

// Return the pollfd offset, or -1 for operations which can progress now.
// Multiple subscriptions may refer to a single fd and must all be reported.
fn network_event(ctx: Preview2&, key: u64, events: u8[>..]&) -> i64 {
    let wait = ctx.socket_waits.get(key);
    if wait {
        let sock = ctx.sockets.get(wait.key);
        if sock {
            if sock.fd < 0 || (wait.events != 0 && wait.generation != sock.generation) { return -1; }
            var interest = wait.events;
            if interest == 0 {
                if sock.phase == S_LISTENER { interest = 1; }
                else if sock.phase == S_CONNECTING && sock.error == -115 { interest = 4; }
                else { return -1; }
            } else if !sock.udp && interest == 4 && tcp_capacity(ctx, wait.key) != 0 { return -1; }
            let offset = events.len;
            binary::write_u32le(events, sock.fd as u32);
            binary::write_u32le(events, interest);
            return offset;
        }
    }
    return -1;
}

fn poll_network(events: u8[:], timeout: i64) -> i64 {
    var pos: i64 = 0;
    var ready: i64 = 0;
    while pos < events.len {
        let end = if events.len-pos > 2048 { pos+2048 } else { events.len };
        let rc = native_socket(9, 0, if pos == 0 { timeout } else { 0 }, events[pos..end]);
        if rc < 0 { return rc; }
        ready += rc;
        pos = end;
    }
    return ready;
}
