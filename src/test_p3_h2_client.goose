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
import wasi.p3_h2_client;
import http2.frame;
import http2.client;
import http2.hpack;
import http2.headers;
import wasi.h2_client;
import wasi.native;
import wasi.socket_io;

struct Guest {
    request: wcomp::ComponentVal = wcomp::ComponentVal {},
    done: i64 = -1,
}

fn success(e: wcomp::ComponentError) {
    if e.kind != wcomp::ComponentErrorKind.None { print(e.kind, " ", e.message); exit(1); }
}

let TYPES = "wasi:http/types@0.3.0";
fn call(eng: wrt::Engine&, store: wrt::Store&, inst: wcomp::ComponentInstance&, ctx: wwasi::Preview2&, name: const u8[:], args: const wcomp::ComponentVal[:]) -> wcomp::ComponentVal {
    var v = wcomp::ComponentVal {};
    let e = wcomp::call_interface(eng,store,inst,TYPES,name,args,v) { ev, params, out =>
        wwasi::preview3_call(ctx,store,inst,ev,params,out)
    };
    success(e);
    return v;
}

fn param(inst: const wcomp::ComponentInstance&, name: const u8[:], pos: i64) -> i64 {
    let id,e = wcomp::get_func(inst,name,TYPES);
    success(e);
    return wwasi::field_type(inst,inst.bindings.funcs[id].signature,pos);
}

fn channel(inst: wcomp::ComponentInstance&, ty: i64, none: bool) -> wcomp::ComponentVal {
    let j,e = wcomp::new_channel(inst,ty);
    success(e);
    let elem = wcomp::channel_element(inst,ty);
    var val = wcomp::ComponentVal { ty: elem, .. };
    if none { val = wcomp::variant_value(inst,elem,0,wcomp::ComponentVal { ty: wwasi::field_type(inst,elem,0), .. }); }
    let status,err = wcomp::resolve_future(inst,j,val);
    success(err);
    assert(status == 0);
    wcomp::close_endpoint(inst,j,false);
    return wcomp::ComponentVal { ty: ty, bits: inst.channels[j].reader as u64, .. };
}

fn take(inst: wcomp::ComponentInstance&, i: i64) {
    let done,e = wcomp::take_future(inst,i);
    success(e);
    assert(done.bits == 0);
    wcomp::close_endpoint(inst,i,true);
}

fn prepare(eng: wrt::Engine&, store: wrt::Store&, inst: wcomp::ComponentInstance&, ctx: wwasi::Preview2&, raw: const u8[:]) {
    wrt::store_init(store,eng);
    var link = wcomp::ComponentLinker {};
    success(wwasi::add_preview3(link,ctx));
    let err = wcomp::instantiate_component(eng,store,link,raw,inst) { event, params, out =>
        wwasi::preview3_call(ctx,store,inst,event,params,out)
    };
    success(err);
    ctx.allow_loopback = true;
}

fn set_field(eng: wrt::Engine&, store: wrt::Store&, inst: wcomp::ComponentInstance&, ctx: wwasi::Preview2&, g: Guest&, name: const u8[:], text: const u8[:]) {
    let ty = param(inst,name,1);
    let value = wwasi::http_scalar(inst,wcomp::STRING,text);
    let opt = wcomp::variant_value(inst,ty,1,value);
    assert(call(eng,store,inst,ctx,name,[g.request,opt]).bits == 0);
}

fn start(eng: wrt::Engine&, store: wrt::Store&, inst: wcomp::ComponentInstance&, ctx: wwasi::Preview2&, g: Guest&, authority: const u8[:], path: const u8[:]) {
    let create = "[static]request.new";
    let unit: wcomp::ComponentVal[0] = [];
    let fields = call(eng,store,inst,ctx,"[constructor]fields",unit);
    let body = wcomp::ComponentVal { ty: param(inst,create,1), .. };
    let trailer = channel(inst,param(inst,create,2),true);
    let opts = wcomp::ComponentVal { ty: param(inst,create,3), .. };
    let pair = call(eng,store,inst,ctx,create,[fields,body,trailer,opts]);
    g.request = inst.children[pair.first];
    let done = inst.children[pair.first+1];
    g.done = wcomp::find_channel(inst,done.ty,done.bits as u32,true);
    assert(g.done >= 0);
    set_field(eng,store,inst,ctx,g,"[method]request.set-authority",authority);
    set_field(eng,store,inst,ctx,g,"[method]request.set-path-with-query",path);
}

fn poll(eng: wrt::Engine&, store: wrt::Store&, inst: wcomp::ComponentInstance&, ctx: wwasi::Preview2&, g: Guest&, expected: const u8[:], code: u64 = 0) -> bool {
    var result = wcomp::ComponentVal {};
    let wake,e = wcomp::poll_interface(eng,store,inst,"wasi:http/client@0.3.0","send",[g.request],result) {
        ev, params, out => wwasi::preview3_h2c_call(ctx,store,inst,ev,params,out)
    };
    if store.cancelled {
        assert(wake < 0 && e.kind != wcomp::ComponentErrorKind.None);
        store.cancelled = false;
        let done,err = wcomp::take_future(inst,g.done);
        success(err);
        assert(done.bits == 1 && inst.children[done.first].bits == 7);
        wcomp::close_endpoint(inst,g.done,true);
    } else {
        success(e);
        if wake >= 0 { return false; }
        if code != 0 {
            assert(result.bits == 1 && inst.children[result.first].bits == code);
            let done,err = wcomp::take_future(inst,g.done);
            success(err);
            assert(done.bits == 1 && inst.children[done.first].bits == code);
            wcomp::close_endpoint(inst,g.done,true);
            assert(inst.live_handles == 0 && ctx.messages.count == 0 && ctx.inflight_http == 0);
            return true;
        }
        assert(result.bits == 0);
        take(inst,g.done);
        let msg = inst.children[result.first];
        assert(call(eng,store,inst,ctx,"[method]response.get-status-code",[msg]).bits == 200);
        let consume = "[static]response.consume-body";
        let res = channel(inst,param(inst,consume,1),false);
        let body = call(eng,store,inst,ctx,consume,[msg,res]);
        let r = inst.children[body.first];
        let t = inst.children[body.first+1];
        let i = wcomp::find_channel(inst,r.ty,r.bits as u32,true);
        var bytes: u8[>..] = [];
        loop {
            let rc,err = wcomp::pull_bytes(inst,i,7,bytes) { ev, params, out =>
                wwasi::preview3_call(ctx,store,inst,ev,params,out)
            };
            success(err);
            if rc == wcomp::CHANNEL_DROPPED { break; }
            assert(rc != wcomp::CHANNEL_BLOCKED);
        }
        assert(bytes == expected);
        let closed = wcomp::close_stream(inst,i,true) { ev, params, out =>
            wwasi::preview3_call(ctx,store,inst,ev,params,out)
        };
        success(closed);
        take(inst,wcomp::find_channel(inst,t.ty,t.bits as u32,true));
    }
    assert(inst.live_handles == 0 && inst.buffered_items == 0);
    assert(ctx.messages.count == 0 && ctx.inflight_http == 0);
    return true;
}
fn main() {
    let argv = args();
    let port,ok = wh2::decimal(argv[1]);
    assert(ok && port > 0 && port <= 65535);
    var addr: u8[28] = [0;28];
    addr[0] = 2;
    addr[2] = (port>>8) as u8;
    addr[3] = port as u8;
    addr[4] = 127;
    addr[7] = 1;
    let fd = wwasi::native_socket(0,2,1,addr);
    assert(fd >= 0);
    let status = wwasi::native_socket(2,fd,0,addr);
    assert(status == 0 || status == -115);
    assert(wwasi::wait_socket(fd,4,2000) == 1 && wwasi::native_socket(8,fd,0,addr) == 0);
    var decoder = wh2::Hpack {};
    var encoder = wh2::Hpack {};
    var fields = wh2::Headers {};
    var assembler = wh2::Assembler {};
    var limits = wh2::FrameLimits {};
    var client = wh2::Client { encoder: encoder, decoder: decoder, fields: fields, assembler: assembler, limits: limits, .. };
    var io = wwasi::H2ClientSocket { client: client, fd: fd, .. };
    assert(wh2::client_start(client));
    var arena = wwasi::Preview2 {};
    var c = wwasi::P3H2Connection { io: io, arena: arena, .. };
    format(c.authority,"127.0.0.1:",port);
    var raw: u8[>..] = [];
    assert(read_file(argv[3],raw));
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    var s1 = wrt::Store {};
    var b1 = wcomp::ComponentLinker {};
    var t1 = wcomp::ResourceTable {};
    var i1 = wcomp::ComponentInstance { bindings: b1, resources: t1, .. };
    var ctx1 = wwasi::Preview2 {};
    var a = Guest {};
    var s2 = wrt::Store {};
    var b2 = wcomp::ComponentLinker {};
    var t2 = wcomp::ResourceTable {};
    var i2 = wcomp::ComponentInstance { bindings: b2, resources: t2, .. };
    var ctx2 = wwasi::Preview2 {};
    var b = Guest {};
    prepare(eng,s1,i1,ctx1,raw);
    prepare(eng,s2,i2,ctx2,raw);
    let cancel = argv[2] == "cancellation";
    start(eng,s1,i1,ctx1,a,c.authority,if cancel { "/cancel-me" } else { "/item/0" });
    start(eng,s2,i2,ctx2,b,c.authority,if cancel { "/sibling-1" } else { "/item/15" });
    assert(!poll(eng,s1,i1,ctx1,a,""));
    assert(!poll(eng,s2,i2,ctx2,b,""));
    wwasi::p3_h2_drive(c,ctx1,s1);
    wwasi::p3_h2_drive(c,ctx2,s2);
    assert(c.pending.len == 2);
    let until = clock_ns()+5000000000;
    if cancel {
        while c.pending[0].response.body.len == 0 {
            assert(clock_ns() < until);
            if wwasi::p3_h2_poll(c) == 0 { sleep_ms(1); }
        }
        s1.cancelled = true;
        assert(poll(eng,s1,i1,ctx1,a,""));
        wwasi::p3_h2_drive(c,ctx1,s1);
    }
    while !poll(eng,s2,i2,ctx2,b,if cancel { "sibling-ok:/sibling-1" } else { "response-for-item-15" }) {
        wwasi::p3_h2_drive(c,ctx2,s2);
        assert(clock_ns() < until);
        sleep_ms(1);
    }
    if cancel { start(eng,s1,i1,ctx1,a,c.authority,"/after-cancel"); }
    else { assert(!c.pending[0].response.finished); }
    while !poll(eng,s1,i1,ctx1,a,if cancel { "sibling-ok:/after-cancel" } else { "response-for-item-0" }) {
        wwasi::p3_h2_drive(c,ctx1,s1);
        assert(clock_ns() < until);
        sleep_ms(1);
    }
    if !cancel {
        let last = client.last;
        start(eng,s1,i1,ctx1,a,"localhost:80","/item/0");
        while !poll(eng,s1,i1,ctx1,a,"",15) {
            wwasi::p3_h2_drive(c,ctx1,s1);
            assert(clock_ns() < until);
        }
        assert(last == client.last);
        ctx1.io_timeout_ns = 20000000;
        start(eng,s1,i1,ctx1,a,c.authority,"/item/0");
        while !poll(eng,s1,i1,ctx1,a,"",9) {
            wwasi::p3_h2_drive(c,ctx1,s1);
            assert(clock_ns() < until);
            sleep_ms(1);
        }
        ctx1.io_timeout_ns = 1000000000;
        ctx1.max_http_body_bytes = 2;
        start(eng,s1,i1,ctx1,a,c.authority,"/item/15");
        while !poll(eng,s1,i1,ctx1,a,"",28) {
            wwasi::p3_h2_drive(c,ctx1,s1);
            assert(clock_ns() < until);
            sleep_ms(1);
        }
        start(eng,s2,i2,ctx2,b,c.authority,"/item/14");
        while !poll(eng,s2,i2,ctx2,b,"response-for-item-14") {
            wwasi::p3_h2_drive(c,ctx2,s2);
            assert(clock_ns() < until);
            sleep_ms(1);
        }
    }
    assert(c.pending.len == 0 && client.streams.len == 0);
    wh2::client_control(client,wh2::GOAWAY,0,0);
    while client.wire.len > 0 {
        assert(wwasi::wait_socket(fd,4,2000) == 1 && wwasi::h2_client_flush(io) >= 0);
    }
    let _ = wwasi::native_ctl(fd,0,0);
}
