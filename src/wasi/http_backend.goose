namespace wwasi;

import wasi.native;

let HTTP_REEXEC = false;
let SERIAL_ACCEPT = false;

fn listener_packet_queued(fd: i64) -> bool { return false; }
fn trace_listeners() -> bool { return false; }

fn http_child() -> bool { return false; }
fn worker_begin(fd: i64, data: const u8[:], channel: u8[:], accept_gate: i64 = -1) -> i64 {
    return native_request_worker(0,channel);
}
fn worker_receive(data: u8[>..]&) -> i64,i64 { return -1,-1; }

fn send_packet(fd: i64, data: const u8[:]) -> bool {
    loop {
        let n = native_send(fd,data,"");
        if n != -4 { return n == data.len; }
    }
}

fn read_packet(fd: i64, data: u8[:]) -> i64 {
    var empty: u8[0] = [];
    loop {
        let n = native_recv(fd,data,empty);
        if n != -4 { return n; }
    }
}
