namespace wwasi;

import std;
import dictionary;
import component.linker;
import component.indirect;
import component.resource;
import component.error;
import wasi.context;
import wasi.http_types;
import wasi.http_fields;
import wasi.http_client;
import wasi.http_wire;
import wasi.http_upload;
import wasi.http_send;
import wasi.filesystem;

fn http_remaining(ctx: const Preview2&, key: u64, m: const HttpMessage&) -> i64 {
    let sent = if ctx.transport.key == key { ctx.transport.written } else { 0 };
    return ctx.max_http_body_bytes-sent-m.body.len;
}

fn http_write(ctx: Preview2&, key: u64, data: const u8[:]) -> i64 {
    let m = ctx.messages.get(key);
    if m {
        if m.finished { return -32; }
        if data.len > http_remaining(ctx,key,m) { return -27; }
        http_put(ctx,m.body,data,true);
        return 0;
    }
    return -9;
}

fn http_pollable(ctx: Preview2&, inst: wcomp::ComponentInstance&, key: u64,
    out: wcomp::ComponentVal&, track: bool = false) -> wcomp::ComponentError {
    let m = ctx.messages.get(key);
    if m {
        if m.exchange.streaming || track {
            let h, err = wcomp::new_host_own(inst.resources,ctx.pollable,ctx.http.wait,key);
            if err.kind != wcomp::ComponentErrorKind.None { return err; }
            m.refs += 1;
            out.ty = ctx.own_poll;
            out.bits = h.table_id as u64;
            return wcomp::ComponentError {};
        }
    }
    return p2_handle(inst,out,ctx.pollable,ctx.own_poll,0);
}

fn http_read(ctx: Preview2&, inst: wcomp::ComponentInstance&, key: u64, want: i64, skip: bool, blocking: bool) -> i64 {
    let m = ctx.messages.get(key);
    if m {
        if m.exchange.streaming {
            if !http_upload(ctx,m,blocking) { return -11; }
            if m.error >= 0 { return if m.error == 9 { -110 } else { -5 }; }
        }
        let left = m.body.len-m.pos;
        let n = if left < want { left } else { want };
        if !skip { inst.bytes.append(http_bytes(ctx,m.body)[m.pos..m.pos+n]); }
        m.pos += n;
        return n;
    }
    return 0;
}

fn http_metadata(ctx: Preview2&, inst: wcomp::ComponentInstance&, m: HttpMessage&, id: u32,
    args: const wcomp::ComponentVal[:], out: wcomp::ComponentVal&) {
    let methods = ["GET","HEAD","POST","PUT","DELETE","CONNECT","OPTIONS","TRACE","PATCH"];
    let schemes = ["http","https"];
    if id == HTTP_CODE || id == HTTP_STATUS { out.bits = m.status; }
    else if id == HTTP_SET_CODE {
        if args[1].bits < 100 || args[1].bits > 599 { out.bits = 1; }
        else { m.status = args[1].bits; }
    } else if id >= HTTP_CONNECT && id <= HTTP_SET_BETWEEN {
        let i = (id-HTTP_CONNECT)/2;
        if id%2 == 1 {
            m.configured[i] = args[1].bits == 1;
            if m.configured[i] { m.timeouts[i] = inst.children[args[1].first].bits; }
        } else if m.configured[i] {
            out = wcomp::variant_value(inst,out.ty,1,wcomp::ComponentVal { ty: wcomp::U64, bits: m.timeouts[i], .. });
        }
    } else if id == HTTP_METHOD || id == HTTP_REQ_METHOD {
        let raw = http_bytes(ctx,m.method);
        for i in methods.len { if methods[i] == raw { out.bits = i as u64; return; } }
        out = wcomp::variant_value(inst,out.ty,9,http_scalar(inst,wcomp::STRING,raw));
    } else if id == HTTP_SET_METHOD {
        let v = args[1];
        let raw = if v.bits == 9 { wcomp::byte_contents(inst,inst.children[v.first]) } else { methods[v.bits] };
        if !http_token(raw) { out.bits = 1; } else { http_put(ctx,m.method,raw); }
    } else if id == HTTP_SCHEME || id == HTTP_REQ_SCHEME {
        if m.scheme.len == 0 { return; }
        let raw = http_bytes(ctx,m.scheme);
        var v = wcomp::ComponentVal { ty: field_type(inst,out.ty,0), .. };
        if http_eq(raw,"https") { v.bits = 1; }
        else if !http_eq(raw,"http") { v = wcomp::variant_value(inst,v.ty,2,http_scalar(inst,wcomp::STRING,raw)); }
        out = wcomp::variant_value(inst,out.ty,1,v);
    } else if id == HTTP_SET_SCHEME {
        if args[1].bits == 0 { m.scheme.len = 0; return; }
        let v = inst.children[args[1].first];
        let raw = if v.bits == 2 { wcomp::byte_contents(inst,inst.children[v.first]) } else { schemes[v.bits] };
        http_put(ctx,m.scheme,raw);
    } else if id == HTTP_SET_PATH || id == HTTP_SET_AUTHORITY {
        let auth = id == HTTP_SET_AUTHORITY;
        let raw = if args[1].bits == 1 { wcomp::byte_contents(inst,inst.children[args[1].first]) } else { "" };
        if args[1].bits == 1 && !http_target(raw,auth) { out.bits = 1; }
        else if auth { http_put(ctx,m.authority,raw); }
        else { http_put(ctx,m.path,raw); }
    } else {
        let src = if id == HTTP_PATH || id == HTTP_REQ_PATH { m.path } else { m.authority };
        if src.len > 0 { out = wcomp::variant_value(inst,out.ty,1,http_scalar(inst,wcomp::STRING,http_bytes(ctx,src))); }
    }
}

fn http_snapshot(ctx: Preview2&, inst: wcomp::ComponentInstance&, buf: HttpBuf, out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    var msg = HttpMessage { immutable: true, .. };
    http_put(ctx,msg.headers,http_bytes(ctx,buf));
    return http_own(ctx,inst,out,HR_FIELDS,new_message(ctx,msg));
}

fn http_error_value(ctx: Preview2&, inst: wcomp::ComponentInstance&, code: i64,
    limit: i64 = -1, text: const u8[:] = "") -> wcomp::ComponentVal {
    let ty = ctx.http.error;
    let payload = field_type(inst,ty,code);
    if payload == 0 { return wcomp::ComponentVal { ty: ty, bits: code as u64, .. }; }
    var detail = wcomp::ComponentVal { ty: payload, .. };
    if code == 14 {
        let id = field_type(inst,payload,0);
        let message = field_type(inst,payload,1);
        var a = wcomp::ComponentVal { ty: id, .. };
        var b = wcomp::ComponentVal { ty: message, .. };
        if limit >= 0 {
            a = wcomp::variant_value(inst,id,1,wcomp::ComponentVal { ty: wcomp::U8, bits: limit as u64, .. });
            b = wcomp::variant_value(inst,message,1,http_scalar(inst,wcomp::STRING,tls_alert_name(limit)));
        }
        detail.first = inst.children.len;
        detail.length = 2;
        inst.children.push(a); inst.children.push(b);
    } else if limit >= 0 {
        let n = wcomp::ComponentVal { ty: field_type(inst,payload,0), bits: limit as u64, .. };
        detail = wcomp::variant_value(inst,payload,1,n);
    } else if code == 31 {
        detail = wcomp::variant_value(inst,payload,1,http_scalar(inst,wcomp::STRING,text));
    }
    return wcomp::variant_value(inst,ty,code as u64,detail);
}

fn http_future(ctx: Preview2&, inst: wcomp::ComponentInstance&, key: u64, m: HttpMessage&, trailers: bool,
    out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let outer = field_type(inst,out.ty,0);
    let inner = field_type(inst,outer,0);
    var result = wcomp::ComponentVal { ty: outer, bits: 1, .. };
    if !(if trailers { m.trailers_taken } else { m.delivered }) {
        var v = wcomp::ComponentVal { ty: field_type(inst,inner,0), .. };
        var err = wcomp::ComponentError {};
        let code = m.error;
        let tr = m.trailers;
        if trailers { m.trailers_taken = true; }
        else {
            m.delivered = true;
            if code < 0 { m.refs += 1; }
        }
        if code >= 0 { v = http_error_value(ctx,inst,code,m.error_limit,http_bytes(ctx,m.error_text)); }
        else if trailers && tr.len > 0 {
            var fields = wcomp::ComponentVal {};
            err = http_snapshot(ctx,inst,tr,fields);
            v = wcomp::variant_value(inst,v.ty,1,fields);
        } else if !trailers && code < 0 { err = http_own(ctx,inst,v,HR_RESPONSE,key); }
        if err.kind != wcomp::ComponentErrorKind.None { return err; }
        let response = wcomp::variant_value(inst,inner,if code < 0 { 0 } else { 1 },v);
        result = wcomp::variant_value(inst,outer,0,response);
    }
    out = wcomp::variant_value(inst,out.ty,1,result);
    return wcomp::ComponentError {};
}

fn http_end(ctx: Preview2&, inst: wcomp::ComponentInstance&, key: u64, m: HttpMessage&, opt: wcomp::ComponentVal,
    out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    m.finished = true;
    if opt.bits == 0 { return wcomp::ComponentError {}; }
    let tr, e = http_key(ctx,inst,inst.children[opt.first],HR_FIELDS,true);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    let fields = ctx.messages.get(tr);
    if fields {
        var ok = !(ctx.transport.key == key && ctx.transport.committed && ctx.transport.fixed >= 0);
        let data = http_bytes(ctx,fields.headers);
        var hp: i64 = 0;
        while hp < data.len {
            let ne, ve = header_bounds(data, hp);
            if !http_trailer(data[hp..ne]) { ok = false; }
            hp = ve + 1;
        }
        if ok { http_put(ctx,m.trailers,data); }
        else {
            m.error = 35;
            out = wcomp::variant_value(inst,out.ty,1,http_error_value(ctx,inst,35));
        }
    }
    unref_message(ctx,tr);
    return wcomp::ComponentError {};
}

fn http_call(ctx: Preview2&, inst: wcomp::ComponentInstance&, id: u32, args: const wcomp::ComponentVal[:],
    out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    out.ty = ctx.http.results[id-HTTP_ERR];
    if id == HTTP_ERR {
        let key, e = wcomp::get_payload(inst.resources,ctx.error_id,args[0].bits as u32,ctx.error_id);
        if e.kind != wcomp::ComponentErrorKind.None { return e; }
        let fslot = slot_get(ctx.slot_map, SLOT_TAG_FAIL, key);
        if fslot >= 0 {
            let failure = ctx.failures.items[fslot];
            if failure.http >= 0 {
                let v = http_error_value(ctx,inst,failure.http,failure.limit);
                out = wcomp::variant_value(inst,out.ty,1,v);
            }
        }
        return wcomp::ComponentError {};
    }
    if id <= HTTP_CLONE { return http_fields(ctx,inst,id,args,out); }
    if id == HTTP_OPTIONS { return http_own(ctx,inst,out,HR_OPTIONS,new_message(ctx,HttpMessage {})); }
    if id == HTTP_REQUEST || id == HTTP_RESPONSE {
        let fields, e = http_key(ctx,inst,args[0],HR_FIELDS,true);
        if e.kind != wcomp::ComponentErrorKind.None { return e; }
        let m = ctx.messages.get(fields);
        if m {
            m.immutable = false;
            if id == HTTP_REQUEST { http_put(ctx,m.method,"GET"); }
        }
        return http_own(ctx,inst,out,if id == HTTP_REQUEST { HR_REQUEST } else { HR_OUTGOING },fields);
    }
    let kind = inst.bindings.types[args[0].ty-128].resource;
    let key, e = wcomp::get_payload(inst.resources,kind,args[0].bits as u32,kind);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    let take = id == HTTP_FINISH || id == HTTP_END || id == HTTP_SEND || id == HTTP_HANDLE;
    if take {
        let _, drop_err = wcomp::drop_handle(inst.resources,kind,args[0].bits as u32);
        if drop_err.kind != wcomp::ComponentErrorKind.None { return drop_err; }
    }
    if id == HTTP_HANDLE {
        let code, err = http_open(ctx,inst,key,args[1],out);
        if code >= 0 { out = wcomp::variant_value(inst,out.ty,1,http_error_value(ctx,inst,code)); }
        return err;
    }
    if id == HTTP_FUTURE_GET && !http_progress(ctx,key) { return wcomp::ComponentError {}; }
    let m = ctx.messages.get(key);
    if m {
        if id == HTTP_SEND {
            let v = inst.children[args[1].first];
            if args[1].bits == 0 {
                let sent, err = http_key(ctx,inst,v,HR_OUTGOING,true);
                if err.kind != wcomp::ComponentErrorKind.None { unref_message(ctx,key); return err; }
                m.response = sent;
                if ctx.transport.fd >= 0 {
                    ctx.transport.key = sent;
                    http_early_reply(ctx,sent);
                }
            } else { m.error = v.bits as i64; }
            unref_message(ctx,key);
        } else if id == HTTP_HEADERS || id == HTTP_REQ_HEADERS || id == HTTP_RES_HEADERS || id == HTTP_OUT_HEADERS {
            return http_snapshot(ctx,inst,m.headers,out);
        } else if id == HTTP_CONSUME || id == HTTP_RES_CONSUME || id == HTTP_REQ_BODY || id == HTTP_OUT_BODY {
            if m.body_taken { out.bits = 1; return wcomp::ComponentError {}; }
            let input = id == HTTP_CONSUME || id == HTTP_RES_CONSUME;
            m.refs += 1;
            var body = wcomp::ComponentVal {};
            let err = http_own(ctx,inst,body,if input { HR_BODY } else { HR_WRITER },key);
            if err.kind != wcomp::ComponentErrorKind.None { return err; }
            m.body_taken = true;
            out = wcomp::variant_value(inst,out.ty,0,body);
        } else if id == HTTP_WRITE || id == HTTP_STREAM {
            if m.stream_taken { out.bits = 1; return wcomp::ComponentError {}; }
            var stream = wcomp::ComponentVal {};
            if id == HTTP_WRITE {
                ctx.next_output += 1;
                let err = p2_handle(inst,stream,ctx.output,ctx.own_output,ctx.next_output);
                if err.kind != wcomp::ComponentErrorKind.None { return err; }
                let oslot, ois_new = slot_put(ctx.slot_map, ctx.slot_free, SLOT_TAG_OUTPUT, ctx.next_output, ctx.outputs.items.len);
                let oval = Output { http: key, stream: 0, .. };
                if ois_new { ctx.outputs.items.push(oval); } else { ctx.outputs.items[oslot] = oval; }
                ctx.outputs.count += 1;
            } else {
                ctx.next_input += 1;
                let err = p2_handle(inst,stream,ctx.input,ctx.own_input,ctx.next_input);
                if err.kind != wcomp::ComponentErrorKind.None { return err; }
                let _ = ctx.http_inputs.insert(ctx.next_input, key as i64);
            }
            m.refs += 1;
            m.stream_taken = true;
            out = wcomp::variant_value(inst,out.ty,0,stream);
        } else if id == HTTP_END {
            let err = http_end(ctx,inst,key,m,args[1],out);
            if err.kind == wcomp::ComponentErrorKind.None { http_early_reply(ctx,key); }
            unref_message(ctx,key);
            return err;
        } else if id == HTTP_FINISH {
            if m.exchange.streaming {
                m.exchange.discard = true;
                let _ = http_upload(ctx,m,false);
            }
            return http_own(ctx,inst,out,HR_TRAILERS,key);
        } else if id == HTTP_FUTURE_SUB || id == HTTP_TRAILER_SUB {
            return http_pollable(ctx,inst,key,out,id == HTTP_FUTURE_SUB);
        } else if id == HTTP_TRAILERS || id == HTTP_FUTURE_GET {
            if m.exchange.streaming && !http_upload(ctx,m,false) { return wcomp::ComponentError {}; }
            return http_future(ctx,inst,key,m,id == HTTP_TRAILERS,out);
        } else { http_metadata(ctx,inst,m,id,args,out); }
        return wcomp::ComponentError {};
    }
    return wcomp::resource_error("missing HTTP message");
}
