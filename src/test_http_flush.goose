// Exercise the live Preview 2 output-stream and poll interfaces with a stalled socket.
import component.linker;
import std;
import dictionary;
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
import wasi.context;
import wasi.preview2;
import wasi.http_fields;
import wasi.http_wire;
import wasi.http_types;

fn success(err: wcomp::ComponentError) {
    if err.kind != wcomp::ComponentErrorKind.None { print(err.kind, " ", err.message); exit(1); }
}

fn main() {
    let argv = args();
    let mode = argv[2];
    var raw: u8[>..] = [];
    assert(read_file(argv[1],raw));
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var linker = wcomp::ComponentLinker {};
    var ctx = wwasi::Preview2 {};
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
    let poll = "wasi:io/poll@0.2.0";
    let streams = "wasi:io/streams@0.2.0";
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
    fn word(n: u64) -> wcomp::ComponentVal { return wcomp::ComponentVal { ty: wcomp::U64, bits: n, .. }; }

    // The parent supplies a nonblocking socket with a small send buffer
    // on stdin and waits for the marker before draining the first chunk.
    let size: i64 = if mode == "full" { 10 } else { 65536 };
    ctx.max_http_body_bytes = size+6;
    let key = wwasi::new_message(ctx,wwasi::HttpMessage { status: 200, .. });
    let timeout: i64 = if mode == "deadline" { 500000000 } else { 5000000000 };
    ctx.transport = wwasi::HttpTransport { fd: 0, key: key, timeout_ns: timeout, .. };
    var body = wcomp::ComponentVal {};
    success(wwasi::http_own(ctx,inst,body,wwasi::HR_WRITER,key));
    let writer = ok(call(types,"[method]outgoing-body.write",[body]));
    let wait = call(streams,"[method]output-stream.subscribe",[writer]);
    let check = "[method]output-stream.check-write";
    let flush = "[method]output-stream.flush";
    assert(ok(call(streams,check,[writer])).bits == (if size == 10 { 16 } else { 65536 }));
    var bytes: u8[>..] = [];
    bytes.resize(size,'a');
    let data = wwasi::http_scalar(inst,ctx.bytes_ty,bytes);
    let _ = ok(call(streams,"[method]output-stream.write",[writer,data]));
    if mode == "upload" {
        // The client waits for the response chunk before continuing
        // its upload. There is no intervening output readiness check.
        let _ = ok(call(streams,flush,[writer]));
        ctx.transport.reading = true;
        ctx.transport.read_deadline = clock_ns()+timeout;
        var request = wwasi::HttpMessage {};
        request.exchange = wwasi::HttpExchange { streaming: true, incoming: true,
            framing: wwasi::HTTP_FIXED, remaining: 2, .. };
        var incoming = wcomp::ComponentVal {};
        success(wwasi::http_own(ctx,inst,incoming,wwasi::HR_BODY,wwasi::new_message(ctx,request)));
        let stream = ok(call(types,"[method]incoming-body.stream",[incoming]));
        let reply = ok(call(streams,"[method]input-stream.blocking-read",[stream,word(2)]));
        assert(wcomp::byte_contents(inst,reply) == "ok");
        drop(stream);
        drop(incoming);
    } else {
        for i in 32 {
            let _ = ok(call(streams,flush,[writer]));
            assert(ok(call(streams,check,[writer])).bits == 0);
            assert(call(poll,"[method]pollable.ready",[wait]).bits == 0);
        }
        write_stdout("stalled\n");
        let _ = call(poll,"[method]pollable.block",[wait]);
        if mode == "deadline" {
            assert(call(streams,check,[writer]).bits == 1);
            assert(call(streams,flush,[writer]).bits == 1);
            return;
        }
    }
    assert(call(poll,"[method]pollable.ready",[wait]).bits == 1);
    assert(ok(call(streams,check,[writer])).bits == 6);
    let last = wwasi::http_scalar(inst,ctx.bytes_ty,"abcdef");
    let _ = ok(call(streams,"[method]output-stream.write",[writer,last]));
    assert(call(streams,check,[writer]).bits == 1);
    let _ = ok(call(streams,flush,[writer]));
    let _ = ok(call(streams,"[method]output-stream.blocking-flush",[writer]));
    drop(wait);
    drop(writer);
    drop(body);
}
