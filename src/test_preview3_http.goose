// Load TLS before the Store to avoid overflowing goosew v2026.6-7 during the Linux TLS build.
import wasi.tls;
import std;
import os;
import dictionary;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import component.linker;
import component.tasks;
import wasi.http_fields;
import wasi.http_wire;
import wasi.http_client;
import wasi.preview1;
import component.indirect;
import component.channels;
import component.resource;
import component.canonical;
import component.instance;
import component.error;
import wasi.context;
import wasi.filesystem;
import wasi.preview3;
import wasi.sockets;
import wasi.http_types;


fn check(ok: bool, label: const u8[:]) {
    if !ok { print(label); exit(1); }
}

fn success(e: wcomp::ComponentError) {
    if e.kind != wcomp::ComponentErrorKind.None { print(e.kind, " ", e.message); exit(1); }
}

fn main() {
    let argv = args();
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var link = wcomp::ComponentLinker {};
    var ctx = wwasi::Preview2 { .. };
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    success(wwasi::add_preview3(link, ctx));
    var raw: u8[>..] = [];
    check(read_file(argv[1], raw), "missing HTTP guest");
    let err = wcomp::instantiate_component(eng, s, link, raw, inst) { event, params, out =>
        wwasi::preview3_call(ctx, s, inst, event, params, out)
    };
    success(err);

    fn invoke(name: const u8[:], authority: const u8[:]) -> wcomp::ComponentVal {
        let v = wcomp::ComponentVal { ty: wcomp::STRING, bits: inst.bytes.len as u64, length: authority.len, .. };
        inst.bytes.append(authority);
        var result = wcomp::ComponentVal {};
        let e = wcomp::call_interface(eng, s, inst, "", name, [v], result) { event, params, out =>
            wwasi::preview3_call(ctx, s, inst, event, params, out)
        };
        success(e);
        check(inst.live_handles == 0 && inst.buffered_items == 0, "HTTP stream leak");
        check(table.handles.count == 0 && ctx.messages.count == 0, "HTTP resource leak");
        return result;
    }
    let denied = invoke("check-denied", "127.0.0.1:8080");
    check(denied.ty == wcomp::U32 && denied.bits == 15, "expected HTTP-request-denied");
    ctx.allow_loopback = true;
    if argv.len == 4 {
        var pem: u8[>..] = [];
        check(read_file(argv[3],pem),"missing CA file");
        ctx.tls.default_roots = false;
        wwasi::tls_add_root(ctx.tls,pem);
        let https = invoke("fetch",argv[2]);
        check(https.ty == wcomp::STRING && wcomp::byte_contents(inst,https) == "hello-https-p3","HTTPS body");
        wwasi::close_sockets(ctx);
        write_stdout("hello-https-p3");
        return;
    }
    let reply = invoke("fetch", argv[2]);
    check(reply.ty == wcomp::STRING && wcomp::byte_contents(inst, reply) == "hello-from-wasi-http-0.3", "bad response body");
    wwasi::close_sockets(ctx);
    raw.clear();
    check(read_file(argv[3], raw), "missing HTTP re-export");
    api(eng, raw, argv[2], false);
    raw.clear();
    check(read_file(argv[4], raw), "missing port grant harness");
    api(eng, raw, argv[2], true);
}

fn api(eng: wrt::Engine&, raw: const u8[:], authority: const u8[:], allowlist: bool) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var link = wcomp::ComponentLinker {};
    var ctx = wwasi::Preview2 {};
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    success(wwasi::add_preview3(link, ctx));
    fn host(event: wcomp::ComponentHostCall, params: const wcomp::ComponentVal[:], out: wcomp::ComponentVal&) -> wcomp::ComponentError {
        return wwasi::preview3_call(ctx, s, inst, event, params, out);
    }
    let linked = wcomp::instantiate_component(eng, s, link, raw, inst) { event, params, out => host(event, params, out) };
    success(linked);
    let group = "wasi:http/types@0.3.0";
    fn call(name: const u8[:], inputs: const wcomp::ComponentVal[:]) -> wcomp::ComponentVal {
        var result = wcomp::ComponentVal {};
        let e = wcomp::call_interface(eng, s, inst, group, name, inputs, result) { event, params, out => host(event, params, out) };
        success(e);
        return result;
    }
    fn param(name: const u8[:], pos: i64) -> i64 {
        let id, e = wcomp::get_func(inst, name, group);
        success(e);
        return wwasi::field_type(inst, bindings.funcs[id].signature, pos);
    }
    fn drop(id: i64, v: wcomp::ComponentVal) {
        let r, e = wcomp::get_checked(table, ctx.http.ids[id], v.bits as u32);
        success(e);
        let dropped = wcomp::drop_resource(eng, s, inst, r.handle) { event, params, out => host(event, params, out) };
        success(dropped);
    }
    let unit: wcomp::ComponentVal[0] = [];
    let create = "[static]request.new";
    let connect = "[method]request-options.set-connect-timeout";
    let between = "[method]request-options.set-between-bytes-timeout";
    let opt = param(connect, 1);
    fn duration(ns: u64) -> wcomp::ComponentVal {
        return wcomp::variant_value(inst, opt, 1, wcomp::ComponentVal { ty: wcomp::U64, bits: ns, .. });
    }
    fn clean() {
        check(inst.live_handles == 0 && inst.buffered_items == 0, "leaked HTTP channels");
        check(table.handles.count == 0 && ctx.messages.count == 0 && ctx.inflight_http == 0, "leaked HTTP state");
    }
    fn text(value: const u8[:]) -> wcomp::ComponentVal {
        return wwasi::http_scalar(inst, wcomp::STRING, value);
    }
    fn bytes(value: const u8[:]) -> wcomp::ComponentVal {
        return wwasi::http_scalar(inst, ctx.bytes_ty, value);
    }
    fn fields() -> wcomp::ComponentVal {
        let f = call("[constructor]fields", unit);
        for value in ["one", "two"] {
            check(call("[method]fields.append", [f,text("x-test"),bytes(value)]).bits == 0, "fields.append");
        }
        let entries = call("[method]fields.copy-all", [f]);
        check(entries.length == 2, "fields.copy-all");
        return f;
    }
    fn channel(ty: i64) -> i64 {
        let i, e = wcomp::new_channel(inst, ty);
        success(e);
        return i;
    }
    fn reader(i: i64) -> wcomp::ComponentVal {
        return wcomp::ComponentVal { ty: inst.channels[i].ty, bits: inst.channels[i].reader as u64, .. };
    }
    fn index(v: wcomp::ComponentVal) -> i64 {
        let i = wcomp::find_channel(inst, v.ty, v.bits as u32, true);
        check(i >= 0, "reader missing");
        return i;
    }
    fn elem(i: i64) -> i64 { return wcomp::channel_element(inst, inst.channels[i].ty); }
    fn write(i: i64, v: wcomp::ComponentVal) {
        let status, e = wcomp::resolve_future(inst, i, v);
        success(e);
        check(status == 0, "future write");
        wcomp::close_endpoint(inst, i, false);
    }
    fn fail(i: i64) {
        write(i, wcomp::variant_value(inst, elem(i), 1, wcomp::ComponentVal { ty: ctx.http.error, bits: 35, .. }));
    }
    fn take(i: i64) -> wcomp::ComponentVal {
        let v, e = wcomp::take_future(inst, i);
        success(e);
        wcomp::close_endpoint(inst, i, true);
        return v;
    }
    fn status(v: wcomp::ComponentVal, code: u64) {
        if code == 0 { check(v.bits == 0, "expected HTTP success"); }
        else { check(v.bits == 1 && inst.children[v.first].bits == code, "unexpected HTTP error"); }
    }
    fn drain(i: i64, expected: const u8[:]) {
        var buf: u8[>..] = [];
        loop {
            let rc, e = wcomp::pull_bytes(inst, i, 7, buf) { ev, params, out => host(ev, params, out) };
            success(e);
            if rc == wcomp::CHANNEL_DROPPED { break; }
            check(rc != wcomp::CHANNEL_BLOCKED && buf.len <= expected.len, "response stalled");
        }
        check(buf == expected, "response mismatch");
        let closed = wcomp::close_stream(inst, i, true) { ev, params, out => host(ev, params, out) };
        success(closed);
    }

    let trailer_ty = param(create, 2);
    let response = "[static]response.consume-body";
    fn send_get(path: const u8[:], expected: const u8[:], code: u64, timeout: u64 = 0, target_host: const u8[:] = "") {
        let trailer = channel(trailer_ty);
        if code != 35 {
            let none = wcomp::ComponentVal { ty: wwasi::field_type(inst, elem(trailer), 0), .. };
            write(trailer, wcomp::variant_value(inst, elem(trailer), 0, none));
        }
        var opts = wcomp::ComponentVal { ty: param(create,3), .. };
        if timeout != 0 {
            let options = call("[constructor]request-options", unit);
            status(call("[method]request-options.set-first-byte-timeout", [options,duration(1500000000)]), 0);
            status(call(between, [options,duration(timeout)]), 0);
            opts = wcomp::variant_value(inst, opts.ty, 1, options);
        }
        var contents = wcomp::ComponentVal { ty: param(create,1), .. };
        var input_done: i64 = -1;
        let pipe = path == "/cancel-input" || path == "/pipe";
        if path == "/stdin" || pipe {
            if pipe { s.wasi_inherit_stdin = true; }
            else { wwasi::wasi_stdin_bytes(s, "body-from-stdin"); }
            var input = wcomp::ComponentVal {};
            success(host(wcomp::ComponentHostCall { id: wwasi::P3_INPUT, .. }, unit, input));
            input_done = index(inst.children[input.first+1]);
            contents = wcomp::variant_value(inst, contents.ty, 1, inst.children[input.first]);
        }
        let pair = call(create, [fields(),contents,reader(trailer),opts]);
        let request = inst.children[pair.first];
        let done = index(inst.children[pair.first+1]);
        let auth = "[method]request.set-authority";
        let target = "[method]request.set-path-with-query";
        status(call(auth, [request,wcomp::variant_value(inst,param(auth,1),1,text(if target_host.len == 0 { authority } else { target_host }))]), 0);
        status(call(target, [request,wcomp::variant_value(inst,param(target,1),1,text(path))]), 0);
        var result = wcomp::ComponentVal {};
        let deadline = clock_ns()+10000000000;
        var pending = false;
        loop {
            let wake, e = wcomp::poll_interface(eng, s, inst, "wasi:http/client@0.3.0", "send", [request], result) {
                ev, params, out => host(ev, params, out)
            };
            if s.cancelled {
                check(wake < 0 && e.kind != wcomp::ComponentErrorKind.None, "cancel ignored");
                s.cancelled = false;
                break;
            }
            success(e);
            if wake < 0 { break; }
            check(clock_ns() < deadline && !inst.channels[done].ready, "stalled HTTP or early completion");
            if code == 35 && !pending { fail(trailer); }
            if pipe && !pending {
                check(!inst.channels[input_done].ready, "early input completion");
                if code == 7 { s.cancelled = true; }
                else { print("upload parked"); }
            }
            pending = true;
            if code == 7 {
                let exchange = ctx.messages.get(inst.host_token);
                if exchange && (exchange.exchange.phase == 3 || exchange.exchange.dns_token != 0) { s.cancelled = true; }
            }
            sleep_ms(1);
        }
        if code == 35 || code == 7 { check(pending, "expected suspended HTTP send"); }
        if input_done >= 0 { status(take(input_done), 0); }
        status(take(done), code);
        if code != 7 { status(result, code); }
        if code == 0 {
            let msg = inst.children[result.first];
            check(call("[method]response.get-status-code", [msg]).bits == 200, "HTTP status");
            let res = channel(param(response,1));
            write(res, wcomp::ComponentVal { ty: elem(res), .. });
            let body = call(response, [msg,reader(res)]);
            drain(index(inst.children[body.first]), expected);
            let trailers = take(index(inst.children[body.first+1]));
            status(trailers, 0);
            let extra = inst.children[trailers.first];
            if path == "/chunked" {
                check(extra.bits == 1, "missing chunked trailers");
                let f = inst.children[extra.first];
                let end = call("[method]fields.get", [f,text("x-end-trailer")]);
                check(end.length == 1 && wcomp::byte_contents(inst,inst.children[end.first]) == "ok-p3", "trailer value");
                drop(wwasi::HR_FIELDS, f);
            } else { check(extra.bits == 0, "unexpected trailer"); }
        }
        clean();
    }
    if allowlist {
        let _, port = wwasi::http_authority(authority);
        check(wwasi::allow_http_host(ctx, "localhost", port), "grant");
        var dns = wcomp::ComponentVal {};
        let e = wcomp::call_interface(eng, s, inst, "wasi:sockets/ip-name-lookup@0.3.0", "resolve-addresses",
            [text("localhost")], dns) { ev, params, out => host(ev, params, out) };
        success(e);
        check(dns.bits == 0 && inst.children[dns.first].length > 0, "granted hostname lookup");
        var allowed: u8[..32] = "";
        var denied: u8[..32] = "";
        format(allowed, "localhost:", port);
        format(denied, "localhost:", if port == 65535 { port-1 } else { port+1 });
        send_get("/ok", "ok", 0, 0, allowed);
        send_get("/denied", "", 15, 0, denied);
        ctx.dns_config.append("nameserver 127.0.0.1\n");
        ctx.dns_port = port;
        check(wwasi::allow_http_host(ctx,"lookup.test",port), "DNS grant");
        check(wwasi::allow_http_host(ctx,"cancel.test",port), "cancel grant");
        var target: u8[..64] = "";
        format(target,"cancel.test:",port);
        send_get("/never","",7,0,target);
        check(ctx.dns_jobs.len == 1 && ctx.dns_jobs[0].token == 0 && ctx.dns_jobs[0].udp < 0, "UDP leak");
        let args_dns = [text("lookup.test")];
        let until = clock_ns()+5000000000;
        var pending_dns = false;
        loop {
            let wake,err = wcomp::poll_interface(eng,s,inst,"wasi:sockets/ip-name-lookup@0.3.0","resolve-addresses",
                args_dns,dns) { ev, params, out => host(ev,params,out) };
            if s.cancelled {
                check(wake < 0 && err.kind != wcomp::ComponentErrorKind.None, "DNS ignored cancellation");
                s.cancelled = false;
                break;
            }
            success(err);
            check(wake >= 0 && clock_ns() < until, "DNS blocked or completed before cancellation");
            let q = ctx.dns_jobs[0];
            if q.phase == wwasi::DnsPhase.Length && q.pos == 1 {
                pending_dns = true;
                s.cancelled = true;
            }
            sleep_ms(1);
        }
        check(pending_dns && ctx.dns_jobs[0].token == 0 && ctx.dns_jobs[0].tcp < 0 &&
            ctx.dns_jobs[0].udp < 0,"TCP cancellation leaked socket");
        target.clear();
        format(target,"lookup.test:",port);
        send_get("/resolved","ok",0,0,target);
        check(ctx.dns_jobs.len == 1 && ctx.dns_jobs[0].token == 0, "DNS slot not reused");
        wwasi::close_sockets(ctx);
        return;
    }
    let limit = ctx.max_http_header_bytes;
    ctx.max_http_header_bytes = 12;
    let f = call("[constructor]fields", unit);
    let rejected = call("[method]fields.append", [f,text("x-test"),bytes("one")]);
    status(rejected, 3);
    check(call("[method]fields.copy-all", [f]).length == 0, "oversize header changed fields");
    drop(wwasi::HR_FIELDS, f);
    ctx.max_http_header_bytes = limit;
    for configured in [false, true] {
        let fields = call("[constructor]fields", unit);
        let contents = wcomp::ComponentVal { ty: param(create, 1), .. };
        let trailers = param(create, 2);
        let i, created = wcomp::new_channel(inst, trailers);
        success(created);
        let trailer = wcomp::ComponentVal { ty: trailers, bits: inst.channels[i].reader as u64, .. };
        let ty = wcomp::channel_element(inst, trailers);
        let none = wcomp::ComponentVal { ty: wwasi::field_type(inst,ty,0), .. };
        let tr = wcomp::variant_value(inst, ty, 0, none);
        let _, resolved = wcomp::resolve_future(inst, i, tr);
        success(resolved);
        wcomp::close_endpoint(inst, i, false);
        var opts = wcomp::ComponentVal { ty: param(create,3), .. };
        if configured {
            let options = call("[constructor]request-options", unit);
            check(call(connect, [options, duration(123000000)]).bits == 0, "connect timeout");
            check(call(between, [options, duration(456000000)]).bits == 0, "between-byte timeout");
            opts = wcomp::variant_value(inst, opts.ty, 1, options);
        }
        let pair = call(create, [fields,contents,trailer,opts]);
        let request = inst.children[pair.first];
        let future = inst.children[pair.first+1];
        let got = call("[method]request.get-options", [request]);
        check((got.bits == 1) == configured, "request options presence");
        if configured {
            let copy = inst.children[got.first];
            let t1 = call("[method]request-options.get-connect-timeout", [copy]);
            let t2 = call("[method]request-options.get-between-bytes-timeout", [copy]);
            check(t1.bits == 1 && inst.children[t1.first].bits == 123000000, "connect timeout value");
            check(t2.bits == 1 && inst.children[t2.first].bits == 456000000, "between-byte timeout value");
            let err = call(connect, [copy, duration(999)]);
            check(err.bits == 1 && inst.children[err.first].bits == 1, "immutable request options");
            drop(wwasi::HR_OPTIONS, copy);
        }
        let pending = wcomp::find_channel(inst, future.ty, future.bits as u32, true);
        check(pending >= 0 && !inst.channels[pending].ready, "early completion");
        drop(wwasi::HR_REQUEST, request);
        let done = wcomp::find_channel(inst, future.ty, future.bits as u32, true);
        check(done >= 0 && inst.channels[done].ready && inst.channels[done].value.bits == 0, "drop completion");
        wcomp::close_endpoint(inst, done, true);
        check(inst.live_handles == 0 && inst.buffered_items == 0, "leaked async values");
        check(table.handles.count == 0 && ctx.messages.count == 0, "leaked requests");
    }

    for request in [true, false] {
        for body in [false, true] {
            var contents = wcomp::ComponentVal { ty: param(create, 1), .. };
            if body {
                let stream = channel(ctx.cli.stream);
                contents = wcomp::variant_value(inst, contents.ty, 1, reader(stream));
            }
            let trailer = channel(trailer_ty);
            let f = fields();
            var pair = wcomp::ComponentVal {};
            if request { pair = call(create, [f, contents, reader(trailer), wcomp::ComponentVal { ty: param(create,3), .. }]); }
            else { pair = call("[static]response.new", [f, contents, reader(trailer)]); }
            let msg = inst.children[pair.first];
            let done = index(inst.children[pair.first+1]);
            if !request {
                let set = "[method]response.set-status-code";
                check(call(set, [msg, wcomp::ComponentVal { ty: wcomp::U16, bits: 700, .. }]).bits == 1, "invalid status accepted");
                check(call(set, [msg, wcomp::ComponentVal { ty: wcomp::U16, bits: 203, .. }]).bits == 0, "status setter");
                check(call("[method]response.get-status-code", [msg]).bits == 203, "status getter");
            }
            let res = channel(inst.channels[done].ty);
            if body { fail(res); }
            let consumed = call(if request { "[static]request.consume-body" } else { response }, [msg,reader(res)]);
            let stream = index(inst.children[consumed.first]);
            let tr = index(inst.children[consumed.first+1]);
            if body {
                let rc, e = wcomp::push_bytes(inst, stream, "later") { ev, params, out => host(ev, params, out) };
                success(e);
                check(rc == 80, "live body");
                wcomp::close_endpoint(inst, stream, false);
            }
            drain(stream, if body { "later" } else { "" });
            check(!inst.channels[tr].ready, "early trailers");
            let opt_fields = wwasi::field_type(inst, elem(trailer), 0);
            let value = wcomp::variant_value(inst, opt_fields, 1, fields());
            write(trailer, wcomp::variant_value(inst, elem(trailer), 0, value));
            let arrived = take(tr);
            let got = inst.children[inst.children[arrived.first].first];
            check(call("[method]fields.get", [got,text("X-Test")]).length == 2, "lost trailers");
            drop(wwasi::HR_FIELDS, got);
            if !body { check(!inst.channels[done].ready, "early done"); fail(res); }
            status(take(done), 35);
            clean();
        }
    }

    ctx.allow_loopback = true;
    send_get("/invalid", "", 35);
    send_get("/stdin", "ok", 0);
    send_get("/cancel-input", "", 7);
    send_get("/pipe", "ok", 0);
    send_get("/cancel", "", 7);
    send_get("/chunked", "before\r\n0\r\n\r\nafter", 0);
    send_get("/steady", "aabbccdd", 0, 260000000);
    for expected in ["conn=1;seq=1", "conn=1;seq=2", "conn=2;seq=3", "conn=2;seq=4"] {
        send_get("/pool", expected, 0);
    }
    send_get("/stall", "", 9, 100000000);
    wwasi::close_sockets(ctx);
}
