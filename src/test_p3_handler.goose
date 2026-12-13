import std;
import os;
import dictionary;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import component.linker;
import component.resource;
import component.instance;
import component.error;
import wasi.context;
import wasi.preview3;
import wasi.http_dispatch;
import wasi.http_fields;
import wasi.http_types;
import component.canonical;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print(label); exit(1); }
}

fn success(e: wcomp::ComponentError) {
    if e.kind != wcomp::ComponentErrorKind.None { print(e.kind, " ", e.message); exit(1); }
}

fn run(raw: const u8[:], echo: bool, plain: bool = false) {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var link = wcomp::ComponentLinker {};
    var ctx = wwasi::Preview2 {};
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    success(wwasi::add_preview3(link, ctx));
    let err = wcomp::instantiate_component(eng, s, link, raw, inst) { event, params, out =>
        wwasi::preview3_call(ctx, s, inst, event, params, out)
    };
    success(err);
    let headers = [wwasi::HttpField {name: "content-type", value: "text/plain"}];
    let trailers = [wwasi::HttpField {name: "x-req-tr", value: "1"}];
    let n: i64 = if echo { 1 } else { 0 };
    let req = wwasi::HttpRequest { method: if echo { "POST" } else { "GET" }, scheme: "http", authority: "localhost",
        path_with_query: if echo { "/echo" } else { "/hello" }, headers: headers[..n],
        body: if plain { "auto-resolved-fields" } else if echo { "streamed-p3-payload" } else { "" } };
    var response = wwasi::HttpResponse {};
    let done = wwasi::run_http_handler(eng,s,inst,ctx,req,response,trailers[..if plain { 0 } else { n }]) { event, params, out =>
        wwasi::preview3_call(ctx, s, inst, event, params, out)
    };
    success(done);
    check(response.status == (if echo { 201 } else { 200 }), "unexpected status");
    check(response.body == (if echo { req.body } else { "hello-p3" }), "response bytes");
    var found = false;
    wwasi::each_header(response.headers) { k,v =>
        if (echo && k == "x-req-trailer" && v == (if plain { "no" } else { "yes" })) || (!echo && k == "x-handler" && v == "wasi-p3") { found = true; }
    };
    check(found, "missing response header");
    if echo {
        var match_trailer = false;
        wwasi::each_header(response.trailers) { k,v => if k == "x-resp-tr" && v == "ok" { match_trailer = true; } };
        check(match_trailer, "missing response trailer");
    }
    check(inst.live_handles == 0 && inst.buffered_items == 0, "unfinished handler channels");
    // These guests retain one owner. The hello guest keeps its request.
    // The echo guest consumes the request and keeps the trailer fields.
    if plain {
        check(table.handles.count == 0 && ctx.messages.count == 0, "HTTP resources survived plain echo");
        return;
    }
    let kind = if echo { wwasi::HR_FIELDS } else { wwasi::HR_REQUEST };
    check(table.handles.count == 1, "unexpected retained resources");
    for i in 1..table.next_handle {
        let entry = table.handles.get(i as u32);
        if entry {
            let h = entry.handle;
            check(h.type_id == ctx.http.ids[kind], "unexpected owner");
            let dropped = wcomp::drop_resource(eng, s, inst, h) { ev, params, out =>
                wwasi::preview3_call(ctx, s, inst, ev, params, out)
            };
            success(dropped);
            break;
        }
    }
    check(table.handles.count == 0 && ctx.messages.count == 0, "HTTP resources survived teardown");
}
fn main() {
    let argv = args();
    for i in 1..argv.len {
        var raw: u8[>..] = [];
        check(read_file(argv[i],raw),"read handler");
        if i == 3 { run(raw, true, true); continue; }
        run(raw, false);
        run(raw, true);
    }
}
