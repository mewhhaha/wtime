// Replay incoming and outgoing components from wasi_http_sockets_async.rs.
// Resolve the Store imports before the component linker. The reverse order
// exhausts the native compiler stack in goosew v2026.6-2.
import wasi.store_machine;
import component.linker;
import std;
import dictionary;
import wasi.sockets;
import os;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import component.resource;
import component.canonical;
import component.instance;
import component.error;
import component.indirect;
import wasi.filesystem;
import wasi.context;
import wasi.preview2;
import wasi.http_handler;
import wasi.http_dispatch;
import wasi.http_fields;
import wasi.http_wire;
import wasi.http_types;
import wasi.fs_types;
import wasi.http_client;
import wasi.http_server;
import wasi.http_workers;
import wasi.tls;

fn success(err: wcomp::ComponentError) {
    if err.kind != wcomp::ComponentErrorKind.None { print(err.kind, " ", err.message); exit(1); }
}

fn run(raw: const u8[:], incoming: bool, authority: const u8[:]) {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var linker = wcomp::ComponentLinker {};
    var ctx = wwasi::Preview2 { .. };
    success(wwasi::add_preview2(linker, ctx));
    var store = wrt::Store {};
    wrt::store_init(store, eng);
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    let err = wcomp::instantiate_component(eng, store, linker, raw, inst) { event, params, out =>
        wwasi::preview2_call(ctx, store, inst, event, params, out)
    };
    success(err);
    if incoming {
        let headers = [wwasi::HttpField { name: "x-client", value: "test" }];
        let req = wwasi::HttpRequest { method: "POST", scheme: "http", authority: "localhost:8080",
            path_with_query: "/echo?v=4", headers: headers, body: "payload-123" };
        var response = wwasi::HttpResponse {};
        success(wwasi::run_wasi_http_incoming_handler(eng,store,inst,ctx,req,response));
        var seen = false;
        wwasi::each_header(response.headers) { k,v => if k == "x-handled" && v == "aot" { seen = true; } };
        if !seen || response.status != 201 || response.body[..] != "/echo?v=4|payload-123" {
            print("unexpected HTTP response ", response.status, " ", response.body); exit(1);
        }
        return;
    }
    fn invoke(name: const u8[:], argv: const wcomp::ComponentVal[:]) -> wcomp::ComponentVal {
        var result = wcomp::ComponentVal {};
        let e = wcomp::call_interface(eng, store, inst, "", name, argv, result) { event, params, out =>
            wwasi::preview2_call(ctx, store, inst, event, params, out)
        };
        success(e);
        return result;
    }
    let none: wcomp::ComponentVal[0] = [];
    if invoke("test-crlf", none).bits != 3 { print("header syntax"); exit(1); }
    fn fetch(host: const u8[:], path: const u8[:], status: u64, trailer: u64, body: const u8[:]) {
        let a = wwasi::http_scalar(inst,wcomp::STRING,host);
        let b = wwasi::http_scalar(inst,wcomp::STRING,path);
        let r = invoke("fetch", [a,b]);
        let code = inst.children[r.first].bits;
        let got = wcomp::byte_contents(inst,inst.children[r.first+2]);
        if code != status || (code < 1000 && (trailer != inst.children[r.first+1].bits || body != got)) {
            print(path, " expected ", status, " got ", code, " ", got); exit(1);
        }
    }
    fetch(authority,"/plain",1015,0,"");
    ctx.allow_loopback = true;
    fetch(authority,"/plain",200,0,"hello-plain");
    fetch(authority,"/chunked",202,1,"chunked-body-ok");
    fetch(authority,"/smuggle",1035,0,"");
    ctx.allow_loopback = false;
    let port, ok = parse_int(args()[4]);
    if !ok || !wwasi::allow_http_host(ctx,"127.0.0.1",port) { exit(1); }
    var wrong: u8[..32] = "";
    format(wrong,"127.0.0.1:",if port < 65535 { port+1 } else { port-1 });
    fetch(wrong,"/x",1015,0,"");
    fetch(authority,"/allowlist",200,0,"allowed");
    if ctx.inflight_http != 0 { print("leaked HTTP transfer"); exit(1); }
}

// The Rust fixtures re-export WASI interfaces. Invoke the exported
// component functions, including poll and stream operations, in one Store.
fn client(raw: const u8[:], authority: const u8[:], mode: const u8[:]) {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var linker = wcomp::ComponentLinker {};
    var ctx = wwasi::Preview2 { max_inflight_http_requests: 1, allow_loopback: true, .. };
    let encrypted = mode == "tls" || mode == "tls-h2" || mode == "tls-deadline";
    if encrypted {
        var pem: u8[>..] = [];
        if args().len != 5 || !read_file(args()[4],pem) { print("missing CA file"); exit(1); }
        ctx.tls.default_roots = false;
        wwasi::tls_add_root(ctx.tls,pem);
        ctx.max_inflight_http_requests = 2;
    }
    success(wwasi::add_preview2(linker,ctx));
    var store = wrt::Store {};
    wrt::store_init(store,eng);
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    let err = wcomp::instantiate_component(eng,store,linker,raw,inst) { event, params, out =>
        wwasi::preview2_call(ctx,store,inst,event,params,out)
    };
    success(err);
    let types = "wasi:http/types@0.2.0";
    let outgoing = "wasi:http/outgoing-handler@0.2.0";
    let poll = "wasi:io/poll@0.2.0";
    let streams = "wasi:io/streams@0.2.0";
    let none: wcomp::ComponentVal[0] = [];
    fn param(group: const u8[:], name: const u8[:], i: i64) -> i64 {
        let id, e = wcomp::get_func(inst,name,group);
        success(e);
        return wwasi::field_type(inst,bindings.funcs[id].signature,i);
    }
    fn call(group: const u8[:], name: const u8[:], argv: const wcomp::ComponentVal[:]) -> wcomp::ComponentVal {
        var result = wcomp::ComponentVal {};
        let e = wcomp::call_interface(eng,store,inst,group,name,argv,result) { event, params, out =>
            wwasi::preview2_call(ctx,store,inst,event,params,out)
        };
        success(e);
        return result;
    }
    fn ok(v: wcomp::ComponentVal) -> wcomp::ComponentVal {
        if v.bits != 0 { print("expected success, got error for type ",v.ty); exit(1); }
        return if v.first < 0 { wcomp::ComponentVal {} } else { inst.children[v.first] };
    }
    fn drop(v: wcomp::ComponentVal) {
        let rid = bindings.types[v.ty-128].resource;
        let entry, lookup = wcomp::get_checked(table,rid,v.bits as u32);
        success(lookup);
        let e = wcomp::drop_resource(eng,store,inst,entry.handle) { event, params, out =>
            wwasi::preview2_call(ctx,store,inst,event,params,out)
        };
        success(e);
    }
    fn string(text: const u8[:]) -> wcomp::ComponentVal { return wwasi::http_scalar(inst,wcomp::STRING,text); }
    fn word(n: u64) -> wcomp::ComponentVal { return wcomp::ComponentVal { ty: wcomp::U64, bits: n, .. }; }
    fn set(req: wcomp::ComponentVal, name: const u8[:], value: wcomp::ComponentVal) {
        let opt = wcomp::variant_value(inst,param(types,name,1),1,value);
        let _ = ok(call(types,name,[req,opt]));
    }
    var retained = wcomp::ComponentVal {};
    fn fetch(path: const u8[:], method: u64, expected: const u8[:], failure: u64, retain: bool) {
        let fields = call(types,"[constructor]fields",none);
        let req = call(types,"[constructor]outgoing-request",[fields]);
        let name = "[method]outgoing-request.set-method";
        let ty = param(types,name,1);
        let token = if method == 9 { wcomp::variant_value(inst,ty,9,string("get")) }
                    else { wcomp::ComponentVal { ty: ty, bits: method, .. } };
        let _ = ok(call(types,name,[req,token]));
        let scheme = "[method]outgoing-request.set-scheme";
        set(req,scheme,wcomp::ComponentVal { ty: wwasi::field_type(inst,param(types,scheme,1),0), bits: if encrypted { 1 } else { 0 }, .. });
        set(req,"[method]outgoing-request.set-authority",string(authority));
        set(req,"[method]outgoing-request.set-path-with-query",string(path));
        var opts = wcomp::ComponentVal { ty: param(outgoing,"handle",1), .. };
        if failure == 9 || failure == 10 {
            let timeouts = call(types,"[constructor]request-options",none);
            set(timeouts,"[method]request-options.set-first-byte-timeout",word(500000000));
            set(timeouts,"[method]request-options.set-between-bytes-timeout",word(50000000));
            opts = wcomp::variant_value(inst,opts.ty,1,timeouts);
        }
        var body = wcomp::ComponentVal {};
        var writer = wcomp::ComponentVal {};
        if method == 2 {
            body = ok(call(types,"[method]outgoing-request.body",[req]));
            writer = ok(call(types,"[method]outgoing-body.write",[body]));
            let data = wwasi::http_scalar(inst,ctx.bytes_ty,"hello-tr");
            let _ = ok(call(streams,"[method]output-stream.blocking-write-and-flush",[writer,data]));
            if failure == 0 {
                drop(writer);
                let trailers = call(types,"[constructor]fields",none);
                let bytes = wwasi::http_scalar(inst,ctx.bytes_ty,"sent-ok");
                let _ = ok(call(types,"[method]fields.append",[trailers,string("x-out-trailer"),bytes]));
                set(body,"[static]outgoing-body.finish",trailers);
            }
        }
        let start = clock_ns();
        let future = ok(call(outgoing,"handle",[req,opts]));
        if path == "/cancel" { retained = future; return; }
        if path == "/peer" { drop(retained); }
        if failure == 7 && method == 2 {
            drop(body);
            let check = call(streams,"[method]output-stream.check-write",[writer]);
            if check.bits != 1 || inst.children[check.first].bits != 1 { print("dropped body still writable"); exit(1); }
            drop(writer);
        }
        let wait = call(types,"[method]future-incoming-response.subscribe",[future]);
        let _ = call(poll,"[method]pollable.block",[wait]);
        drop(wait);
        let ready = call(types,"[method]future-incoming-response.get",[future]);
        if ready.bits != 1 { print("HTTP future pending after block"); exit(1); }
        let outcome = ok(inst.children[ready.first]);
        let elapsed = clock_ns()-start;
        if failure != 0 {
            let code = inst.children[outcome.first].bits;
            if mode == "errors" {
                let v = inst.children[outcome.first];
                if v.first < 0 || inst.children[v.first].bits == 0 { print("trace ",path," ",code," -"); }
                else {
                    let detail = inst.children[inst.children[v.first].first];
                    if detail.ty == wcomp::STRING { print("trace ",path," ",code," ",wcomp::byte_contents(inst,detail)); }
                    else { print("trace ",path," ",code," ",detail.bits); }
                }
            } else if outcome.bits != 1 || (code != failure && !(method == 9 && failure == 7 && code == 25)) {
                print(path," expected error ",failure," got ",code); exit(1);
            }
            if (failure == 8 || failure == 9) && elapsed >= 240000000 { print("late read timeout ",elapsed); exit(1); }
            if failure == 10 { drop(writer); drop(body); }
        } else {
            let resp = ok(outcome);
            if call(types,"[method]incoming-response.status",[resp]).bits != 200 { print(path," status"); exit(1); }
            if method == 5 && elapsed >= 500000000 { print("CONNECT waited for EOF"); exit(1); }
            let input = ok(call(types,"[method]incoming-response.consume",[resp]));
            let stream = ok(call(types,"[method]incoming-body.stream",[input]));
            var received: u8[>..] = [];
            loop {
                let read = call(streams,"[method]input-stream.blocking-read",[stream,word(4096)]);
                if read.bits != 0 {
                    if inst.children[read.first].bits != 1 { print("body stream error"); exit(1); }
                    break;
                }
                received.append(wcomp::byte_contents(inst,ok(read)));
            }
            if method == 2 {
                if find(received,"transfer-encoding: chunked") < 0 || find(received,"hello-tr") < 0 ||
                    find(received,"x-out-trailer: sent-ok") < 0 { print("missing request trailers"); exit(1); }
            } else if received[..] != expected { print(path," got ",received); exit(1); }
            drop(stream);
            drop(input);
            drop(resp);
        }
        if retain { retained = future; } else { drop(future); }
    }
    fn upload_failure(op: const u8[:]) {
        var request = wwasi::HttpMessage {};
        request.exchange.streaming = true;
        request.exchange.incoming = true;
        request.exchange.framing = wwasi::HTTP_CHUNK_SIZE;
        request.exchange.consumed = 8192;
        var pos: i64 = 0;
        let code = wwasi::http_feed(ctx,request,"1\r\n",pos);
        if code != 17 { print("expected request-body-size"); exit(1); }
        wwasi::http_failure(ctx,request,code);
        var body = wcomp::ComponentVal {};
        success(wwasi::http_own(ctx,inst,body,wwasi::HR_BODY,wwasi::new_message(ctx,request)));
        let stream = ok(call(types,"[method]incoming-body.stream",[body]));
        let read = call(streams,op,[stream,word(1)]);
        if read.bits != 1 || inst.children[read.first].bits != 0 { print("missing stream failure"); exit(1); }
        let reason = inst.children[inst.children[read.first].first];
        drop(stream);
        let trailers = call(types,"[static]incoming-body.finish",[body]);
        let ready = call(types,"[method]future-trailers.get",[trailers]);
        if ready.bits != 1 { print("trailer failure pending"); exit(1); }
        let outcome = ok(inst.children[ready.first]);
        if outcome.bits != 1 || inst.children[outcome.first].bits != 17 { print("missing trailer failure"); exit(1); }
        drop(trailers);
        // Inspect the borrowed error after recycling its source and changing the host limits.
        ctx.max_http_body_bytes = 32768;
        let opt = call(types,"http-error-code",[reason]);
        if opt.bits != 1 || inst.children[opt.first].bits != 17 { print("missing HTTP error"); exit(1); }
        let amount = inst.children[inst.children[opt.first].first];
        if amount.bits != 1 || inst.children[amount.first].bits != 8192 { print("wrong body limit"); exit(1); }
        var debug = wcomp::ComponentVal {};
        success(wwasi::preview2_call(ctx,store,inst,wcomp::ComponentHostCall { id: wwasi::P2_ERROR_DEBUG, .. },[reason],debug));
        if wcomp::byte_contents(inst,debug) != "HTTP incoming body error: HttpRequestBodySize(Some(8192))" {
            print("unexpected error detail ",wcomp::byte_contents(inst,debug)); exit(1);
        }
        var fs = wcomp::ComponentVal {};
        success(wwasi::preview2_call(ctx,store,inst,wcomp::ComponentHostCall { id: wwasi::FS_ERROR, .. },[reason],fs));
        if fs.bits != 0 { print("HTTP stream error reported a filesystem code"); exit(1); }
        drop(reason);
        ctx.max_http_body_bytes = 8192;
    }
    if mode == "tls-deadline" {
        ctx.connect_timeout_ns = 120000000;
        fetch("/handshake",0,"",8,false);
        ctx.connect_timeout_ns = 2000000000;
        ctx.io_timeout_ns = 120000000;
        fetch("/first-byte",0,"",9,false);
    } else if encrypted {
        fetch("/warm",0,"warm",0,false);
        if mode == "tls-h2" {
            fetch("/cancel",0,"",0,true);
            fetch("/peer",0,"peer",0,false);
        }
        fetch("/after",0,"after",0,false);
        fetch("/slow-mid-body",0,"",9,false);
        if ctx.https_live.len != 0 { print("HTTPS stream leaked"); exit(1); }
    } else if mode == "errors" {
        ctx.max_http_headers = 2;
        ctx.max_http_header_bytes = 512;
        ctx.max_http_body_bytes = 8192;
        upload_failure("[method]input-stream.blocking-read");
        upload_failure("[method]input-stream.skip");
        for path in ["/fixed","/chunk","/headers","/trailers","/coding","/invalid","/incomplete"] {
            fetch(path,0,"",1,false);
        }
    } else if mode == "pool" {
        for i in 5 {
            var path: u8[..32] = "";
            var expected: u8[..64] = "";
            format(path,"/req-",i);
            format(expected,"reused:",path);
            fetch(path,0,expected,0,false);
        }
        fetch("/close-after-send",0,"reused:/close-after-send",0,false);
        sleep_ms(20);
        fetch("/after-stale",0,"reused:/after-stale",0,false);
        fetch("/retry",0,"retried",0,false);
        fetch("/partial",0,"",25,false);
    } else if mode == "methods" {
        fetch("/warm-then-drop",0,"warmed",0,false);
        fetch("/no-retry",9,"",7,false);
        fetch("example.com:443",5,"",0,false);
        fetch("/after-connect",0,"GET:/after-connect",0,false);
    } else {
        fetch("/early-hints",0,"ok",0,false);
        fetch("/echo-req",2,"",0,false);
        fetch("/never-sent",2,"",10,false);
        fetch("/aborted",2,"",7,false);
        fetch("/slow-mid-body",0,"",9,false);
        fetch("/quota-ok",0,"ok",0,true);
        fetch("/quota-ok",0,"ok",0,false);
        drop(retained);
    }
    if ctx.failures.count != 0 || ctx.inflight_http != 0 || table.handles.count != 0 || ctx.messages.count != 0 {
        print(mode," leaked transfers, handles or payloads ",ctx.inflight_http," ",table.handles.count," ",ctx.messages.count);
        exit(1);
    }
    wwasi::close_sockets(ctx);
}

// Public wire behavior exercised by the Rust wasi_http unit tests. Feed
// both whole messages and individual bytes through the incremental parser.
fn wire_check(ok: bool, label: const u8[:]) {
    if !ok { print("HTTP wire mismatch ",label); exit(1); }
}

fn wire_input(raw: const u8[:], code: i64, body: const u8[:] = "", trailer: const u8[:] = "",
              method: const u8[:] = "GET", headers: i64 = 256, bytes: i64 = 65536) {
    for step in [raw.len,1] {
        var ctx = wwasi::Preview2 { .. };
        ctx.max_http_headers = headers;
        ctx.max_http_header_bytes = bytes;
        ctx.max_http_body_bytes = 1024;
        var m = wwasi::HttpMessage {};
        if method.len == 0 { m.exchange.incoming = true; }
        else {
            var req = wwasi::HttpMessage {};
            wwasi::http_put(ctx,req.method,method);
            wire_check(wwasi::http_serialize(ctx,req,m.exchange) == -1,method);
        }
        var offset: i64 = 0;
        var rc: i64 = -1;
        while offset < raw.len && rc == -1 {
            let end = if step > raw.len-offset { raw.len } else { offset+step };
            rc = wwasi::http_feed(ctx,m,raw[..end],offset);
        }
        wire_check(rc == code,raw);
        if rc == -2 {
            wire_check(m.status == 200 && wwasi::http_bytes(ctx,m.body) == body,raw);
            wire_check(wwasi::http_bytes(ctx,m.trailers) == trailer,raw);
            if method == "CONNECT" { wire_check(!m.exchange.persistent,raw); }
        }
    }
}

fn wire_cases() {
    wire_check(!wwasi::http_token("X-Bad\r\nInjected") && !wwasi::http_value("ok\r\nEvil: 1") &&
        !wwasi::http_value("null\x00byte"),"field validation");
    wire_input("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",35);
    wire_input("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nhello",35);
    wire_input("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\nX-Check: yes\r\n\r\n",
               -2,"hello world","x-check\x00yes\x00");
    var raw: u8[>..] = [];
    raw.append("HTTP/1.1 200 OK\r\n");
    for i in 10 { format(raw,"X-H-",i,": v\r\n"); }
    raw.append("Content-Length: 0\r\n\r\n");
    wire_input(raw,26,"","","GET",5);
    wire_input(raw,26,"","","GET",256,32);
    wire_input("HTTP/1.1 200 OK\r\nContent-Length: 999999999\r\n\r\n",28);
    wire_input("HTTP/1.1 103 Early Hints\r\nLink: </a.css>\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok",-2,"ok");
    wire_input("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n",34);
    wire_input("GET / HTTP/1.1\r\nUser-Agent: test\r\n\r\n",35,"","","");
    wire_input("GET / HTTP/1.1\r\nHost: a.local\r\nHost: b.local\r\n\r\n",35,"","","");
    wire_input("POST /tr HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n4\r\ndata\r\n0\r\nX-Req-Trailer: ok\r\n\r\n",
               -2,"data","x-req-trailer\x00ok\x00","");
    let response = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
    wire_input(response,-2,"","","HEAD");
    wire_input(response,-2,"hello","","head");
    wire_input("HTTP/1.1 200 Connection Established\r\nConnection: keep-alive\r\n\r\n",-2,"","","CONNECT");
    wire_input("HTTP/1.1 200 Connection Established\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n",-2,"","","CONNECT");
    for method,i in ["GET","HEAD","OPTIONS","PUT","DELETE","TRACE","get","Get","head","Head",
                     "put","delete","options","trace","POST","PATCH","CONNECT"] {
        var ctx = wwasi::Preview2 {};
        var req = wwasi::HttpMessage {};
        var x = wwasi::HttpExchange {};
        wwasi::http_put(ctx,req.method,method);
        wire_check(wwasi::http_serialize(ctx,req,x) == -1 && x.retryable == (i < 6),method);
    }
    var resp = wwasi::HttpResponse { status: 204, .. };
    resp.body.append("ignored");
    resp.headers.append("x-test\x001\x00");
    var out: u8[>..] = [];
    wire_check(wwasi::http_reply(out,resp,false,false,false),"response status");
    wire_check(out == "HTTP/1.1 204 No Content\r\nx-test: 1\r\nconnection: close\r\n\r\n","204");
    resp.status = 304;
    resp.headers.clear();
    out.clear();
    wire_check(wwasi::http_reply(out,resp,false,false,false),"response status");
    wire_check(out == "HTTP/1.1 304 Not Modified\r\nconnection: close\r\n\r\n","304");
    resp.status = 200;
    resp.body.clear();
    resp.body.append("hello");
    out.clear();
    wire_check(wwasi::http_reply(out,resp,true,false,false),"response status");
    wire_check(out == "HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\n","HEAD");
    out.clear();
    wire_check(wwasi::http_reply(out,resp,false,false,false),"response status");
    wire_check(out == "HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\nhello","head");
    resp.body.append("-10");
    resp.headers.append("x-test\x001\x00");
    resp.trailers.append("x-trailer\x00val\x00");
    out.clear();
    wire_check(wwasi::http_reply(out,resp,false,false,true),"response status");
    wire_check(out == "HTTP/1.1 200 OK\r\nx-test: 1\r\ntransfer-encoding: chunked\r\nconnection: keep-alive\r\n\r\n8\r\nhello-10\r\n0\r\nx-trailer: val\r\n\r\n","HTTP/1.1");
    out.clear();
    wire_check(wwasi::http_reply(out,resp,false,true,true),"response status");
    wire_check(out == "HTTP/1.1 200 OK\r\nx-test: 1\r\ncontent-length: 8\r\nconnection: close\r\n\r\nhello-10","HTTP/1.0");
    for code in [100,101,102,103,199] {
        out.clear();
        resp.status = code as u64;
        wire_check(!wwasi::http_reply(out,resp,false,false,true) && out.len == 0,"informational response");
    }
    print("HTTP/1 wire cases passed");
}


fn main() {
    if args().len == 2 && args()[1] == "wire" { wire_cases(); return; }
    let argv = args();
    var raw: u8[>..] = [];
    if !read_file(argv[1],raw) { exit(1); }
    let secure = argv.len == 5 && argv[2] == "tls-cap";
    if argv.len == 4 || (argv.len == 5 && starts_with(argv[3],"tls")) {
        client(raw,argv[2],argv[3]);
        return;
    }
    if argv.len == 3 || secure {
        var ctx = wwasi::Preview2 {};
        var env = wrt::Store {};
        var options = wwasi::HttpServerConfig { enable_http2: false, .. };
        if argv[2] == "missing" || argv[2] == "missing-p3" {
            ctx.preview3 = argv[2] == "missing-p3";
            // No descriptor operations or worker starts are permitted before prelink.
            options.max_requests = 0;
            options.workers = 2;
            exit(wwasi::serve_http_with_options(-1,raw,ctx,env,options));
        }
        if secure {
            var cert: u8[>..] = [];
            var key: u8[>..] = [];
            if !read_file(argv[3],cert) || !read_file(argv[4],key) { exit(2); }
            let err = wwasi::tls_server_config(ctx.tls,cert,key,false);
            if err.len != 0 { print(err); exit(2); }
            options.max_requests = 1;
            options.workers = 2;
            options.read_timeout_ns = 10000000000;
        } else if argv[2] == "h2-config" {
            options.enable_http2 = true;
            options.http2.max_concurrent_streams = 3;
            options.http2.initial_window_size = 5;
            options.http2.connection_window_size = 1;
            options.http2.max_frame_size = 32768;
            options.http2.max_header_list_size = 512;
        } else if argv[2] == "cap" {
            options.max_requests = 8;
            options.max_concurrent_connections = 16;
            options.max_requests_per_connection = 2;
            options.keep_alive_ns = 5000000000;
        } else if argv[2] == "expect" {
            ctx.max_http_body_bytes = 64;
            options.max_requests = 3;
        } else if argv[2] == "metrics" {
            options.max_requests = 8;
            options.workers = 2;
            options.limits = wrt::ExecutionLimits { has_fuel: true, fuel: 5000000, .. };
        } else if argv[2] == "metrics-shared" {
            options.max_requests = 3;
            options.workers = 8;
            options.max_concurrent_connections = 2;
            options.keep_alive_ns = 5000000000;
        } else if argv[2] == "metrics-fuel" {
            options.max_requests = 2;
            options.limits = wrt::ExecutionLimits { has_fuel: true, fuel: 5000, .. };
        } else if argv[2] == "metrics-epoch" {
            options.max_requests = 2;
            options.limits.timeout_ns = 80000000;
        } else if argv[2] == "factory" {
            options.max_requests = 4;
        } else if argv[2] == "multi" {
            options.workers = 4;
            options.max_requests = 128;
            options.max_concurrent_connections = 64;
            options.max_requests_per_connection = 10;
            options.keep_alive_ns = 5000000000;
        } else if argv[2] == "early" {
            ctx.max_http_body_bytes = 262144;
            options.max_requests = 1;
            options.read_timeout_ns = 5000000000;
        } else if argv[2] == "upload" {
            ctx.max_http_body_bytes = 4096;
            options.max_requests = 4;
        } else if argv[2] == "trickle" {
            options.max_requests = 1;
            options.read_timeout_ns = 250000000;
        } else if argv[2] == "framing" {
            ctx.max_http_body_bytes = 16;
            options.max_requests = 6;
        } else if argv[2] == "headers" {
            ctx.max_http_headers = 300;
            ctx.max_http_header_bytes = 131072;
            options.max_requests = 6;
        } else { exit(1); }
        if starts_with(argv[2],"metrics") { options.pooling_max_instances = 32; }
        if starts_with(argv[2],"metrics") || argv[2] == "multi" || argv[2] == "factory" || argv[2] == "headers" {
            var count: i64 = 0;
            var summary: u8[>..] = [];
            var contexts: i64 = 0;
            fn make_ctx(context: wwasi::Preview2&, vars: wrt::Store&) -> wcomp::ComponentError {
                contexts += 1;
                if argv[2] == "multi" { write_stdout("context\n"); }
                if argv[2] == "factory" {
                    if context.max_http_body_bytes != ctx.max_http_body_bytes || vars.wasi_env.len != 0 { exit(4); }
                    if contexts == 2 || contexts == 3 { return wcomp::canon_error("simulated make_ctx failure"); }
                    if contexts == 1 { context.max_http_body_bytes = 16; }
                }
                return wcomp::ComponentError {};
            }
            let rc = wwasi::http_listen_fallible("127.0.0.1:0",argv[1],raw,ctx,env,options,make_ctx) { m =>
                if m.duration_ns <= 0 || m.worker_id < 0 || (m.worker_id as u64) >= options.workers { exit(2); }
                if argv[2] == "headers" && m.status == 400 && contexts != 3 { exit(5); }
                format(summary,m.worker_id," ",m.protocol," ",m.method," ",m.path," ",m.status," ",m.bytes_in," ",m.bytes_out," ",m.error,"\n");
                count += 1;
            };
            if count != options.max_requests || (argv[2] == "factory" && contexts != 4) { exit(3); }
            if argv[2] == "headers" {
                if contexts != 4 { exit(6); }
            } else { write_stdout(summary); }
            exit(rc);
        }
        exit(wwasi::http_listen("127.0.0.1:0",argv[1],raw,ctx,env,options));
    }
    run(raw,true,"");
    raw.clear();
    if !read_file(argv[2],raw) { exit(1); }
    run(raw,false,argv[3]);
}
