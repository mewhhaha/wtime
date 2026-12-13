namespace wwasi;

import std;
import binary;
import os;
import types.features;
import types.error;
import decode.module;
import runtime.exec;
import runtime.store;
import component.linker;
import component.resource;
import component.error;
import component.instance;
import component.sections;
import component.binary;
import component.semver;
import wasi.context;
import wasi.preview2;
import wasi.filesystem;
import wasi.native;
import wasi.sockets;
import wasi.socket_io;
import wasi.http_fields;
import wasi.http_wire;
import wasi.http_dispatch;
import wasi.http_send;

fn http_reply(out: u8[>..]&, resp: const HttpResponse&, head: bool, old: bool, keep: bool) {
    let code = resp.status;
    let chunked = !head && !old && resp.trailers.len > 0;
    http_response_head(out,code,resp.headers,head,keep,resp.body.len,chunked);
    if code == 204 || code == 304 || head { return; }
    if chunked { http_chunk(out,resp.body,resp.trailers); }
    else { out.append(resp.body); }
}

fn http_respond(ctx: Preview2&, env: const wrt::Store&, raw: const u8[:], req: HttpMessage, response: HttpResponse&) -> wcomp::ComponentError {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    var store = wrt::Store {};
    wrt::store_init(store,eng);
    store.wasi_clock_origin = clock_ns() as! u64;
    store.wasi_env.append(env.wasi_env);
    store.wasi_env_starts.append(env.wasi_env_starts);
    var linker = wcomp::ComponentLinker {};
    let e = add_preview2(linker,ctx);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    let linked = wcomp::instantiate_component(eng,store,linker,raw,inst) { event, params, out =>
        preview2_call(ctx,store,inst,event,params,out)
    };
    if linked.kind != wcomp::ComponentErrorKind.None { return wcomp::component_error(linked.kind,linked.message); }
    let called = invoke_http_message(eng,store,inst,ctx,req,response);
    return wcomp::component_error(called.kind,called.message);
}

struct HttpServerConfig {
    max_requests: i64 = -1,
    max_requests_per_connection: i64 = 100,
    max_concurrent_connections: i64 = 64,
    keep_alive_ns: i64 = 2000000000,
    read_timeout_ns: i64 = 15000000000,
    write_timeout_ns: i64 = 15000000000,
}

struct HttpPeer {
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

fn http_close_peer(arena: Preview2&, peer: HttpPeer&) {
    close_file(peer.fd);
    if peer.worker > 0 {
        close_file(peer.channel);
        var empty: u8[0] = [];
        let _ = native_request_worker(peer.worker,empty);
    }
    recycle_message(arena,peer.request);
    if peer.pending.cap > 0 { arena.http_free.push(peer.pending); }
    if peer.output.cap > 0 { arena.http_free.push(peer.output); }
    peer = HttpPeer {};
}

fn http_configure(ctx: Preview2&, config: const Preview2&) {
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
}

// Keep the transport buffers separate from the guest resource table. The
// guest can consume a handle, retain a stream or trap without affecting
// another client or a subsequent request on the same connection.
fn http_dispatch_request(arena: Preview2&, peer: HttpPeer&, raw: const u8[:], config: const Preview2&,
    env: const wrt::Store&, status: u64, timeout_ns: i64) {
    var ctx = Preview2 {};
    http_configure(ctx,config);
    let req = peer.request;
    let head = http_bytes(arena,req.method) == "HEAD";
    let old = req.exchange.http10;
    var code = status;
    var response = HttpResponse {};
    var failure: u8[>..] = [];
    if code == 0 {
        peer.keep = peer.keep && !old && http_persistent(http_bytes(arena,req.headers),old);
        ctx.mount_names.append(config.mount_names);
        for mount in config.mounts {
            var copy = mount;
            copy.fd = native_ctl(mount.fd,1,0);
            if copy.fd < 0 { code = 500; break; }
            ctx.mounts.push(copy);
        }
    }
    if code == 0 {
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
        ctx.transport = HttpTransport { reading: req.exchange.streaming, read_deadline: peer.deadline,
            fd: peer.fd, timeout_ns: timeout_ns, head: head, old: old, keep: peer.keep, .. };
        let err = http_respond(ctx,env,raw,request,response);
        if ctx.transport.pending.len > 0 { http_put(arena,peer.pending,http_bytes(ctx,ctx.transport.pending)); }
        if ctx.transport.reading { peer.keep = false; }
        if ctx.transport.read_error >= 0 {
            code = if ctx.transport.read_error == 17 { 413 } else { 400 };
        } else if err.kind != wcomp::ComponentErrorKind.None {
            code = 500;
            format(failure,"component error: ",err.message);
        } else if response.status < 200 {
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
    peer.keep = peer.keep && http_persistent(response.headers,false);
    var data: u8[>..] = [];
    let tx = ctx.transport;
    if !tx.committed {
        http_reply(data,response,head,old,peer.keep);
    } else if code != 0 || tx.failed || (tx.fixed >= 0 && tx.written+response.body.len != tx.fixed) {
        // A second status line or a terminating zero chunk would falsely
        // signal successful completion after a guest trap or dropped body.
        peer.keep = false;
    } else if tx.complete {
        peer.keep = peer.keep && tx.keep;
    } else if tx.old || tx.fixed >= 0 {
        data.append(response.body);
    } else {
        http_chunk(data,response.body,response.trailers);
    }
    http_put(arena,peer.output,data);
    recycle_message(arena,peer.request);
    peer.request = HttpMessage {};
}

// The parent alone accepts clients, counts requests and owns idle
// connections. Each peer can have at most one active handler. A worker
// never accepts a new request, even on a pipelined connection.
fn http_start_handler(arena: Preview2&, peer: HttpPeer&, peers: const HttpPeer[:], listener: i64,
    raw: const u8[:], config: const Preview2&, env: const wrt::Store&, options: HttpServerConfig) -> bool {
    var channel: u8[4] = [0;4];
    let child = native_request_worker(0,channel);
    if child < 0 { return false; }
    let fd, _ = binary::read_u32le(channel,0);
    if child > 0 {
        peer.worker = child;
        peer.channel = fd as i64;
        peer.pending.len = 0;
        recycle_message(arena,peer.request);
        peer.request = HttpMessage {};
        return true;
    }
    close_file(listener);
    for other in peers {
        if other.fd != peer.fd { close_file(other.fd); }
        if other.channel >= 0 { close_file(other.channel); }
    }
    http_dispatch_request(arena,peer,raw,config,env,0,options.write_timeout_ns);
    let rc = http_send_until(peer.fd,http_bytes(arena,peer.output),clock_ns()+options.write_timeout_ns);
    close_file(peer.fd);
    // One byte of disposition followed by at most one recv buffer.
    var packet: u8[8193] = [0;8193];
    var size: i64 = 1;
    if rc == 0 && peer.keep {
        packet[0] = 1;
        size += peer.pending.len;
        packet[1..size].move_from(http_bytes(arena,peer.pending));
    }
    loop {
        let n = native_send(fd,packet[..size],"");
        if n != -4 { break; }
    }
    close_file(fd);
    exit(0);
    return false;
}

fn http_join_handler(arena: Preview2&, peer: HttpPeer&, options: HttpServerConfig) -> bool {
    var packet: u8[8193] = [0;8193];
    var empty: u8[0] = [];
    let n = native_recv(peer.channel,packet,empty);
    if n == -4 || n == -11 { return true; }
    close_file(peer.channel);
    let rc = native_request_worker(peer.worker,empty);
    peer.worker = 0;
    peer.channel = -1;
    if rc != 0 || n < 1 || packet[0] != 1 { return false; }
    if n > 1 { http_put(arena,peer.pending,packet[1..n]); }
    peer.idle = true;
    peer.deadline = clock_ns()+options.keep_alive_ns;
    return true;
}

// Perform at most one read or write per ready peer. A complete pipelined
// request in pending can advance even when poll reports no new input.
fn http_peer_step(arena: Preview2&, peer: HttpPeer&, peers: const HttpPeer[:], listener: i64, raw: const u8[:], config: const Preview2&,
    env: const wrt::Store&, options: HttpServerConfig, served: i64&) -> bool {
    if peer.worker > 0 { return http_join_handler(arena,peer,options); }
    if peer.output.len != 0 {
        let n = native_send(peer.fd,http_bytes(arena,peer.output)[peer.sent..],"");
        if n == -4 || n == -11 { return true; }
        if n <= 0 { return false; }
        peer.sent += n;
        if peer.sent != peer.output.len { return true; }
        peer.output.len = 0;
        peer.sent = 0;
        if peer.interim {
            peer.interim = false;
            peer.deadline = peer.resume_read_deadline;
        } else {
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
        n = native_recv(peer.fd,buf,empty);
        if n == -4 || n == -11 { return true; }
        if n <= 0 { return false; }
    }
    if peer.idle {
        peer.idle = false;
        peer.deadline = clock_ns()+options.read_timeout_ns;
    }
    peer.request.exchange.incoming = true;
    var used: i64 = 0;
    let rc = http_feed(arena,peer.request,buf[..n],used);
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
        served += 1;
        peer.requests += 1;
        peer.keep = peer.requests < options.max_requests_per_connection &&
            (options.max_requests < 0 || served < options.max_requests);
        let status: u64 = if rc == -2 || rc == -1 { 0 } else if rc == -4 { 417 } else if rc == 17 { 413 } else { 400 };
        if status == 0 && http_start_handler(arena,peer,peers,listener,raw,config,env,options) { return true; }
        http_dispatch_request(arena,peer,raw,config,env,if status == 0 { 503 } else { status },options.write_timeout_ns);
    }
    peer.deadline = clock_ns()+options.write_timeout_ns;
    return true;
}

fn serve_http_with_options(listener: i64, raw: const u8[:], config: const Preview2&, env: const wrt::Store&,
    options: HttpServerConfig) -> i32 {
    var arena = Preview2 {};
    http_configure(arena,config);
    var peers: HttpPeer[>..] = [];
    var poll: u8[>..] = [];
    var served: i64 = 0;
    var addr: u8[28] = [0;28];
    var status: i32 = 0;
    let limit = if options.max_concurrent_connections < 1 { 1 } else { options.max_concurrent_connections };
    loop {
        let capped = options.max_requests >= 0 && served >= options.max_requests;
        if capped && peers.len == 0 { break; }
        let accept = !capped && peers.len < limit;
        poll.clear();
        var wake = clock_ns()+1000000000;
        for i in peers.len {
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
        let offset = poll.len;
        if accept {
            binary::write_u32le(poll,listener as u32);
            binary::write_u32le(poll,1);
        }
        let wait = wake-clock_ns();
        let ready = poll_network(poll,if wait > 0 { (wait+999999)/1000000 } else { 0 });
        if ready == -4 { continue; }
        if ready < 0 { status = 1; break; }
        let now = clock_ns();
        var i = peers.len;
        while i > 0 {
            i -= 1;
            let reading = peers[i].output.len == 0;
            let draining = options.max_requests >= 0 && served >= options.max_requests;
            var live = peers[i].worker > 0 || (peers[i].deadline > now && !(draining && reading));
            if live && ((reading && peers[i].pending.len > 0) || poll[i*8+6] != 0 || poll[i*8+7] != 0) {
                live = http_peer_step(arena,peers[i],peers,listener,raw,config,env,options,served);
            }
            if !live {
                http_close_peer(arena,peers[i]);
                peers[i] = peers[peers.len-1];
                peers.resize(peers.len-1,HttpPeer {});
            }
        }
        if accept && poll[offset+6] != 0 && (options.max_requests < 0 || served < options.max_requests) {
            let fd = native_socket(4,listener,0,addr);
            if fd == -4 || fd == -11 { continue; }
            if fd < 0 { status = 1; break; }
            peers.push(HttpPeer { fd: fd, deadline: clock_ns()+options.read_timeout_ns, .. });
        }
    }
    for i in peers.len { http_close_peer(arena,peers[i]); }
    return status;
}

fn http_handler_export(raw: const u8[:]) -> bool {
    var c = wcomp::Component {};
    let e = wcomp::decode_and_validate(raw,c);
    if !wtype::err_is_ok(e) { return false; }
    var i: i64 = 0;
    while i < c.sections.len {
        let sec = c.sections[i];
        if sec.id == 11 {
            var j = sec.first;
            while j < sec.end {
                let item = c.items[j];
                if item.sort == 5 && wcomp::wit_candidate("wasi:http/incoming-handler@0.2.0",wcomp::comp_name(c,item.name),"") { return true; }
                j = item.next;
            }
        }
        i = sec.next;
    }
    return false;
}

fn serve_wasi_http(listener: i64, raw: const u8[:], config: const Preview2&, env: const wrt::Store&, max_requests: i64 = -1) -> i32 {
    return serve_http_with_options(listener,raw,config,env,HttpServerConfig { max_requests: max_requests, .. });
}

fn http_listen(address: const u8[:], path: const u8[:], raw: const u8[:], config: const Preview2&, env: const wrt::Store&,
    options: HttpServerConfig = HttpServerConfig {}) -> i32 {
    if !http_handler_export(raw) {
        write_stderr("wtime-run: component requires a wasi:http/incoming-handler@0.2.x export\n");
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
    var msg: u8[>..] = [];
    let actual = (addr[2] as i64)*256+(addr[3] as i64);
    format(msg,"wtime-run: serving \x60",path,"\x60 (wasi:http@0.2) [HTTP/1.1] on http://",
        if host == "localhost" { "127.0.0.1" } else { host },":",actual,"\n");
    write_stderr(msg);
    let status = serve_http_with_options(listener,raw,config,env,options);
    close_file(listener);
    return status;
}
