// Replay incoming and outgoing components from wasi_http_sockets_async.rs.
import std;
import os;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import component.linker;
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
import wasi.http_client;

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

fn main() {
    let argv = args();
    var raw: u8[>..] = [];
    if !read_file(argv[1],raw) { exit(1); }
    run(raw,true,"");
    raw.clear();
    if !read_file(argv[2],raw) { exit(1); }
    run(raw,false,argv[3]);
}
