namespace wwasi;

import std;
import dictionary;
import runtime.store;
import component.linker;
import component.resource;
import component.canonical;
import component.error;
import wasi.context;
import wasi.http_types;
import wasi.http_fields;

root struct HttpResponse {
    status: u64 = 0,
    headers: u8[>..] = [],
    body: u8[>..] = [],
    trailers: u8[>..] = [],
}

fn invoke_http_message<H>(eng: wrt::Engine&, s: wrt::Store&, inst: wcomp::ComponentInstance&,
    ctx: Preview2&, m: HttpMessage, response: HttpResponse&) -> wcomp::ComponentError {
    if ctx.preview3 { return invoke_p3_http(eng,s,inst,ctx,m,response,H); }
    var request = wcomp::ComponentVal {};
    var param = wcomp::ComponentVal {};
    let e = http_own(ctx,inst,request,HR_INCOMING,new_message(ctx,m));
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    let slot = new_message(ctx,HttpMessage { refs: 2, .. });
    let p = http_own(ctx,inst,param,HR_PARAM,slot);
    if p.kind != wcomp::ComponentErrorKind.None {
        unref_message(ctx,slot);
        let k, _ = http_key(ctx,inst,request,HR_INCOMING,true);
        unref_message(ctx,k);
        return p;
    }
    var result = wcomp::ComponentVal {};
    let err = wcomp::call_interface(eng,s,inst,"wasi:http/incoming-handler@0.2.0","handle",[request,param],result,H);
    var key: u64 = 0;
    var code: i64 = -1;
    let pending = ctx.messages.get(slot);
    if pending { key = pending.response; code = pending.error; }
    unref_message(ctx,slot);
    if err.kind != wcomp::ComponentErrorKind.None { unref_message(ctx,key); return err; }
    if code >= 0 {
        var msg: u8[..96] = "";
        format(msg,"component returned HTTP error: ",code);
        return wcomp::canon_error(msg);
    }
    return collect_http_response(ctx,key,response);
}

fn collect_http_response(ctx: Preview2&, key: u64, response: HttpResponse&) -> wcomp::ComponentError {
    let sent = ctx.messages.get(key);
    if sent {
        if ctx.transport.fd >= 0 && (sent.error >= 0 || (sent.body_taken && !sent.finished)) {
            unref_message(ctx,key);
            return wcomp::canon_error("outgoing-body dropped or handler returned without calling outgoing-body.finish");
        }
        response.status = sent.status;
        response.headers.clear();
        response.headers.append(http_bytes(ctx,sent.headers));
        response.body.clear();
        response.body.append(http_bytes(ctx,sent.body));
        response.trailers.clear();
        response.trailers.append(http_bytes(ctx,sent.trailers));
        unref_message(ctx,key);
        return wcomp::ComponentError {};
    }
    return wcomp::canon_error("component incoming-handler::handle returned without setting response-outparam");
}

fn invoke_p3_http<H>(eng: wrt::Engine&, s: wrt::Store&, inst: wcomp::ComponentInstance&,
    ctx: Preview2&, m: HttpMessage, response: HttpResponse&) -> wcomp::ComponentError {
    var request = wcomp::ComponentVal {};
    let e = http_own(ctx,inst,request,HR_REQUEST,new_message(ctx,m));
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    var result = wcomp::ComponentVal {};
    inst.observe_return = true;
    ctx.transport.key = 0;
    let err = wcomp::call_interface(eng,s,inst,"wasi:http/handler@0.3.0","handle",[request],result,H);
    inst.observe_return = false;
    let key = ctx.transport.key;
    if err.kind != wcomp::ComponentErrorKind.None { unref_message(ctx,key); return err; }
    if key == 0 { return wcomp::canon_error("handler returned no response"); }
    let sent = ctx.messages.get(key);
    if !sent || !sent.finished || sent.error >= 0 {
        unref_message(ctx,key);
        return wcomp::canon_error("incomplete HTTP response");
    }
    return collect_http_response(ctx,key,response);
}

struct HttpField {
    name: const u8[:],
    value: const u8[:],
}

struct HttpRequest {
    method: const u8[:],
    scheme: const u8[:],
    authority: const u8[:],
    path_with_query: const u8[:],
    headers: const HttpField[:],
    body: const u8[:],
}

// Copy both sides of the request boundary. A guest may retain the request
// or a derived stream beyond this synchronous invocation.
fn run_http_handler<H>(eng: wrt::Engine&, s: wrt::Store&, inst: wcomp::ComponentInstance&,
    ctx: Preview2&, req: HttpRequest, response: HttpResponse&, trailers: const HttpField[:]) -> wcomp::ComponentError {
    var data: u8[>..] = [];
    var count: i64 = 0;
    for field in req.headers {
        if add_header(ctx,data,count,field.name,field.value) >= 0 { return wcomp::canon_error("invalid incoming HTTP request headers"); }
    }
    var extra: u8[>..] = [];
    count = 0;
    for field in trailers {
        if add_header(ctx,extra,count,field.name,field.value) >= 0 { return wcomp::canon_error("invalid incoming HTTP request trailers"); }
    }
    var m = HttpMessage { immutable: true, .. };
    http_put(ctx,m.headers,data);
    http_put(ctx,m.trailers,extra);
    http_put(ctx,m.method,req.method);
    http_put(ctx,m.scheme,req.scheme);
    http_put(ctx,m.path,req.path_with_query);
    http_put(ctx,m.authority,req.authority);
    http_put(ctx,m.body,req.body);
    return invoke_http_message(eng,s,inst,ctx,m,response,H);
}
