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
import wasi.preview2;

root struct HttpResponse {
    status: u64 = 0,
    headers: u8[>..] = [],
    body: u8[>..] = [],
    trailers: u8[>..] = [],
}

fn invoke_http_message(eng: wrt::Engine&, s: wrt::Store&, inst: wcomp::ComponentInstance&,
    ctx: Preview2&, m: HttpMessage, response: HttpResponse&) -> wcomp::ComponentError {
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
    let err = wcomp::call_interface(eng,s,inst,"wasi:http/incoming-handler@0.2.0","handle",[request,param],result) { event, params, out =>
        preview2_call(ctx,s,inst,event,params,out)
    };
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
