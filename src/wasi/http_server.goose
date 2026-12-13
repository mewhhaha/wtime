namespace wwasi;

import std;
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

fn http_reason(status: u64) -> const u8[:] {
    match status {
        200 => "OK", 201 => "Created", 204 => "No Content", 301 => "Moved Permanently", 302 => "Found",
        304 => "Not Modified", 400 => "Bad Request", 401 => "Unauthorized", 403 => "Forbidden",
        404 => "Not Found", 405 => "Method Not Allowed", 413 => "Payload Too Large", 417 => "Expectation Failed",
        500 => "Internal Server Error", 502 => "Bad Gateway", 503 => "Service Unavailable", _ => "Status",
    }
}

fn http_reply(out: u8[>..]&, resp: const HttpResponse&, head: bool, old: bool) {
    let code = resp.status;
    format(out,"HTTP/1.1 ",code," ",http_reason(code),"\r\n");
    var length = false;
    each_header(resp.headers) { k,v =>
        if k == "content-length" {
            if !length && code != 204 && (head || code == 304) {
                format(out,"content-length: ",v,"\r\n");
                length = true;
            }
        } else if k != "transfer-encoding" && k != "connection" { format(out,k,": ",v,"\r\n"); }
    };
    let chunked = !head && !old && resp.trailers.len > 0;
    if code != 204 && code != 304 && !length {
        if chunked { out.append("transfer-encoding: chunked\r\n"); }
        else { format(out,"content-length: ",resp.body.len,"\r\n"); }
    }
    out.append("connection: close\r\n\r\n");
    if code == 204 || code == 304 || head { return; }
    if chunked { http_chunk(out,resp.body,resp.trailers); }
    else { out.append(resp.body); }
}

fn http_inbound(fd: i64, ctx: Preview2&, m: HttpMessage&) -> u64 {
    var buf: u8[8192] = [0;8192];
    var empty: u8[0] = [];
    let deadline = clock_ns()+30000000000;
    m.exchange.incoming = true;
    loop {
        if clock_ns() >= deadline { return 400; }
        let n = native_recv(fd,buf,empty);
        if n == -4 { continue; }
        if n == -11 { let _ = wait_socket(fd,1,100); continue; }
        if n <= 0 { return 400; }
        let rc = http_feed(ctx,m,buf[..n]);
        if rc == -2 { return 0; }
        if rc == 28 { return 413; }
        if rc >= 0 { return 400; }
    }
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

// Each request owns a fresh Store, instance and resource table. Duplicate
// pinned mounts so a guest closing its descriptor cannot close the server's.
fn http_connection(fd: i64, raw: const u8[:], config: const Preview2&, env: const wrt::Store&) {
    var ctx = Preview2 {};
    ctx.allow_loopback = config.allow_loopback;
    ctx.allow_net = config.allow_net;
    ctx.http_grants.append(config.http_grants);
    ctx.max_http_headers = config.max_http_headers;
    ctx.max_http_header_bytes = config.max_http_header_bytes;
    ctx.max_http_body_bytes = config.max_http_body_bytes;
    ctx.max_inflight_http_requests = config.max_inflight_http_requests;
    ctx.max_sockets = config.max_sockets;
    var request = HttpMessage { immutable: true, .. };
    var code = http_inbound(fd,ctx,request);
    var response = HttpResponse {};
    if code == 0 {
        ctx.mount_names.append(config.mount_names);
        for mount in config.mounts {
            var copy = mount;
            copy.fd = native_ctl(mount.fd,1,0);
            if copy.fd < 0 { code = 500; break; }
            ctx.mounts.push(copy);
        }
    }
    let head = http_bytes(ctx,request.method) == "HEAD";
    if code == 0 {
        let err = http_respond(ctx,env,raw,request,response);
        if err.kind != wcomp::ComponentErrorKind.None || response.status < 200 { code = 500; }
    }
    if code != 0 {
        response.status = code;
        response.headers.clear();
        response.body.clear();
        response.trailers.clear();
    }
    close_sockets(ctx);
    close_files(ctx);
    var data: u8[>..] = [];
    http_reply(data,response,head,request.exchange.http10);
    var p: i64 = 0;
    let deadline = clock_ns()+30000000000;
    while p < data.len && clock_ns() < deadline {
        let rc = native_send(fd,data[p..],"");
        if rc == -4 { continue; }
        if rc == -11 { let _ = wait_socket(fd,4,100); continue; }
        if rc <= 0 { break; }
        p += rc;
    }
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
    var served: i64 = 0;
    var addr: u8[28] = [0;28];
    while max_requests < 0 || served < max_requests {
        let fd = native_socket(4,listener,0,addr);
        if fd == -4 { continue; }
        if fd == -11 {
            let rc = wait_socket(listener,1,1000);
            if rc < 0 && rc != -4 { return 1; }
            continue;
        }
        if fd < 0 { return 1; }
        http_connection(fd,raw,config,env);
        close_file(fd);
        served += 1;
    }
    return 0;
}

fn http_listen(address: const u8[:], path: const u8[:], raw: const u8[:], config: const Preview2&, env: const wrt::Store&) -> i32 {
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
    let status = serve_wasi_http(listener,raw,config,env);
    close_file(listener);
    return status;
}
