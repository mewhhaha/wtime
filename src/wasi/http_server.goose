namespace wwasi;

import wasi.http_backend;
import wasi.http_job;
import runtime.digest;

import std;
import wasi.pool;
import binary;
import os;
import types.features;
import types.types;
import types.error;
import decode.module;
import runtime.exec;
import runtime.store;
import runtime.budget;
import component.linker;
import component.resource;
import component.error;
import component.instance;
import component.native;
import wasi.store_component;
import wasi.store_machine;
import component.sections;
import component.binary;
import component.semver;
import wasi.context;
import wasi.tls;
import wasi.tls_relay;
import wasi.preview2;
import wasi.preview3;
import wasi.host_call;
import wasi.filesystem;
import wasi.native;
import wasi.sockets;
import wasi.resolver;
import wasi.socket_io;
import wasi.http_fields;
import wasi.http_wire;
import wasi.http_dispatch;
import wasi.http_send;
import wasi.http_workers;
import http2.frame;
import wasi.h2_session;
import wasi.h2_transport;

fn http_reply(out: u8[>..]&, resp: const HttpResponse&, head: bool, old: bool, keep: bool) -> bool {
    let code = resp.status;
    if code < 200 || code > 599 { return false; }
    let chunked = !head && !old && resp.trailers.len > 0;
    http_response_head(out,code,resp.headers,head,keep && !old,resp.body.len,chunked);
    if code == 204 || code == 304 || head { return true; }
    if chunked { http_chunk(out,resp.body,resp.trailers); }
    else { out.append(resp.body); }
    return true;
}

// Request processes inherit the prepared component and pristine WASI
// resource identities. Only the child creates a Store or runs guest code.
root struct HttpTemplate {
    engine: wrt::Engine&,
    context: Preview2&,
}

fn copy_http_environment(store: wrt::Store&, env: const wrt::Store&) {
    store.wasi_stdin.append(env.wasi_stdin);
    store.wasi_inherit_stdin = env.wasi_inherit_stdin;
    store.wasi_env.append(env.wasi_env);
    store.wasi_env_starts.append(env.wasi_env_starts);
    store.host_args_bytes.append(env.host_args_bytes);
    store.host_args_starts.append(env.host_args_starts);
    store.host_args_lens.append(env.host_args_lens);
}

fn http_respond(ctx: Preview2&, env: const wrt::Store&, template: HttpTemplate&, store: wrt::Store&,
    plan: const wcomp::ComponentPre&, req: HttpMessage, response: HttpResponse&, limits: wrt::ExecutionLimits) -> wcomp::ComponentError {
    let eng = &template.engine;
    wrt::store_init(store,eng);
    store.wasi_clock_origin = clock_ns() as! u64;
    copy_http_environment(store,env);
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    wrt::set_execution_limits(store,limits);
    if ctx.interrupt_fd >= 0 {
        store.quantum = 4096;
        store.poll_interrupt = true;
    }
    if plan.native_images.len != 0 && (limits.timeout_ns >= 0 || (!HTTP_REEXEC && ctx.interrupt_fd >= 0)) {
        let word = if HTTP_REEXEC { command_timer(limits.timeout_ns) } else { watch_native_store(ctx.interrupt_fd,limits.timeout_ns) };
        if word <= 0 { return wcomp::canon_error("cannot start request deadline watcher"); }
        store.budget.interrupt_word = word as u64;
    }
    ctx.epoch_deadline = store.epoch_deadline;
    let linked = wcomp::instantiate_prepared(eng,store,plan,inst) { event, params, out =>
        host_call(ctx,store,inst,event,params,out)
    };
    if linked.kind != wcomp::ComponentErrorKind.None {
        wcomp::release_native(inst);
        return wcomp::component_error(linked.kind,linked.message);
    }
    let called = invoke_http_message(eng,store,inst,ctx,req,response) { event, params, out =>
        host_call(ctx,store,inst,event,params,out)
    };
    wcomp::release_native(inst);
    return wcomp::component_error(called.kind,called.message);
}

struct HttpAccess {
    started: i64 = 0,
    received: i64 = 0,
    sent: i64 = 0,
    status: u64 = 0,
    rejected: bool = false,
    error: u8[..320] = "",
}

struct HttpPeer {
    held: HttpReservations = HttpReservations {},
    relay: TlsRelay = TlsRelay {},
    h2: bool = false,
    bridge: bool = false,
    preface: i64 = 0,
    drain_sent: bool = false,
    access: HttpAccess = HttpAccess {},
    worker: i64 = 0,
    channel: i64 = -1,
    fd: i64 = -1,
    requests: i64 = 0,
    request: HttpMessage = HttpMessage {},
    pending: HttpBuf = HttpBuf {},
    output: HttpBuf = HttpBuf {},
    sent: i64 = 0,
    deadline: i64 = 0,
    idle: bool = false,
    interim: bool = false,
    resume_read_deadline: i64 = 0,
    keep: bool = false,
}

// The listener reports only after the handler has finished writing or
// has been cancelled. In multi-worker mode the owning process invokes H.
fn http_report<H>(arena: const Preview2&, peer: HttpPeer&, w: HttpWorker&, log: bool) {
    let a = &peer.access;
    let method = http_bytes(arena,peer.request.method);
    let path = http_bytes(arena,peer.request.path);
    let m = HttpRequestMetrics {
        method: if method.len == 0 { "UNKNOWN" } else { method },
        path: if a.rejected { "" } else { path }, status: a.status as u16,
        duration_ns: clock_ns()-a.started, bytes_in: a.received, bytes_out: a.sent,
        protocol: if !a.rejected && peer.request.exchange.http10 { "HTTP/1.0" } else { "HTTP/1.1" },
        worker_id: w.id, error: a.error,
    };
    if w.channel >= 0 {
        if !send_metrics(w.channel,m) { w.failed = true; }
    } else {
        if log { http_access_log(m); }
        H(m);
    }
    peer.access = HttpAccess {};
}

fn http_close_peer<H>(arena: Preview2&, peer: HttpPeer&, w: HttpWorker&, log: bool) {
    if peer.worker == 0 && !peer.idle {
        // Closing with unread TCP data can reset the connection and hide
        // a response such as 413. Send FIN first, then discard at most
        // 64 KiB already queued. Never wait for more bytes from a client.
        var addr: u8[28] = [0;28];
        let _ = native_socket(7,peer.fd,1,addr);
        var discard: u8[8192] = [0;8192];
        var empty: u8[0] = [];
        for i in 8 {
            if native_recv(peer.fd,discard,empty) <= 0 { break; }
        }
    }
    if HTTP_REEXEC { reclaim_http(w,peer.held); }
    close_file(peer.fd);
    relay_close(arena,peer.relay);
    if peer.worker > 0 {
        close_file(peer.channel);
        let _ = native_cancel_worker(peer.worker);
        if !peer.h2 { release_http_slot(w,peer.bridge); }
        if peer.access.started != 0 {
            peer.access.status = 499;
            peer.access.sent = 0;
            peer.access.error.append("request cancelled before completion");
            http_report(arena,peer,w,log,H);
        }
    }
    recycle_message(arena,peer.request);
    free_http_block(arena, peer.pending);
    free_http_block(arena, peer.output);
    peer = HttpPeer {};
}

fn http_configure(ctx: Preview2&, config: const Preview2&) {
    ctx.stdout_mode = config.stdout_mode;
    ctx.stderr_mode = config.stderr_mode;
    ctx.max_http_headers = config.max_http_headers;
    ctx.max_http_header_bytes = config.max_http_header_bytes;
    ctx.max_http_body_bytes = config.max_http_body_bytes;
    ctx.max_inflight_http_requests = config.max_inflight_http_requests;
    ctx.max_sockets = config.max_sockets;
    ctx.connect_timeout_ns = config.connect_timeout_ns;
    ctx.io_timeout_ns = config.io_timeout_ns;
    ctx.allow_loopback = config.allow_loopback;
    ctx.allow_net = config.allow_net;
    ctx.http_grants.append(config.http_grants);
    ctx.tls = config.tls;
    ctx.tls.server = 0;
    ctx.tls.borrowed = config.tls.client != 0;
}

// Keep the transport buffers separate from the guest resource table. The
// guest can consume a handle, retain a stream or trap without affecting
// another client or a subsequent request on the same connection.
fn http_dispatch_request(arena: Preview2&, peer: HttpPeer&, template: HttpTemplate&, store: wrt::Store&,
    plan: const wcomp::ComponentPre&, config: const Preview2&,
    env: const wrt::Store&, status: u64, options: HttpServerConfig, cause: const u8[:]) {
    let ctx = &template.context;
    let req = peer.request;
    let head = http_bytes(arena,req.method) == "HEAD";
    let old = req.exchange.http10;
    var code = status;
    var response = HttpResponse {};
    var failure: u8[>..] = [];
    failure.append(cause);
    if code == 0 {
        peer.keep = peer.keep && !old && http_persistent(http_bytes(arena,req.headers),old);
        http_configure(ctx,config);
        ctx.mount_names.append(config.mount_names);
        ctx.mounts.append(config.mounts);
        var request = HttpMessage { immutable: true, .. };
        http_put(ctx,request.method,http_bytes(arena,req.method));
        http_put(ctx,request.path,http_bytes(arena,req.path));
        http_put(ctx,request.authority,http_bytes(arena,req.authority));
        http_put(ctx,request.scheme,http_bytes(arena,req.scheme));
        http_put(ctx,request.headers,http_bytes(arena,req.headers));
        http_put(ctx,request.body,http_bytes(arena,req.body));
        http_put(ctx,request.trailers,http_bytes(arena,req.trailers));
        if req.exchange.streaming {
            request.exchange = req.exchange;
            request.exchange.line = HttpBuf {};
            http_put(ctx,request.exchange.line,http_bytes(arena,req.exchange.line));
        }
        ctx.transport = HttpTransport { h2: peer.h2, reading: req.exchange.streaming, read_deadline: peer.deadline,
            fd: peer.fd, timeout_ns: options.write_timeout_ns, head: head, old: old, keep: peer.keep, .. };
        let err = http_respond(ctx,env,template,store,plan,request,response,options.limits);
        // A partially transmitted chunk precedes any remaining body,
        // trailers or final zero chunk returned by the handler.
        if ctx.transport.outgoing.len != 0 { let _ = http_drain(ctx,true); }
        if ctx.transport.pending.len > 0 { http_put(arena,peer.pending,http_bytes(ctx,ctx.transport.pending)); }
        if ctx.transport.reading { peer.keep = false; }
        if ctx.epoch_expired {
            code = 500;
            failure.append("component error: CanonicalAbi: HTTP request epoch_timeout expired");
        } else if ctx.transport.read_error >= 0 {
            code = if ctx.transport.read_error == 17 { 413 } else { 400 };
        } else if err.kind != wcomp::ComponentErrorKind.None {
            code = 500;
            format(failure,"component error: ",wcomp::component_display_text(err.message));
        } else if response.status < 200 || response.status > 599 {
            code = 500;
            format(failure,"invalid informational/final HTTP response status: ",response.status);
        }
    }
    if code != 0 {
        peer.keep = false;
        response.status = code;
        response.headers.clear();
        response.body.clear();
        response.trailers.clear();
        if failure.len > 0 {
            var count: i64 = 0;
            let _ = add_header(ctx,response.headers,count,"content-type","text/plain");
            response.body.append(failure);
        } else { response.body.append(http_reason(code)); }
    }
    close_sockets(ctx);
    close_files(ctx);
    if peer.h2 {
        let tx = &ctx.transport;
        if !tx.complete {
            if tx.failed || (tx.committed && code != 0) { let _ = send_packet(peer.fd,[H2_ABORT]); }
            else { let _ = h2_publish(tx,response.status,response.headers,response.body,response.trailers,true); }
        }
        return;
    }
    peer.keep = peer.keep && http_persistent(response.headers,false);
    var data: u8[>..] = [];
    let tx = ctx.transport;
    if !tx.committed {
        if !http_reply(data,response,head,old,peer.keep) { peer.keep = false; }
    } else if code != 0 || tx.failed || (tx.fixed >= 0 && tx.written+response.body.len != tx.fixed) {
        // A second status line or a terminating zero chunk would falsely
        // signal successful completion after a guest trap or dropped body.
        peer.relay.truncated = true;
        peer.keep = false;
    } else if tx.complete {
        peer.keep = peer.keep && tx.keep;
    } else if tx.old || tx.fixed >= 0 {
        data.append(response.body);
    } else {
        http_chunk(data,response.body,response.trailers);
    }
    http_put(arena,peer.output,data);
    if peer.access.started != 0 {
        peer.access.received += tx.wire_in;
        peer.access.sent += tx.wire_out;
        peer.access.status = if tx.committed { tx.status } else { response.status };
        peer.access.rejected = status == 400 || status == 417;
        if tx.committed && ctx.epoch_expired { peer.access.error.append("CanonicalAbi: HTTP request epoch_timeout expired"); }
        else if tx.committed && (tx.failed || code != 0) { peer.access.error.append("HTTP response transmission failed"); }
        else if failure.len > 0 { peer.access.error.append(failure); }
        else if status == 400 { peer.access.error.append("malformed HTTP request"); }
        else if status == 417 { peer.access.error.append("expectation failed"); }
    }
}

// The parent alone accepts clients, counts requests and owns idle
// connections. Each peer can have at most one active handler. A worker
// never accepts a new request, even on a pipelined connection.
fn http_start_handler(arena: Preview2&, peer: HttpPeer&, peers: const HttpPeer[:], listener: i64,
    template: HttpTemplate&, store: wrt::Store&,
    plan: const wcomp::ComponentPre&, config: const Preview2&, env: const wrt::Store&, options: HttpServerConfig, w: HttpWorker) -> bool {
    var channel: u8[4] = [0;4];
    var job: u8[>..] = [];
    if HTTP_REEXEC {
        job_header(job,HANDLER_JOB,w.id,w.digest);
        job_message(job,arena,peer.request,peer.pending,peer.keep,peer.deadline,peer.access.received,peer.access.sent);
    }
    let child = worker_begin(peer.fd,job,channel);
    if child < 0 { return false; }
    let fd, _ = binary::read_u32le(channel,0);
    if child > 0 {
        peer.worker = child;
        peer.channel = fd as i64;
        peer.pending.len = 0;
        // The listener needs just the request identity for the final log.
        let method = peer.request.method;
        let path = peer.request.path;
        let old = peer.request.exchange.http10;
        peer.request.method = HttpBuf {};
        peer.request.path = HttpBuf {};
        recycle_message(arena,peer.request);
        peer.request = HttpMessage { method: method, path: path, .. };
        peer.request.exchange.http10 = old;
        return true;
    }
    close_file(listener);
    if w.channel >= 0 { close_file(w.channel); }
    close_slot_pool(w.shared_pool);
    template.context.bridge_channel = fd as i64;
    if options.shutdown_fd >= 0 { close_file(options.shutdown_fd); }
    for other in peers {
        relay_detach(other.relay);
        if other.fd != peer.fd { close_file(other.fd); }
        if other.channel >= 0 { close_file(other.channel); }
    }
    if options.shutdown_fd >= 0 || w.channel >= 0 { template.context.interrupt_fd = fd as i64; }
    http_run_handler(arena,peer,template,store,plan,config,env,options,w,fd);
    exit(0);
    return false;
}

fn http_run_handler(arena: Preview2&, peer: HttpPeer&, template: HttpTemplate&, store: wrt::Store&,
    plan: const wcomp::ComponentPre&, config: const Preview2&, env: const wrt::Store&, options: HttpServerConfig,
    w: HttpWorker, fd: i64) {
    http_dispatch_request(arena,peer,template,store,plan,config,env,0,options,"");
    let rc = http_send_until(peer.fd,http_bytes(arena,peer.output),clock_ns()+options.write_timeout_ns,peer.access.sent);
    close_file(peer.fd);
    // One seqpacket holds the disposition, any pipelined input (at most
    // 8192 bytes), and optional metrics with at most 320 diagnostic bytes.
    var packet: u8[>..] = [];
    let keep = rc == 0 && peer.keep;
    // Distinguish an ordinary last response from a truncated transfer.
    packet.push(if rc < 0 || peer.relay.truncated { 2 } else if keep { 1 } else { 0 });
    binary::write_u16le(packet,if keep { peer.pending.len as u16 } else { 0 });
    if keep { packet.append(http_bytes(arena,peer.pending)); }
    if w.collect {
        binary::write_u16le(packet,peer.access.status as u16);
        binary::write_i64le(packet,peer.access.received);
        binary::write_i64le(packet,peer.access.sent);
        if rc < 0 { packet.append("HTTP response transmission failed"); }
        else { packet.append(peer.access.error); }
    }
    let _ = send_packet(fd,packet);
    close_file(fd);
}

fn http_join_handler<H>(arena: Preview2&, peer: HttpPeer&, options: HttpServerConfig, w: HttpWorker&) -> bool {
    var packet: u8[8533] = [0;8533];
    var empty: u8[0] = [];
    trace_drain(w.trace_drain,"handler-read",w.id,peer.channel);
    let n = read_packet(peer.channel,packet);
    if n == -4 || n == -11 { return true; }
    if n == 1 && packet[0] == BRIDGE_REQUEST { return grant_bridge(w,peer.channel,peer.bridge); }
    close_file(peer.channel);
    trace_drain(w.trace_drain,"handler-join",w.id,n);
    let rc = native_request_worker(peer.worker,empty);
    trace_drain(w.trace_drain,"handler-exit",w.id,rc);
    release_http_slot(w,peer.bridge);
    peer.bridge = false;
    peer.worker = 0;
    peer.channel = -1;
    if rc != 0 || n < 3 || packet[0] == 2 { peer.relay.truncated = true; }
    if rc != 0 || n < 3 { return false; }
    let pending, _ = binary::read_u16le(packet,1);
    let end = 3+(pending as i64);
    if pending > 8192 || end > n { return false; }
    if w.collect {
        if n < end+18 || n > end+338 { return false; }
        let status, _ = binary::read_u16le(packet,end);
        let received, _ = binary::read_i64le(packet,end+2);
        let sent, _ = binary::read_i64le(packet,end+10);
        peer.access.status = status as u64;
        peer.access.received = received;
        peer.access.sent = sent;
        peer.access.error.append(packet[end+18..n]);
        http_report(arena,peer,w,options.access_log,H);
    }
    if packet[0] != 1 { return false; }
    recycle_message(arena,peer.request);
    peer.request = HttpMessage {};
    if pending != 0 { http_put(arena,peer.pending,packet[3..end]); }
    peer.idle = true;
    peer.deadline = clock_ns()+options.keep_alive_ns;
    return true;
}

fn use_http_defaults(ctx: Preview2&, env: wrt::Store&) -> wcomp::ComponentError {
    return wcomp::ComponentError {};
}

// Each listener calls the factory once after admission and before forking.
// The child inherits its own descriptor table. Release the listener's copies
// even if creating the context or starting the handler failed.
fn make_http_context<Make>(ctx: Preview2&, env: wrt::Store&, base: const Preview2&, vars: const wrt::Store&) -> wcomp::ComponentError {
    http_configure(ctx,base);
    ctx.mount_names.append(base.mount_names);
    for mount in base.mounts {
        var copy = mount;
        copy.fd = native_ctl(mount.fd,1,0);
        if copy.fd < 0 { return wcomp::canon_error("failed to duplicate directory preopen"); }
        ctx.mounts.push(copy);
    }
    copy_http_environment(env,vars);
    return Make(ctx,env);
}

// Each HTTP/2 stream uses a private handler, just like a single HTTP/1
// exchange. The connection process owns all framing and socket I/O.
fn http_h2_dispatch<Make>(arena: Preview2&, req: HttpMessage, fd: i64, deadline: i64,
    template: HttpTemplate&, store: wrt::Store&, plan: const wcomp::ComponentPre&,
    config: const Preview2&, env: const wrt::Store&, options: HttpServerConfig) {
    var peer = HttpPeer { h2: true, fd: fd, request: req, deadline: deadline, .. };
    template.context.interrupt_fd = fd;
    template.context.bridge_channel = fd;
    var ctx = Preview2 {};
    var vars = wrt::Store {};
    let err = make_http_context(ctx,vars,config,env,Make);
    if err.kind != wcomp::ComponentErrorKind.None {
        var cause: u8[>..] = [];
        format(cause,"component error: ",wcomp::component_error_name(err.kind),": ",err.message);
        var tx = HttpTransport { h2: true, fd: fd, head: http_bytes(arena,req.method) == "HEAD", .. };
        let _ = h2_publish(tx,500,"content-type\x00text/plain\x00",cause,"",true);
        return;
    }
    http_dispatch_request(arena,peer,template,store,plan,ctx,vars,0,options,"");
}

fn http_start_h2<Make>(peer: HttpPeer&, peers: const HttpPeer[:], listener: i64,
    template: HttpTemplate&, store: wrt::Store&, plan: const wcomp::ComponentPre&,
    config: const Preview2&, env: const wrt::Store&, options: HttpServerConfig,
    w: HttpWorker, initial: const u8[:]) -> bool {
    var channel: u8[4] = [0;4];
    var job: u8[>..] = [];
    if HTTP_REEXEC {
        job_header(job,CONNECTION_JOB,w.id,w.digest);
        job.append(initial);
    }
    let child = worker_begin(peer.fd,job,channel);
    if child < 0 { return false; }
    let fd,_ = binary::read_u32le(channel,0);
    if child > 0 {
        peer.h2 = true;
        peer.worker = child;
        peer.channel = fd;
        return true;
    }
    close_file(listener);
    if w.channel >= 0 { close_file(w.channel); }
    if options.shutdown_fd >= 0 { close_file(options.shutdown_fd); }
    for other in peers {
        relay_detach(other.relay);
        if other.fd != peer.fd { close_file(other.fd); }
        if other.channel >= 0 { close_file(other.channel); }
    }
    var worker = w;
    worker.channel = fd;
    var arena = Preview2 {};
    http_configure(arena,config);
    h2_serve(peer.fd,worker,options,arena,initial) { target,req,stream_fd,deadline =>
        http_h2_dispatch(target,req,stream_fd,deadline,template,store,plan,config,env,options,Make);
    };
    finish_http_channel(worker.channel);
    close_slot_pool(worker.shared_pool);
    close_file(peer.fd);
    exit(0);
    return false;
}

fn http_h2_event<H>(peer: HttpPeer&, options: HttpServerConfig, w: HttpWorker&) -> bool {
    var packet: u8[8800] = [0;8800];
    let n = read_packet(peer.channel,packet);
    if n >= 32 && packet[0] == METRICS {
        if w.channel >= 0 { return send_packet(w.channel,packet[..n]); }
        return receive_metrics(w.id,packet[..n],options.access_log,H);
    }
    if HTTP_REEXEC && n == 1 && packet[0] >= TAKE_REQUEST {
        return http_pool_event(w,peer.channel,peer.held,packet[0]);
    }
    if n == 1 && packet[0] == CLAIM {
        let granted = claim_request(w,options.max_requests);
        let reply = if !granted { CAP } else if w.capped { FINAL_GRANT } else { GRANT };
        return send_packet(peer.channel,[reply]);
    }
    if n == 0 {
        close_file(peer.channel);
        var empty: u8[0] = [];
        let _ = native_request_worker(peer.worker,empty);
        peer.worker = 0;
        peer.channel = -1;
    }
    return false;
}

// Perform at most one read or write per ready peer. A complete pipelined
// request in pending can advance even when poll reports no new input.
fn http_peer_step<Make,H>(arena: Preview2&, peer: HttpPeer&, peers: const HttpPeer[:], listener: i64, template: HttpTemplate&, store: wrt::Store&,
    plan: const wcomp::ComponentPre&, config: const Preview2&,
    env: const wrt::Store&, options: HttpServerConfig, w: HttpWorker&, already_readable: bool) -> bool {
    if peer.worker > 0 && peer.h2 { return http_h2_event(peer,options,w,H); }
    if peer.worker > 0 { return http_join_handler(arena,peer,options,w,H); }
    if peer.output.len != 0 {
        let n = native_send(peer.fd,http_bytes(arena,peer.output)[peer.sent..],"");
        if n == -4 || n == -11 { return true; }
        if n <= 0 { return false; }
        peer.sent += n;
        peer.access.sent += n;
        if peer.sent != peer.output.len { return true; }
        peer.output.len = 0;
        peer.sent = 0;
        if peer.interim {
            peer.interim = false;
            peer.deadline = peer.resume_read_deadline;
        } else {
            if w.collect { http_report(arena,peer,w,options.access_log,H); }
            if !peer.keep { return false; }
            peer.idle = true;
            peer.deadline = clock_ns()+options.keep_alive_ns;
        }
        return true;
    }
    var buf: u8[8192] = [0;8192];
    var empty: u8[0] = [];
    var n = peer.pending.len;
    if n > 0 {
        buf[..n].move_from(http_bytes(arena,peer.pending));
        peer.pending.len = 0;
    } else {
        // Preserve the exact bytes for HTTP/1 if a split preface diverges.
        let prefix = if peer.preface > 0 { peer.preface } else { 0 };
        if prefix > 0 { buf[..prefix].move_from(wh2::PREFACE[..prefix]); }
        n = native_recv(peer.fd,buf[prefix..],empty);
        if n == -4 || n == -11 { return true; }
        if n <= 0 { return false; }
        n += prefix;
        let encrypted = peer.relay.net >= 0;
        if options.enable_http2 && peer.preface >= 0 && (!encrypted || peer.relay.stream.h2) {
            if wh2::is_h2c_preface_prefix(buf[..n]) {
                if n < wh2::PREFACE.len { peer.preface = n; return true; }
                return http_start_h2(peer,peers,listener,template,store,plan,config,env,options,w,buf[wh2::PREFACE.len..n],Make);
            }
            if encrypted { return false; }
            peer.preface = -1;
        }
    }
    if peer.idle {
        peer.idle = false;
        peer.deadline = clock_ns()+options.read_timeout_ns;
    }
    if w.collect && peer.access.started == 0 { peer.access.started = clock_ns(); }
    peer.request.exchange.incoming = true;
    peer.request.exchange.secure = peer.relay.net >= 0;
    var used: i64 = 0;
    let rc = http_feed(arena,peer.request,buf[..n],used);
    if w.collect {
        // Rust consumes the entire header before rejecting a bad field.
        var counted = used;
        if rc >= 0 && peer.request.exchange.framing <= HTTP_HEADER_LINE {
            while counted < n && (counted < 4 || buf[counted-4..counted] != "\r\n\r\n") { counted += 1; }
        }
        peer.access.received += counted;
    }
    if rc == -1 {
        if peer.request.exchange.framing <= HTTP_HEADER_LINE { return true; }
        // Pass both partial framing (including a split chunk-size line)
        // and any decoded bytes to the handler without awaiting EOF.
        peer.request.exchange.streaming = true;
    }
    if used < n { http_put(arena,peer.pending,buf[used..n]); }
    if rc == -3 {
        peer.interim = true;
        peer.resume_read_deadline = peer.deadline;
        http_put(arena,peer.output,"HTTP/1.1 100 Continue\r\n\r\n");
    } else {
        if !claim_request(w,options.max_requests,already_readable) { return false; }
        peer.requests += 1;
        peer.keep = peer.requests < options.max_requests_per_connection && !w.capped && w.stop_at < 0;
        var status: u64 = if rc == -2 || rc == -1 { 0 } else if rc == -4 { 417 } else if rc == 17 { 413 } else { 400 };
        var cause: u8[>..] = [];
        if status == 0 {
            var ctx = Preview2 {};
            var vars = wrt::Store {};
            let err = make_http_context(ctx,vars,config,env,Make);
            if err.kind != wcomp::ComponentErrorKind.None {
                status = 500;
                format(cause,"component error: ",wcomp::component_error_name(err.kind),": ",err.message);
            } else if !acquire_http_slot(w,cause) {
                status = 500;
            } else if !http_start_handler(arena,peer,peers,listener,template,store,plan,ctx,vars,options,w) {
                release_http_slot(w);
                status = 503;
            }
            close_files(ctx);
            close_sockets(ctx);
            if status == 0 { return true; }
        }
        http_dispatch_request(arena,peer,template,store,plan,config,env,status,options,cause);
    }
    peer.deadline = clock_ns()+options.write_timeout_ns;
    return true;
}

// WSAPoll can wake every process sharing a Winsock listener for one
// connection. Recheck under the shared semaphore so only one process
// enters accept for that connection. Losers keep servicing their control
// channel. Never hold the semaphore during TLS or request handling.
fn accept_http_peer(listener: i64, gate: i64, addr: u8[:]) -> i64 {
    if gate < 0 { return native_socket(4,listener,0,addr); }
    let status = native_pool(gate,0);
    if status != 0 { return status; }
    let ready = wait_socket(listener,1,0);
    let fd = if ready > 0 { native_socket(4,listener,0,addr) } else if ready == 0 { -11 } else { ready };
    if native_pool(gate,1) != 0 {
        if fd >= 0 { close_file(fd); }
        return -5;
    }
    return fd;
}

fn http_worker_loop<Make,H>(listener: i64, template: HttpTemplate&, store: wrt::Store&,
    plan: const wcomp::ComponentPre&, config: const Preview2&, env: const wrt::Store&,
    options: HttpServerConfig, w: HttpWorker&) -> i32 {
    var arena = Preview2 {};
    http_configure(arena,config);
    var peers: HttpPeer[>..] = [];
    var poll: u8[>..] = [];
    var addr: u8[28] = [0;28];
    var status: i32 = 0;
    let limit = if options.max_concurrent_connections < 1 { 1 } else { options.max_concurrent_connections };
    var interrupted = false;
    trace_drain(w.trace_drain,"listening",w.id,listener);
    var trace_at = clock_ns()+1000000000;
    loop {
        if w.failed { status = 1; break; }
        let capped = w.stop_at >= 0 || w.capped;
        if capped && peers.len == 0 { break; }
        let accept = !capped && peers.len < limit;
        poll.clear();
        var wake = clock_ns()+1000000000;
        if w.stop_at >= 0 && w.stop_at < wake { wake = w.stop_at; }
        for i in peers.len {
            if peers[i].relay.net >= 0 && (!peers[i].relay.ready || peers[i].relay.ending) {
                if peers[i].deadline < wake { wake = peers[i].deadline; }
                binary::write_u32le(poll,0xffffffff);
                binary::write_u32le(poll,0);
                continue;
            }
            if peers[i].worker > 0 {
                binary::write_u32le(poll,peers[i].channel as u32);
                binary::write_u32le(poll,1);
                continue;
            }
            let writing = peers[i].output.len > 0;
            if !writing && (peers[i].pending.len != 0 || capped) { wake = 0; }
            if peers[i].deadline < wake { wake = peers[i].deadline; }
            binary::write_u32le(poll,peers[i].fd as u32);
            binary::write_u32le(poll,if writing { 4 } else { 1 });
        }
        if config.tls.server != 0 {
            for i in peers.len { relay_poll(peers[i].relay,poll,wake); }
        }
        let offset = poll.len;
        if accept {
            binary::write_u32le(poll,listener as u32);
            binary::write_u32le(poll,1);
        }
        let control = if w.channel >= 0 { w.channel } else { options.shutdown_fd };
        let watch = w.stop_at < 0 && control >= 0;
        let signal = poll.len;
        if watch {
            binary::write_u32le(poll,control as u32);
            binary::write_u32le(poll,1);
        }
        let wait = wake-clock_ns();
        let ready = poll_network(poll,if wait > 0 { (wait+999999)/1000000 } else { 0 });
        if ready == -4 { continue; }
        if ready < 0 { status = 1; break; }
        let now = clock_ns();
        if w.trace_drain && now >= trace_at {
            trace_drain(true,"poll",w.id,peers.len);
            trace_at = now+1000000000;
        }
        let queued = watch && w.channel >= 0 && poll[signal+6] == 0 &&
            (ready == 0 || (accept && poll[offset+6] != 0)) && listener_packet_queued(control);
        if watch && (poll[signal+6] != 0 || queued) {
            if (poll[signal+6] & 32) != 0 { status = 1; break; }
            if w.channel >= 0 {
                trace_drain(w.trace_drain,"reading",w.id,if queued { 1 } else { 0 });
                let _ = http_admission(w,false);
                trace_drain(w.trace_drain,"received",w.id,peers.len);
                if w.failed { status = 1; break; }
            } else { w.stop_at = drain_deadline(options); }
        }
        // Interrupt non-yielding Wasm at the drain deadline. Allow a
        // bounded interval to unwind and report its error. A handler stuck
        // inside a host wait still requires cancellation by the listener.
        if w.stop_at >= 0 && now >= w.stop_at && !interrupted {
            interrupted = true;
            for peer in peers {
                // Half-close only the control direction. The result packet
                // must still reach the listener after the child unwinds.
                if peer.worker > 0 && !peer.h2 { let _ = native_socket(7,peer.channel,1,addr); }
            }
            w.stop_at = now+100000000;
        }
        var i = peers.len;
        while i > 0 {
            i -= 1;
            let secure = peers[i].relay.net >= 0;
            let ending = peers[i].relay.ending;
            let relayed = !secure || relay_step(arena,peers[i].relay,poll,now,options.write_timeout_ns);
            let reading = peers[i].output.len == 0;
            let draining = w.stop_at >= 0 || w.capped;
            if draining && peers[i].h2 && !peers[i].drain_sent {
                var stop: u8[>..] = [];
                if w.stop_at >= 0 { stop.push(DRAIN); binary::write_i64le(stop,w.stop_at); }
                else { stop.push(CAP); }
                let _ = send_packet(peers[i].channel,stop);
                peers[i].drain_sent = true;
            }
            // The same poll can report a keep-alive request and local
            // shutdown. Finish that one ready read before draining. Never
            // wait for another fragment or override a coordinator's stop.
            let already_readable = watch && w.channel < 0 && w.stop_at > now && !w.capped &&
                peers[i].idle && (poll[i*8+6] & 1) != 0;
            var live = peers[i].worker > 0 || (peers[i].deadline > now && (!draining || !reading || already_readable));
            live = live && relayed;
            if live && !ending && ((reading && peers[i].pending.len > 0) || poll[i*8+6] != 0 || poll[i*8+7] != 0) {
                live = http_peer_step(arena,peers[i],peers,listener,template,store,plan,config,env,options,w,already_readable,Make,H);
            }
            // Join any completions already queued before cancelling a worker.
            if w.stop_at >= 0 && (now >= w.stop_at || (peers[i].worker == 0 && peers[i].output.len == 0)) { live = false; }
            if ending {
                live = relayed && now < peers[i].deadline && (w.stop_at < 0 || now < w.stop_at);
            } else if !live && secure && relayed && peers[i].relay.ready && peers[i].worker == 0 &&
                      (w.stop_at < 0 || now < w.stop_at) {
                // A worker can report completion before the listener drains
                // the last plaintext record. Flush under the write deadline.
                let _ = native_socket(7,peers[i].fd,1,addr);
                peers[i].relay.ending = true;
                peers[i].deadline = now+options.write_timeout_ns;
                live = true;
            }
            if !live {
                trace_drain(w.trace_drain,"closing",w.id,peers[i].worker);
                http_close_peer(arena,peers[i],w,options.access_log,H);
                trace_drain(w.trace_drain,"closed",w.id,peers.len-1);
                peers[i] = peers[peers.len-1];
                peers.resize(peers.len-1,HttpPeer {});
            }
        }
        if w.stop_at < 0 && !w.capped && accept && poll[offset+6] != 0 {
            trace_drain(w.trace_drain,"accept",w.id,peers.len);
            let fd = accept_http_peer(listener,w.accept_gate,addr);
            trace_drain(w.trace_drain,"accepted",w.id,fd);
            if fd == -4 || fd == -11 { continue; }
            if fd < 0 { status = 1; break; }
            var peer = HttpPeer { fd: fd, deadline: clock_ns()+options.read_timeout_ns, .. };
            if config.tls.server != 0 {
                peer.fd = relay_open(peer.relay,config.tls,fd);
                if peer.fd < 0 { close_file(fd); continue; }
            }
            peers.push(peer);
        }
    }
    for i in peers.len { http_close_peer(arena,peers[i],w,options.access_log,H); }
    return status;
}

fn run_http_server<Make,H>(listener: i64, raw: const u8[:], eng: wrt::Engine&, plan: wcomp::ComponentPre&,
    config: const Preview2&, env: const wrt::Store&, options: HttpServerConfig, observe: bool) -> i32 {
    var linker = wcomp::ComponentLinker {};
    var ctx = Preview2 {};
    let p3 = config.preview3 || http_handler_export(plan.component) == 3;
    var err = if p3 { add_preview3(linker,ctx) } else { add_preview2(linker,ctx) };
    if err.kind == wcomp::ComponentErrorKind.None { err = wcomp::prelink_component(eng,linker,plan); }
    if err.kind != wcomp::ComponentErrorKind.None {
        var line: u8[>..] = [];
        format(line,"wtime-run: HTTP server failed: ",wcomp::component_error_name(err.kind),": ",err.message,"\n");
        write_stderr(line);
        return 1;
    }
    if options.max_requests == 0 { return 0; }
    var worker = HttpWorker { collect: observe || options.access_log, .. };
    var store = wrt::Store {};
    if options.pooling_max_instances > 0 {
        worker.shared_pool = options.shared_pool;
        if http_child() {
            worker.shared_pool.limit = options.pooling_max_instances as i64;
        } else if worker.shared_pool.limit == 0 {
            worker.shared_pool = open_slot_pool(options.pooling_max_instances as i64);
            if worker.shared_pool.limit == 0 { return 1; }
        }
        worker.demand = SlotRequest { stores: 1, instances: plan.core_instances, memories: plan.memories, tables: plan.tables };
        ctx.pool.limit = worker.shared_pool.limit;
        // Keep a pristine backing allocation in the listener. Fork gives
        // each slot private copy-on-write pages, including after a trap.
        store.fast_mem0.resize(65536,0);
        store.fast_mem0.clear();
        store.stack.resize(1024,wtype::Value {});
        store.stack.clear();
        store.frames.resize(64,wrt::CallFrame {});
        store.frames.clear();
    }
    var template = HttpTemplate { engine: eng, context: ctx };
    if HTTP_REEXEC {
        var digest: u8[>..] = [];
        wrt::sha256(raw,digest);
        worker.digest[..].move_from(digest);
        if http_child() {
            return http_reenter(template,store,plan,config,env,options,worker,Make,H);
        }
    }
    let status = start_http_listeners(listener,template,store,plan,config,env,options,worker,Make,H);
    if options.shared_pool.limit == 0 { close_slot_pool(worker.shared_pool); }
    return status;
}

// A concurrent listener can fork between socketpair and the parent's
// close. Signal EOF from the owning worker after the last packet, even
// if another process still holds a duplicate of this endpoint.
fn finish_http_channel(fd: i64) {
    var empty: u8[0] = [];
    let _ = native_socket(7,fd,1,empty);
    close_file(fd);
}

fn start_http_listeners<Make,H>(listener: i64, template: HttpTemplate&, store: wrt::Store&, plan: const wcomp::ComponentPre&,
    config: const Preview2&, env: const wrt::Store&, options: HttpServerConfig, worker: HttpWorker&) -> i32 {
    let count = worker_count(options);
    if count == 1 { return http_worker_loop(listener,template,store,plan,config,env,options,worker,Make,H); }
    var children: HttpChild[>..] = [];
    if SERIAL_ACCEPT {
        worker.accept_gate = native_pool(-1,1);
        if worker.accept_gate < 0 { return 1; }
    }
    let id = start_workers(listener,children,count,worker);
    if worker.accept_gate >= 0 {
        let _ = close_native_pool(worker.accept_gate);
        worker.accept_gate = -1;
    }
    if id < 0 { return 1; }
    if id < count {
        var local = options;
        local.max_concurrent_connections = options.max_concurrent_connections/count;
        if id < options.max_concurrent_connections%count { local.max_concurrent_connections += 1; }
        if local.shutdown_fd >= 0 { close_file(local.shutdown_fd); local.shutdown_fd = -1; }
        let status = http_worker_loop(listener,template,store,plan,config,env,local,worker,Make,H);
        close_file(listener);
        finish_http_channel(worker.channel);
        exit(status);
    }
    let status = coordinate_http(children,worker,options,H);
    if HTTP_REEXEC { for i in children.len { reclaim_http(worker,children[i].held); } }
    if status != 0 { stop_workers(children); }
    return status;
}

fn serve_wasi_http_fallible<Make,H>(listener: i64, raw: const u8[:], config: const Preview2&, env: const wrt::Store&,
    options: HttpServerConfig) -> i32 {
    return http_server_inner(listener,false,"","",raw,config,env,options,true,Make,H);
}

fn http_listen_fallible<Make,H>(address: const u8[:], path: const u8[:], raw: const u8[:], config: const Preview2&,
    env: const wrt::Store&, options: HttpServerConfig) -> i32 {
    return http_server_inner(-1,true,address,path,raw,config,env,options,true,Make,H);
}

fn serve_http_with_metrics<H>(listener: i64, raw: const u8[:], config: const Preview2&, env: const wrt::Store&,
    options: HttpServerConfig) -> i32 {
    return http_server_inner(listener,false,"","",raw,config,env,options,true,use_http_defaults,H);
}

fn serve_http_with_options(listener: i64, raw: const u8[:], config: const Preview2&, env: const wrt::Store&,
    options: HttpServerConfig) -> i32 {
    return http_server_inner(listener,false,"","",raw,config,env,options,false,use_http_defaults) { m => let _ = m; };
}

fn http_handler_export(c: const wcomp::Component&) -> i64 {
    var version: i64 = 0;
    var i: i64 = 0;
    while i < c.sections.len {
        let sec = c.sections[i];
        if sec.id == 11 {
            var j = sec.first;
            while j < sec.end {
                let item = c.items[j];
                if item.sort == 5 {
                    let name = wcomp::comp_name(c,item.name);
                    if wcomp::wit_candidate("wasi:http/handler@0.3.0",name,"") { return 3; }
                    if wcomp::wit_candidate("wasi:http/incoming-handler@0.2.0",name,"") { version = 2; }
                }
                j = item.next;
            }
        }
        i = sec.next;
    }
    return version;
}

fn serve_wasi_http(listener: i64, raw: const u8[:], config: const Preview2&, env: const wrt::Store&, max_requests: i64 = -1) -> i32 {
    return serve_http_with_options(listener,raw,config,env,HttpServerConfig { max_requests: max_requests, .. });
}

fn http_listen(address: const u8[:], path: const u8[:], raw: const u8[:], config: const Preview2&, env: const wrt::Store&,
    options: HttpServerConfig = HttpServerConfig {}) -> i32 {
    return http_server_inner(-1,true,address,path,raw,config,env,options,false,use_http_defaults) { m => let _ = m; };
}

fn http_listen_with_metrics<H>(address: const u8[:], path: const u8[:], raw: const u8[:], config: const Preview2&, env: const wrt::Store&,
    options: HttpServerConfig) -> i32 {
    return http_server_inner(-1,true,address,path,raw,config,env,options,true,use_http_defaults,H);
}

fn http_server_inner<Make,H>(existing: i64, bind: bool, address: const u8[:], path: const u8[:],
    raw: const u8[:], config: const Preview2&, env: const wrt::Store&, options: HttpServerConfig, observe: bool) -> i32 {
    var msg: u8[>..] = [];
    if bind && !options.trusted_bundle && !wcomp::is_component_binary(raw) {
        format(msg,"wtime-run: `",path,"` is not a WebAssembly Component Model binary\n");
        write_stderr(msg);
        return 1;
    }
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    var component = wcomp::Component {};
    var host = wcomp::ComponentLinker {};
    var plan = wcomp::ComponentPre { component: component, host: host, .. };
    var compiled = wcomp::ComponentError {};
    if options.trusted_bundle {
        var error: u8[>..] = [];
        if !load_trusted_component(eng,raw,options.limits,options.spectre,plan,error) {
            format(msg,"wtime-run: failed to deserialize precompiled component \x60",path,"\x60: ",error,"\n");
            write_stderr(msg);
            return 1;
        }
    } else { compiled = wcomp::compile_component(eng,raw,plan); }
    if compiled.kind != wcomp::ComponentErrorKind.None {
        if bind { format(msg,"wtime-run: failed to compile `",path,"`: "); }
        else { msg.append("wtime-run: HTTP server failed: "); }
        format(msg,wcomp::component_error_name(compiled.kind),": ",compiled.message);
        if compiled.offset >= 0 { format(msg," at offset ",compiled.offset); }
        msg.push(10);
        write_stderr(msg);
        return 1;
    }
    if options.pooling_max_instances > 0 {
        let problem = wcomp::pool_module_error(component);
        if problem.len != 0 {
            if !bind { msg.append("wtime-run: HTTP server failed: "); }
            else if options.trusted_bundle { format(msg,"wtime-run: failed to deserialize precompiled component `",path,"`: "); }
            else { format(msg,"wtime-run: failed to compile `",path,"`: "); }
            format(msg,problem,"\n");
            write_stderr(msg);
            return 1;
        }
    }
    if !bind || http_child() { return run_http_server(existing,raw,eng,plan,config,env,options,observe,Make,H); }
    let version = http_handler_export(component);
    if version == 0 {
        format(msg,"wtime-run: `",path,"` does not export 'wasi:http/incoming-handler@0.2.0' (0.2.x) or 'wasi:http/handler@0.3.0' (0.3.x)\n");
        write_stderr(msg);
        return 1;
    }
    var addr: u8[28] = [0;28];
    var split = address.len;
    while split > 0 && address[split-1] != ':' { split -= 1; }
    let port = http_number(address[split..],10);
    if split == 0 || port < 0 || port > 65535 { write_stderr("wtime-run: invalid listener address\n"); return 1; }
    let host = address[..split-1];
    if host == "localhost" { addr[0] = 2; addr[4] = 127; addr[7] = 1; }
    else if numeric_ipv4(host,addr[4..8]) { addr[0] = 2; }
    else if host.len > 2 && host[0] == '[' && host[host.len-1] == ']' && numeric_ipv6(host[1..host.len-1],addr[8..24]) { addr[0] = 10; }
    else { write_stderr("wtime-run: expected a numeric listener address or localhost\n"); return 1; }
    addr[2] = (port >> 8) as u8;
    addr[3] = port as! u8;
    let listener = native_socket(0,addr[0],1,addr);
    if listener < 0 || native_socket(1,listener,0,addr) < 0 || native_socket(3,listener,128,addr) < 0 ||
        native_socket(5,listener,0,addr) < 0 {
        close_file(listener);
        write_stderr("wtime-run: failed to bind HTTP listener\n");
        return 1;
    }
    let actual = (addr[2] as i64)*256+(addr[3] as i64);
    format(msg,"wtime-run: serving \x60",path,"\x60 (wasi:http@0.",version,
        if options.enable_http2 { ") [HTTP/1.1 + HTTP/2] on " } else { ") [HTTP/1.1] on " },
        if config.tls.server != 0 { "https://" } else { "http://" },
        if host == "localhost" { "127.0.0.1" } else { host },":",actual,"\n");
    write_stderr(msg);
    let status = run_http_server(listener,raw,eng,plan,config,env,options,observe,Make,H);
    close_file(listener);
    return status;
}

// Desktop processes re-enter through the normal CLI, including its
// trust checks. A file replaced after startup must never be dispatched.
fn http_reenter<Make,H>(template: HttpTemplate&, store: wrt::Store&, plan: const wcomp::ComponentPre&,
    config: const Preview2&, env: const wrt::Store&, options: HttpServerConfig, worker: HttpWorker&) -> i32 {
    var job: u8[>..] = [];
    let ctl,fd = worker_receive(job);
    if ctl < 0 || job.len < JOB_HEADER || job[9..JOB_HEADER] != worker.digest[..] { return 1; }
    let id = binary::u64le(job,1) as! i64;
    let count = worker_count(options);
    if id < 0 || id >= count || (fd < 0) != (job[0] == STREAM_JOB) { return 1; }
    worker.id = id;
    worker.channel = ctl;
    let data = job[JOB_HEADER..];
    if job[0] == LISTENER_JOB {
        var local = options;
        local.max_concurrent_connections = options.max_concurrent_connections/count;
        if id < options.max_concurrent_connections%count { local.max_concurrent_connections += 1; }
        if data.len != (if SERIAL_ACCEPT { 9 } else { 1 }) { return 1; }
        if SERIAL_ACCEPT {
            worker.accept_gate = binary::u64le(data,1) as! i64;
            if worker.accept_gate <= 0 { return 1; }
        }
        worker.trace_drain = data[0] == 1;
        let status = http_worker_loop(fd,template,store,plan,config,env,local,worker,Make,H);
        if worker.accept_gate >= 0 { let _ = close_native_pool(worker.accept_gate); }
        trace_drain(worker.trace_drain,"finished",id,status);
        close_file(fd);
        let _ = send_packet(ctl,[LISTENER_DONE]);
        finish_http_channel(ctl);
        return status;
    }
    var arena = Preview2 {};
    http_configure(arena,config);
    if job[0] == CONNECTION_JOB {
        h2_serve(fd,worker,options,arena,data) { target,req,stream_fd,deadline =>
            http_h2_dispatch(target,req,stream_fd,deadline,template,store,plan,config,env,options,Make);
        };
        finish_http_channel(ctl);
        close_file(fd);
        return 0;
    }
    var peer = HttpPeer { fd: fd, .. };
    if worker.collect { peer.access.started = clock_ns(); }
    if !job_decode(data,arena,peer.request,peer.pending,peer.keep,peer.deadline,peer.access.received,peer.access.sent) { return 1; }
    if job[0] == STREAM_JOB {
        http_h2_dispatch(arena,peer.request,ctl,peer.deadline,template,store,plan,config,env,options,Make);
        close_file(ctl);
    } else if job[0] == HANDLER_JOB {
        template.context.bridge_channel = ctl;
        template.context.interrupt_fd = ctl;
        http_run_handler(arena,peer,template,store,plan,config,env,options,worker,ctl);
    } else { return 1; }
    return 0;
}
