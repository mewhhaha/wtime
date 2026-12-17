namespace wwasi;

import wasi.http_backend;
import wasi.http_job;

import std;
import http2.config;
import wasi.pool;
import binary;
import os;
import runtime.store;
import wasi.native;
import wasi.socket_io;
import wasi.filesystem;

struct HttpServerConfig {
    trusted_bundle: bool = false,
    spectre: bool = false,
    enable_http2: bool = true,
    // Inherit the Preview 2 header budget unless the caller sets a tighter limit.
    http2: wh2::H2Config = wh2::H2Config { max_header_list_size: 0xffffffff, .. },
    workers: u64 = 1,
    pooling_max_instances: u32 = 0,
    shared_pool: SlotPool = SlotPool {},
    limits: wrt::ExecutionLimits = wrt::ExecutionLimits {},
    // A readable descriptor asks the listener to stop. The embedding owns it.
    shutdown_fd: i64 = -1,
    shutdown_timeout_ns: i64 = 30000000000,
    log_shutdown: bool = false,
    access_log: bool = false,
    max_requests: i64 = -1,
    max_requests_per_connection: i64 = 100,
    max_concurrent_connections: i64 = 64,
    keep_alive_ns: i64 = 2000000000,
    read_timeout_ns: i64 = 15000000000,
    write_timeout_ns: i64 = 15000000000,
}

// Byte slices are valid for the duration of the callback. Copy any
// fields that the embedding wants to retain past this request.
struct HttpRequestMetrics {
    method: const u8[:],
    path: const u8[:],
    status: u16,
    duration_ns: i64,
    bytes_in: i64,
    bytes_out: i64,
    protocol: const u8[:],
    worker_id: i64,
    error: const u8[:],
}

fn http_access_log(a: HttpRequestMetrics) {
    let us = (a.duration_ns+500)/1000;
    var line: u8[>..] = [];
    format(line,"wtime-run: access worker=",a.worker_id," proto=",a.protocol,
        " method=",a.method," path=",a.path,
        " status=",a.status," duration_ms=",us/1000,".");
    if us%1000 < 100 { line.push('0'); }
    if us%1000 < 10 { line.push('0'); }
    format(line,us%1000," bytes_in=",a.bytes_in," bytes_out=",a.bytes_out);
    if a.error.len > 0 {
        line.append(" error=\"");
        for c in a.error {
            if c == 10 { line.append("\\n"); }
            else if c == 13 { line.append("\\r"); }
            else if c == 9 { line.append("\\t"); }
            else if c == 0 { line.append("\\0"); }
            else if c < 32 || c == 127 { line.push('?'); }
            else {
                if c == 34 || c == 92 { line.push(92); }
                line.push(c);
            }
        }
        line.push(34);
    }
    line.push(10);
    write_stderr(line);
}

// Each listener worker owns one poll loop and a share of the connection
// limit. The parent owns the caller's callback and the total request cap.
// Private control channels carry claims and completed reports.
struct HttpWorker {
    accept_gate: i64 = -1,
    digest: u8[32] = [0;32],
    id: i64 = 0,
    channel: i64 = -1,
    shared_pool: SlotPool = SlotPool {},
    demand: SlotRequest = SlotRequest {},
    collect: bool = false,
    capped: bool = false,
    trace_drain: bool = false,
    served: i64 = 0,
    stop_at: i64 = -1,
    failed: bool = false,
}

struct HttpReservations {
    requests: i64 = 0,
    bridges: i64 = 0,
}

struct HttpChild {
    held: HttpReservations = HttpReservations {},
    pid: i64,
    fd: i64,
}

let CLAIM: u8 = 1;
let GRANT: u8 = 2;
let FINAL_GRANT: u8 = 3;
let CAP: u8 = 4;
let DRAIN: u8 = 5;
let METRICS: u8 = 6;

// A handler may first use the Preview 1 scratch memory well after
// admission. The parent owns the reservation so cancellation releases it
// even if the child dies between receiving the grant and sending a result.
let BRIDGE_REQUEST: u8 = 7;

// Re-exec workers cannot share a process-local dispatch semaphore. Charge
// the original listener's pool, tracking the balance on each control channel
// so cancellation can reclaim outstanding reservations. Linux inherits
// eventfds directly and never needs these messages.
let TAKE_REQUEST: u8 = 8;
let TAKE_BRIDGE: u8 = 9;
let DROP_REQUEST: u8 = 10;
let DROP_BOTH: u8 = 11;
let SLOT_RESULT: u8 = 12;
// Ordered after the listener's final metrics and reservation releases.
let LISTENER_DONE: u8 = 13;

fn trace_drain(enabled: bool, stage: const u8[:], id: i64, value: i64) {
    if !enabled { return; }
    var line: u8[>..] = [];
    format(line,"wtime-run: drain ",stage," worker=",id," value=",value,"\n");
    write_stderr(line);
}

fn http_notice(w: HttpWorker&, packet: const u8[:]) -> bool {
    if packet.len == 1 && packet[0] == CAP { w.capped = true; return true; }
    if packet.len == 9 && packet[0] == DRAIN {
        w.stop_at = binary::u64le(packet,1) as! i64;
        return true;
    }
    return false;
}

fn reserve_http(w: HttpWorker&, bridge: bool) -> i64 {
    if w.shared_pool.limit == 0 { return 0; }
    if !HTTP_REEXEC || w.channel < 0 {
        if bridge { return take_slots(w.shared_pool,SlotRequest { memories: 1,.. }); }
        return take_slots(w.shared_pool,w.demand);
    }
    let op = if bridge { TAKE_BRIDGE } else { TAKE_REQUEST };
    if !send_packet(w.channel,[op]) { return -1; }
    var reply: u8[9] = [0;9];
    loop {
        let n = read_packet(w.channel,reply);
        if n == 2 && reply[0] == SLOT_RESULT { return reply[1] as i64; }
        // A cap or drain broadcast stops new requests. This request
        // already won admission, so wait for its separate pool decision.
        if n <= 0 || !http_notice(w,reply[..n]) { return -1; }
    }
}

fn http_pool_event(w: HttpWorker&, channel: i64, held: HttpReservations&, op: u8) -> bool {
    if w.shared_pool.limit == 0 { return false; }
    if op == TAKE_REQUEST || op == TAKE_BRIDGE {
        let bridge = op == TAKE_BRIDGE;
        if bridge && held.bridges >= held.requests { return false; }
        let rc = reserve_http(w,bridge);
        if rc < 0 { w.failed = true; return false; }
        if rc == 0 {
            if bridge { held.bridges += 1; } else { held.requests += 1; }
        }
        return send_packet(channel,[SLOT_RESULT,rc as u8]);
    }
    if op != DROP_REQUEST && op != DROP_BOTH { return false; }
    if held.requests == 0 || (op == DROP_BOTH && held.bridges == 0) ||
        (op == DROP_REQUEST && held.requests == held.bridges) { return false; }
    held.requests -= 1;
    if op == DROP_BOTH { held.bridges -= 1; }
    release_http_slot(w,op == DROP_BOTH);
    return !w.failed;
}

fn reclaim_http(w: HttpWorker&, held: HttpReservations&) {
    while held.requests > 0 {
        release_http_slot(w,held.bridges > 0);
        held.requests -= 1;
        if held.bridges > 0 { held.bridges -= 1; }
    }
}

fn grant_bridge(w: HttpWorker&, channel: i64, held: bool&) -> bool {
    if held || w.shared_pool.limit == 0 { return false; }
    let rc = reserve_http(w,true);
    if rc < 0 { w.failed = true; return false; }
    held = rc == 0;
    return send_packet(channel,[BRIDGE_REQUEST,if held { 1 } else { 0 }]);
}

fn release_http_slot(w: HttpWorker&, bridge: bool = false) {
    if w.shared_pool.limit == 0 { return; }
    if HTTP_REEXEC && w.channel >= 0 {
        let op = if bridge { DROP_BOTH } else { DROP_REQUEST };
        if !send_packet(w.channel,[op]) { w.failed = true; }
        return;
    }
    var held = w.demand;
    if bridge { held.memories += 1; }
    if !return_slots(w.shared_pool,held) { w.failed = true; }
}

fn acquire_http_slot(w: HttpWorker&, cause: u8[>..]&) -> bool {
    let rc = reserve_http(w,false);
    if rc == 0 { return true; }
    if rc < 0 { w.failed = true; return false; }
    format(cause,"component error: maximum concurrent ",slot_name(rc)," limit of ",w.shared_pool.limit," reached");
    return false;
}

fn drain_deadline(options: HttpServerConfig) -> i64 {
    if options.log_shutdown { write_stderr("wtime-run: shutdown signal received, draining active connections...\n"); }
    let now = clock_ns();
    let max: i64 = 9223372036854775807;
    return if options.shutdown_timeout_ns < max-now { now+options.shutdown_timeout_ns } else { max };
}

// A cap or shutdown notification can race a claim. A notification
// terminates admission even if we were expecting a grant.
fn http_admission(w: HttpWorker&, claiming: bool) -> bool {
    var reply: u8[9] = [0;9];
    let n = read_packet(w.channel,reply);
    if n > 0 && http_notice(w,reply[..n]) { return false; }
    if claiming && n == 1 {
        if reply[0] == GRANT { return true; }
        if reply[0] == FINAL_GRANT { w.capped = true; return true; }
    }
    w.failed = true;
    return false;
}

fn claim_request(w: HttpWorker&, limit: i64, already_readable: bool = false) -> bool {
    if w.capped { return false; }
    // A ready request can spend the last part of the grace period in
    // parsing, or the host may have requested an immediate shutdown.
    if w.stop_at >= 0 && (!already_readable || w.channel >= 0 || clock_ns() >= w.stop_at) { return false; }
    if limit < 0 { return true; }
    if w.channel >= 0 {
        if !send_packet(w.channel,[CLAIM]) { w.failed = true; return false; }
        return http_admission(w,true);
    }
    w.served += 1;
    w.capped = w.served >= limit;
    return true;
}

// A single packet holds the fixed 32-byte prefix, a 256-byte method,
// an 8192-byte target and up to 320 bytes of diagnostic text.
fn send_metrics(fd: i64, m: HttpRequestMetrics) -> bool {
    var header: u8[>..] = [];
    header.push(METRICS);
    header.push(if m.protocol == "HTTP/1.0" { 0 } else if m.protocol == "HTTP/2" { 2 } else { 1 });
    binary::write_u16le(header,m.status);
    binary::write_i64le(header,m.duration_ns);
    binary::write_i64le(header,m.bytes_in);
    binary::write_i64le(header,m.bytes_out);
    binary::write_u16le(header,m.method.len as u16);
    binary::write_u16le(header,m.path.len as u16);
    header.append(m.method);
    header.append(m.path);
    header.append(m.error);
    return send_packet(fd,header);
}

fn receive_metrics<H>(id: i64, header: const u8[:], log: bool) -> bool {
    let code, _ = binary::read_u16le(header,2);
    let elapsed, _ = binary::read_i64le(header,4);
    let received, _ = binary::read_i64le(header,12);
    let sent, _ = binary::read_i64le(header,20);
    let method, _ = binary::read_u16le(header,28);
    let path, _ = binary::read_u16le(header,30);
    let split = 32+(method as i64);
    let end = split+path;
    if method > 256 || path > 8192 || end > header.len || header.len-end > 320 { return false; }
    let m = HttpRequestMetrics {
        method: header[32..split], path: header[split..end], status: code, duration_ns: elapsed,
        bytes_in: received, bytes_out: sent, protocol: if header[1] == 0 { "HTTP/1.0" } else if header[1] == 2 { "HTTP/2" } else { "HTTP/1.1" },
        worker_id: id, error: header[end..],
    };
    if log { http_access_log(m); }
    H(m);
    return true;
}

fn worker_count(options: HttpServerConfig) -> i64 {
    let cap = if options.max_concurrent_connections < 1 { 1 } else { options.max_concurrent_connections };
    let requested = if options.workers == 0 { native_parallelism() as u64 } else { options.workers };
    return if requested > (cap as u64) { cap } else { requested as i64 };
}

fn stop_workers(children: HttpChild[:]) {
    for c in children {
        if c.fd >= 0 {
            close_file(c.fd);
            let _ = native_cancel_worker(c.pid);
        }
    }
}

// Return the child index in a worker and count in the coordinator.
fn start_workers(listener: i64, children: HttpChild[>..]&, count: i64, worker: HttpWorker&) -> i64 {
    for i in count {
        var channel: u8[4] = [0;4];
        var job: u8[>..] = [];
        if HTTP_REEXEC {
            job_header(job,LISTENER_JOB,i,worker.digest);
            job.push(if trace_listeners() { 1 } else { 0 });
        }
        let child = worker_begin(listener,job,channel,worker.accept_gate);
        if child < 0 { stop_workers(children); return -1; }
        let fd, _ = binary::read_u32le(channel,0);
        if child == 0 {
            for c in children { close_file(c.fd); }
            worker.id = i;
            worker.channel = fd as i64;
            return i;
        }
        children.push(HttpChild { pid: child, fd: fd as i64, .. });
    }
    return count;
}

fn coordinate_http<H>(children: HttpChild[:], worker: HttpWorker&, options: HttpServerConfig) -> i32 {
    var active = children.len;
    var served: i64 = 0;
    var draining = false;
    let trace = trace_listeners();
    var poll: u8[>..] = [];
    var empty: u8[0] = [];
    var msg: u8[8800] = [0;8800];
    while active > 0 {
        poll.clear();
        for c in children {
            binary::write_u32le(poll,c.fd as! u32);
            binary::write_u32le(poll,1);
        }
        let signal = poll.len;
        let watch = !draining && options.shutdown_fd >= 0;
        if watch {
            binary::write_u32le(poll,options.shutdown_fd as u32);
            binary::write_u32le(poll,1);
        }
        let ready = poll_network(poll,-1);
        if ready == -4 { continue; }
        if ready < 0 { return 1; }
        if watch && poll[signal+6] != 0 {
            if (poll[signal+6] & 32) != 0 { return 1; }
            draining = true;
            var stop: u8[>..] = [];
            stop.push(DRAIN);
            binary::write_i64le(stop,drain_deadline(options));
            for c,j in children {
                if c.fd < 0 { continue; }
                let sent = send_packet(c.fd,stop);
                trace_drain(trace,"sent",j,if sent { 1 } else { 0 });
            }
        }
        for i in children.len {
            let c = children[i];
            if c.fd < 0 { continue; }
            // Process exit does not imply a readable Winsock frame. Read
            // only on socket readiness and reap after the final packet.
            if poll[i*8+6] == 0 && poll[i*8+7] == 0 { continue; }
            if draining { trace_drain(trace,"ready",i,poll[i*8+6]); }
            let n = read_packet(c.fd,msg);
            if draining { trace_drain(trace,"packet",i,if n > 0 { msg[0] as i64 } else { n }); }
            if n == 0 || n == -104 || (HTTP_REEXEC && n == 1 && msg[0] == LISTENER_DONE) {
                close_file(c.fd);
                children[i].fd = -1;
                active -= 1;
                if HTTP_REEXEC { reclaim_http(worker,children[i].held); }
                trace_drain(trace,"joining",i,active);
                let status = native_request_worker(c.pid,empty);
                trace_drain(trace,"joined",i,status);
                if status != 0 { return 1; }
            } else if HTTP_REEXEC && n == 1 && msg[0] >= TAKE_REQUEST {
                if !http_pool_event(worker,c.fd,children[i].held,msg[0]) { return 1; }
            } else if n >= 32 && msg[0] == METRICS {
                if !receive_metrics(i,msg[..n],options.access_log,H) { return 1; }
            } else if n == 1 && msg[0] == CLAIM {
                if draining || served >= options.max_requests { continue; }
                served += 1;
                if served == options.max_requests {
                    for j in children.len {
                        let reply = if j == i { FINAL_GRANT } else { CAP };
                        if !send_packet(children[j].fd,[reply]) { return 1; }
                    }
                } else if !send_packet(c.fd,[GRANT]) { return 1; }
            } else { return 1; }
        }
    }
    return 0;
}
