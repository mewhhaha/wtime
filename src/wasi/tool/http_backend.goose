namespace wwasi;

import os;
import std;
import binary;
import wasi.native;
import wasi.http_platform;
import wasi.socket_io;
import wasi.network_platform;
import wasi.channel;
import wasi.file_platform;

let HTTP_REEXEC = true;
let SERIAL_ACCEPT = DESK_WIN;
// A listener polls a shared accept socket alongside a private TCP
// control stream. On Windows check the stream itself after an idle
// wait. Never start a blocking packet read based on process state.
fn listener_packet_queued(fd: i64) -> bool {
    return DESK_WIN && net_available(fd,false) >= 5;
}

fn trace_listeners() -> bool { return worker_trace_enabled(); }

let WORKER_MARK = "wtime-http-worker";
let STREAM_MARK = "wtime-http-stream";

fn http_child() -> bool {
    let a = args();
    return a.len > 0 && (a[0] == WORKER_MARK || a[0] == STREAM_MARK);
}

// One reader and one writer per endpoint. Use a single bounded deadline
// across partial sends and receives, including the length prefix.
fn channel_write(fd: i64, data: const u8[:], deadline: i64) -> bool {
    var pos: i64 = 0;
    while pos < data.len {
        let n = native_send(fd,data[pos..],"");
        if n > 0 { pos += n; continue; }
        let left = deadline-clock_ns();
        if left <= 0 { return false; }
        if n == -4 { continue; }
        if n != -11 || wait_socket(fd,4,(left+999999)/1000000) <= 0 { return false; }
    }
    return true;
}

fn channel_read(fd: i64, data: u8[:], deadline: i64) -> i64 {
    var pos: i64 = 0;
    var empty: u8[0] = [];
    while pos < data.len {
        let n = native_recv(fd,data[pos..],empty);
        if n > 0 { pos += n; continue; }
        if n == 0 { return if pos == 0 { 0 } else { -5 }; }
        let left = deadline-clock_ns();
        if left <= 0 { return -110; }
        if n == -4 { continue; }
        if n != -11 { return -5; }
        let rc = wait_socket(fd,1,(left+999999)/1000000);
        if rc == 0 { return -110; }
        if rc < 0 && rc != -4 { return -5; }
    }
    return pos;
}

fn send_packet(fd: i64, data: const u8[:]) -> bool {
    if data.len == 0 || data.len > 1048576 { return false; }
    var buf: u8[>..] = [];
    binary::write_u32le(buf,data.len as u32);
    buf.append(data);
    return channel_write(fd,buf,clock_ns()+15000000000);
}

fn packet_length(fd: i64, deadline: i64) -> i64 {
    var head: u8[4] = [0;4];
    let rc = channel_read(fd,head,deadline);
    if rc <= 0 { return rc; }
    let n = binary::u32le(head,0) as i64;
    return if n > 0 && n <= 1048576 { n } else { -90 };
}

fn read_packet(fd: i64, data: u8[:]) -> i64 {
    let deadline = clock_ns()+15000000000;
    let n = packet_length(fd,deadline);
    if n <= 0 { return n; }
    if n > data.len { return -90; }
    return channel_read(fd,data[..n],deadline);
}

fn worker_begin(fd: i64, data: const u8[:], channel: u8[:], accept_gate: i64 = -1) -> i64 {
    var pair: u8[8] = [0;8];
    if stream_pair(pair) != 0 { return -1; }
    let local = binary::u32le(pair,0) as i64;
    let peer = binary::u32le(pair,4) as i64;
    let child = desktop_start(peer,fd,if fd < 0 { STREAM_MARK } else { WORKER_MARK });
    // Darwin has already duplicated the socket at spawn. On Windows we
    // must keep the original open until WSASocket completes in the child.
    // That also hides EOF, so check the child handle during the wait.
    if !DESK_WIN { let _ = native_ctl(peer,0,0); }
    var ack: u8[1] = [0];
    let deadline = clock_ns()+10000000000;
    var ok = false;
    while child > 0 {
        let now = clock_ns();
        if now >= deadline { break; }
        let until = if DESK_WIN && deadline-now > 50000000 { now+50000000 } else { deadline };
        let rc = channel_read(local,ack,until);
        if rc == -110 && DESK_WIN && !worker_exited(child) { continue; }
        ok = rc == 1 && ack[0] == 1;
        break;
    }
    if DESK_WIN { let _ = native_ctl(peer,0,0); }
    // Transfer the semaphore only to listener processes, after the socket
    // handshake. The handle is valid in that child and is not inheritable.
    var job: u8[>..] = [];
    if ok && accept_gate >= 0 {
        let handle = desktop_copy_gate(child,accept_gate);
        ok = handle > 0;
        job.append(data);
        binary::write_u64le(job,handle as! u64);
    }
    if ok && (if accept_gate >= 0 { send_packet(local,job) } else { send_packet(local,data) }) {
        channel[..4].move_from(pair[..4]);
        return child;
    }
    let _ = native_ctl(local,0,0);
    if child > 0 {
        let code = desktop_join(child,!worker_exited(child));
        var line: u8[>..] = [];
        format(line,"wtime-run: HTTP worker failed during ",if ok { "dispatch" } else { "startup" }," (exit ",code,")\n");
        write_stderr(line);
    } else { write_stderr("wtime-run: HTTP worker launch failed\n"); }
    return -1;
}

fn worker_receive(data: u8[>..]&) -> i64,i64 {
    let a = args();
    let both = a[0] == WORKER_MARK;
    let ctl,fd = desktop_receive(both);
    let deadline = clock_ns()+15000000000;
    if ctl < 0 || (both && fd < 0) || !channel_write(ctl,[1],deadline) { return -1,-1; }
    let n = packet_length(ctl,deadline);
    if n <= 0 { return -1,-1; }
    data.resize(n,0);
    if channel_read(ctl,data,deadline) != n { return -1,-1; }
    return ctl,fd;
}
