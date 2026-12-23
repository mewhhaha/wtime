namespace wwasi;

import std;
import component.linker;
import component.resource;
import component.error;
import wasi.context;
import wasi.fs_types;
import wasi.net_types;

let HR_FIELDS: i64 = 0;
let HR_INCOMING: i64 = 1;
let HR_REQUEST: i64 = 2;
let HR_OPTIONS: i64 = 3;
let HR_PARAM: i64 = 4;
let HR_RESPONSE: i64 = 5;
let HR_BODY: i64 = 6;
let HR_TRAILERS: i64 = 7;
let HR_OUTGOING: i64 = 8;
let HR_WRITER: i64 = 9;
let HR_FUTURE: i64 = 10;

let HTTP_ERR: u32 = 200;
let HTTP_FIELDS: u32 = 201;
let HTTP_FROM: u32 = 202;
let HTTP_GET: u32 = 203;
let HTTP_HAS: u32 = 204;
let HTTP_SET: u32 = 205;
let HTTP_DELETE: u32 = 206;
let HTTP_APPEND: u32 = 207;
let HTTP_ENTRIES: u32 = 208;
let HTTP_CLONE: u32 = 209;
let HTTP_METHOD: u32 = 210;
let HTTP_PATH: u32 = 211;
let HTTP_SCHEME: u32 = 212;
let HTTP_AUTHORITY: u32 = 213;
let HTTP_HEADERS: u32 = 214;
let HTTP_CONSUME: u32 = 215;
let HTTP_REQUEST: u32 = 216;
let HTTP_REQ_BODY: u32 = 217;
let HTTP_REQ_METHOD: u32 = 218;
let HTTP_SET_METHOD: u32 = 219;
let HTTP_REQ_PATH: u32 = 220;
let HTTP_SET_PATH: u32 = 221;
let HTTP_REQ_SCHEME: u32 = 222;
let HTTP_SET_SCHEME: u32 = 223;
let HTTP_REQ_AUTHORITY: u32 = 224;
let HTTP_SET_AUTHORITY: u32 = 225;
let HTTP_REQ_HEADERS: u32 = 226;
let HTTP_OPTIONS: u32 = 227;
let HTTP_CONNECT: u32 = 228;
let HTTP_SET_CONNECT: u32 = 229;
let HTTP_FIRST: u32 = 230;
let HTTP_SET_FIRST: u32 = 231;
let HTTP_BETWEEN: u32 = 232;
let HTTP_SET_BETWEEN: u32 = 233;
let HTTP_SEND: u32 = 234;
let HTTP_STATUS: u32 = 235;
let HTTP_RES_HEADERS: u32 = 236;
let HTTP_RES_CONSUME: u32 = 237;
let HTTP_STREAM: u32 = 238;
let HTTP_FINISH: u32 = 239;
let HTTP_TRAILER_SUB: u32 = 240;
let HTTP_TRAILERS: u32 = 241;
let HTTP_RESPONSE: u32 = 242;
let HTTP_CODE: u32 = 243;
let HTTP_SET_CODE: u32 = 244;
let HTTP_OUT_HEADERS: u32 = 245;
let HTTP_OUT_BODY: u32 = 246;
let HTTP_WRITE: u32 = 247;
let HTTP_END: u32 = 248;
let HTTP_FUTURE_SUB: u32 = 249;
let HTTP_FUTURE_GET: u32 = 250;
let HTTP_HANDLE: u32 = 251;
let HTTP_REQ_OPTIONS: u32 = 252;
let HTTP_CLONE_OPTIONS: u32 = 253;

fn add_http(l: wcomp::ComponentLinker&, ctx: Preview2&) -> wcomp::ComponentError {
    let g = wcomp::linker_instance(l, 0, "wasi:http/types@0.2.0");
    let handler = wcomp::linker_instance(l, 0, "wasi:http/outgoing-handler@0.2.0");
    // The first failure is kept and stops later registrations.
    var failed = wcomp::ComponentError {};
    fn resource(group: i64, name: const u8[:], rid: u32) {
        if failed.kind == wcomp::ComponentErrorKind.None { failed = wcomp::linker_resource(l, group, name, rid); }
    }
    ctx.http.wait = wcomp::fresh_resource_type_id();
    resource(g, "pollable", ctx.pollable);
    resource(g, "input-stream", ctx.input);
    resource(g, "output-stream", ctx.output);
    resource(g, "io-error", ctx.error_id);
    let names = ["fields", "incoming-request", "outgoing-request", "request-options", "response-outparam",
        "incoming-response", "incoming-body", "future-trailers", "outgoing-response", "outgoing-body", "future-incoming-response"];
    for i in names.len {
        let rid = wcomp::fresh_resource_type_id();
        ctx.http.ids[i] = rid;
        ctx.http.own[i] = wcomp::handle_type(l, rid, true);
        ctx.http.borrow[i] = wcomp::handle_type(l, rid, false);
        resource(g, names[i], rid);
        if i == HR_REQUEST || i == HR_OPTIONS || i == HR_FUTURE { resource(handler, names[i], rid); }
    }
    resource(g, "headers", ctx.http.ids[HR_FIELDS]);
    resource(g, "trailers", ctx.http.ids[HR_FIELDS]);
    let own = ctx.http.own;
    let borrow = ctx.http.borrow;
    let unit: i64[0] = [];
    let str = wcomp::STRING;
    wcomp::bind_member(l, g, "field-key", 3, str);
    wcomp::bind_member(l, g, "field-value", 3, ctx.bytes_ty);
    wcomp::bind_member(l, g, "status-code", 3, wcomp::U16);
    let method = named_type(l, g, "method", 0x71, "get head post put delete connect options trace patch other", [0,0,0,0,0,0,0,0,0,str]);
    let scheme = named_type(l, g, "scheme", 0x71, "HTTP HTTPS other", [0,0,str]);
    let header = named_type(l, g, "header-error", 0x71, "invalid-syntax forbidden immutable", unit);
    let text = unary_type(l, 0x6b, str);
    let schemeOpt = unary_type(l, 0x6b, scheme);
    let small = unary_type(l, 0x6b, wcomp::U32);
    let duration = unary_type(l, 0x6b, wcomp::U64);
    let code = http_error_type(l, g, text, small, duration);
    ctx.http.error = code;
    ctx.http.header_error = header;
    wcomp::bind_member(l, handler, "error-code", 3, code);
    let ioerr = wcomp::handle_type(l, ctx.error_id, false);
    let optErr = unary_type(l, 0x6b, code);
    ctx.http.pair = net_tuple(l, [str,ctx.bytes_ty]);
    let entries = unary_type(l, 0x70, ctx.http.pair);
    let values = unary_type(l, 0x70, ctx.bytes_ty);
    let fieldsResult = result_type(l, own[HR_FIELDS], header);
    let edit = result_type(l, 0, header);
    let consume = result_type(l, own[HR_BODY], 0);
    let body = result_type(l, own[HR_WRITER], 0);
    let responseResult = result_type(l, own[HR_OUTGOING], code);
    let input = result_type(l, ctx.own_input, 0);
    let output = result_type(l, ctx.own_output, 0);
    let maybeFields = unary_type(l, 0x6b, own[HR_FIELDS]);
    let maybeOptions = unary_type(l, 0x6b, own[HR_OPTIONS]);
    let finished = result_type(l, 0, code);
    let started = result_type(l, own[HR_FUTURE], code);
    let trailers = unary_type(l, 0x6b, result_type(l, result_type(l, maybeFields, code), 0));
    let future = unary_type(l, 0x6b, result_type(l, result_type(l, own[HR_RESPONSE], code), 0));
    fn declare(group: i64, name: const u8[:], params: const i64[:], ty: i64, id: u32) {
        if failed.kind != wcomp::ComponentErrorKind.None { return; }
        ctx.http.results[id-HTTP_ERR] = ty;
        failed = wcomp::linker_func(l, group, name, params, ty, id);
    }
    declare(g, "http-error-code", [ioerr], optErr, HTTP_ERR);
    declare(g, "[constructor]fields", unit, own[HR_FIELDS], HTTP_FIELDS);
    declare(g, "[static]fields.from-list", [entries], fieldsResult, HTTP_FROM);
    declare(g, "[method]fields.get", [borrow[HR_FIELDS], str], values, HTTP_GET);
    declare(g, "[method]fields.has", [borrow[HR_FIELDS], str], wcomp::BOOL, HTTP_HAS);
    declare(g, "[method]fields.set", [borrow[HR_FIELDS], str, values], edit, HTTP_SET);
    declare(g, "[method]fields.delete", [borrow[HR_FIELDS], str], edit, HTTP_DELETE);
    declare(g, "[method]fields.append", [borrow[HR_FIELDS], str, ctx.bytes_ty], edit, HTTP_APPEND);
    declare(g, "[method]fields.entries", [borrow[HR_FIELDS]], entries, HTTP_ENTRIES);
    declare(g, "[method]fields.clone", [borrow[HR_FIELDS]], own[HR_FIELDS], HTTP_CLONE);
    declare(g, "[method]incoming-request.method", [borrow[HR_INCOMING]], method, HTTP_METHOD);
    declare(g, "[method]incoming-request.path-with-query", [borrow[HR_INCOMING]], text, HTTP_PATH);
    declare(g, "[method]incoming-request.scheme", [borrow[HR_INCOMING]], schemeOpt, HTTP_SCHEME);
    declare(g, "[method]incoming-request.authority", [borrow[HR_INCOMING]], text, HTTP_AUTHORITY);
    declare(g, "[method]incoming-request.headers", [borrow[HR_INCOMING]], own[HR_FIELDS], HTTP_HEADERS);
    declare(g, "[method]incoming-request.consume", [borrow[HR_INCOMING]], consume, HTTP_CONSUME);
    declare(g, "[constructor]outgoing-request", [own[HR_FIELDS]], own[HR_REQUEST], HTTP_REQUEST);
    declare(g, "[method]outgoing-request.body", [borrow[HR_REQUEST]], body, HTTP_REQ_BODY);
    declare(g, "[method]outgoing-request.method", [borrow[HR_REQUEST]], method, HTTP_REQ_METHOD);
    declare(g, "[method]outgoing-request.set-method", [borrow[HR_REQUEST], method], ctx.unit_result, HTTP_SET_METHOD);
    declare(g, "[method]outgoing-request.path-with-query", [borrow[HR_REQUEST]], text, HTTP_REQ_PATH);
    declare(g, "[method]outgoing-request.set-path-with-query", [borrow[HR_REQUEST], text], ctx.unit_result, HTTP_SET_PATH);
    declare(g, "[method]outgoing-request.scheme", [borrow[HR_REQUEST]], schemeOpt, HTTP_REQ_SCHEME);
    declare(g, "[method]outgoing-request.set-scheme", [borrow[HR_REQUEST], schemeOpt], ctx.unit_result, HTTP_SET_SCHEME);
    declare(g, "[method]outgoing-request.authority", [borrow[HR_REQUEST]], text, HTTP_REQ_AUTHORITY);
    declare(g, "[method]outgoing-request.set-authority", [borrow[HR_REQUEST], text], ctx.unit_result, HTTP_SET_AUTHORITY);
    declare(g, "[method]outgoing-request.headers", [borrow[HR_REQUEST]], own[HR_FIELDS], HTTP_REQ_HEADERS);
    declare(g, "[constructor]request-options", unit, own[HR_OPTIONS], HTTP_OPTIONS);
    declare(g, "[method]request-options.connect-timeout", [borrow[HR_OPTIONS]], duration, HTTP_CONNECT);
    declare(g, "[method]request-options.set-connect-timeout", [borrow[HR_OPTIONS], duration], ctx.unit_result, HTTP_SET_CONNECT);
    declare(g, "[method]request-options.first-byte-timeout", [borrow[HR_OPTIONS]], duration, HTTP_FIRST);
    declare(g, "[method]request-options.set-first-byte-timeout", [borrow[HR_OPTIONS], duration], ctx.unit_result, HTTP_SET_FIRST);
    declare(g, "[method]request-options.between-bytes-timeout", [borrow[HR_OPTIONS]], duration, HTTP_BETWEEN);
    declare(g, "[method]request-options.set-between-bytes-timeout", [borrow[HR_OPTIONS], duration], ctx.unit_result, HTTP_SET_BETWEEN);
    declare(g, "[static]response-outparam.set", [own[HR_PARAM], responseResult], 0, HTTP_SEND);
    declare(g, "[method]incoming-response.status", [borrow[HR_RESPONSE]], wcomp::U16, HTTP_STATUS);
    declare(g, "[method]incoming-response.headers", [borrow[HR_RESPONSE]], own[HR_FIELDS], HTTP_RES_HEADERS);
    declare(g, "[method]incoming-response.consume", [borrow[HR_RESPONSE]], consume, HTTP_RES_CONSUME);
    declare(g, "[method]incoming-body.stream", [borrow[HR_BODY]], input, HTTP_STREAM);
    declare(g, "[static]incoming-body.finish", [own[HR_BODY]], own[HR_TRAILERS], HTTP_FINISH);
    declare(g, "[method]future-trailers.subscribe", [borrow[HR_TRAILERS]], ctx.own_poll, HTTP_TRAILER_SUB);
    declare(g, "[method]future-trailers.get", [borrow[HR_TRAILERS]], trailers, HTTP_TRAILERS);
    declare(g, "[constructor]outgoing-response", [own[HR_FIELDS]], own[HR_OUTGOING], HTTP_RESPONSE);
    declare(g, "[method]outgoing-response.status-code", [borrow[HR_OUTGOING]], wcomp::U16, HTTP_CODE);
    declare(g, "[method]outgoing-response.set-status-code", [borrow[HR_OUTGOING], wcomp::U16], ctx.unit_result, HTTP_SET_CODE);
    declare(g, "[method]outgoing-response.headers", [borrow[HR_OUTGOING]], own[HR_FIELDS], HTTP_OUT_HEADERS);
    declare(g, "[method]outgoing-response.body", [borrow[HR_OUTGOING]], body, HTTP_OUT_BODY);
    declare(g, "[method]outgoing-body.write", [borrow[HR_WRITER]], output, HTTP_WRITE);
    declare(g, "[static]outgoing-body.finish", [own[HR_WRITER], maybeFields], finished, HTTP_END);
    declare(g, "[method]future-incoming-response.subscribe", [borrow[HR_FUTURE]], ctx.own_poll, HTTP_FUTURE_SUB);
    declare(g, "[method]future-incoming-response.get", [borrow[HR_FUTURE]], future, HTTP_FUTURE_GET);
    declare(handler, "handle", [own[HR_REQUEST], maybeOptions], started, HTTP_HANDLE);
    return failed;
}

fn http_error_type(l: wcomp::ComponentLinker&, g: i64, text: i64, small: i64, duration: i64) -> i64 {
    let dns = named_type(l, g, "DNS-error-payload", 0x72, "rcode info-code", [text, unary_type(l, 0x6b, wcomp::U16)]);
    let tls = named_type(l, g, "TLS-alert-received-payload", 0x72, "alert-id alert-message", [unary_type(l, 0x6b, wcomp::U8), text]);
    let size = named_type(l, g, "field-size-payload", 0x72, "field-name field-size", [text, small]);
    var payload: i64[39] = [0; 39];
    payload[1] = dns;
    payload[14] = tls;
    payload[22] = unary_type(l, 0x6b, size);
    for i in [17,28] { payload[i] = duration; }
    for i in [21,23,26,29] { payload[i] = small; }
    for i in [24,27,30] { payload[i] = size; }
    for i in [31,32,38] { payload[i] = text; }
    let code = named_type(l, g, "error-code", 0x71,
        "DNS-timeout DNS-error destination-not-found destination-unavailable destination-IP-prohibited destination-IP-unroutable connection-refused connection-terminated connection-timeout connection-read-timeout connection-write-timeout connection-limit-reached TLS-protocol-error TLS-certificate-error TLS-alert-received HTTP-request-denied HTTP-request-length-required HTTP-request-body-size HTTP-request-method-invalid HTTP-request-URI-invalid HTTP-request-URI-too-long HTTP-request-header-section-size HTTP-request-header-size HTTP-request-trailer-section-size HTTP-request-trailer-size HTTP-response-incomplete HTTP-response-header-section-size HTTP-response-header-size HTTP-response-body-size HTTP-response-trailer-section-size HTTP-response-trailer-size HTTP-response-transfer-coding HTTP-response-content-coding HTTP-response-timeout HTTP-upgrade-failed HTTP-protocol-error loop-detected configuration-error internal-error", payload);
    return code;
}

fn add_p3_http(l: wcomp::ComponentLinker&, ctx: Preview2&) -> wcomp::ComponentError {
    let g = wcomp::linker_instance(l, 0, "wasi:http/types@0.3.0");
    let handler = wcomp::linker_instance(l, 0, "wasi:http/client@0.3.0");
    let names = ["fields", "request", "response", "request-options"];
    let kinds = [HR_FIELDS, HR_REQUEST, HR_RESPONSE, HR_OPTIONS];
    for i in names.len {
        let rid = wcomp::fresh_resource_type_id();
        ctx.http.ids[kinds[i]] = rid;
        ctx.http.own[kinds[i]] = wcomp::handle_type(l, rid, true);
        ctx.http.borrow[kinds[i]] = wcomp::handle_type(l, rid, false);
        let e = wcomp::linker_resource(l, g, names[i], rid);
        if e.kind != wcomp::ComponentErrorKind.None { return e; }
        if kinds[i] == HR_REQUEST || kinds[i] == HR_RESPONSE {
            let client = wcomp::linker_resource(l, handler, names[i], rid);
            if client.kind != wcomp::ComponentErrorKind.None { return client; }
        }
    }
    let own = ctx.http.own;
    let borrow = ctx.http.borrow;
    let unit: i64[0] = [];
    let str = wcomp::STRING;
    wcomp::bind_member(l, g, "field-name", 3, str);
    wcomp::bind_member(l, g, "field-value", 3, ctx.bytes_ty);
    wcomp::bind_member(l, g, "status-code", 3, wcomp::U16);
    let method = named_type(l, g, "method", 0x71, "get head post put delete connect options trace patch other", [0,0,0,0,0,0,0,0,0,str]);
    let scheme = named_type(l, g, "scheme", 0x71, "HTTP HTTPS other", [0,0,str]);
    let text = unary_type(l, 0x6b, str);
    let header = named_type(l, g, "header-error", 0x71, "invalid-syntax forbidden immutable size-exceeded other", [0,0,0,0,text]);
    let schemeOpt = unary_type(l, 0x6b, scheme);
    let small = unary_type(l, 0x6b, wcomp::U32);
    let duration = unary_type(l, 0x6b, wcomp::U64);
    let code = http_error_type(l, g, text, small, duration);
    ctx.http.error = code;
    ctx.http.header_error = header;
    wcomp::bind_member(l, handler, "error-code", 3, code);
    ctx.http.pair = net_tuple(l, [str,ctx.bytes_ty]);
    let entries = unary_type(l, 0x70, ctx.http.pair);
    let values = unary_type(l, 0x70, ctx.bytes_ty);
    let fieldsResult = result_type(l, own[HR_FIELDS], header);
    let edit = result_type(l, 0, header);
    let maybeFields = unary_type(l, 0x6b, own[HR_FIELDS]);
    let maybeOptions = unary_type(l, 0x6b, own[HR_OPTIONS]);
    let contents = unary_type(l, 0x6b, ctx.cli.stream);
    let done = unary_type(l, 0x65, result_type(l, 0, code));
    let trailers = unary_type(l, 0x65, result_type(l, maybeFields, code));
    let consume = net_tuple(l, [ctx.cli.stream, trailers]);
    fn declare(group: i64, name: const u8[:], params: const i64[:], ty: i64, id: u32) {
        ctx.http.results[id-HTTP_ERR] = ty;
        let e = wcomp::linker_func(l, group, name, params, ty, id, id == HTTP_HANDLE);
        if e.kind != wcomp::ComponentErrorKind.None { return e from add_p3_http; }
    }
    declare(g, "[constructor]fields", unit, own[HR_FIELDS], HTTP_FIELDS);
    declare(g, "[static]fields.from-list", [entries], fieldsResult, HTTP_FROM);
    declare(g, "[method]fields.get", [borrow[HR_FIELDS], str], values, HTTP_GET);
    declare(g, "[method]fields.has", [borrow[HR_FIELDS], str], wcomp::BOOL, HTTP_HAS);
    declare(g, "[method]fields.set", [borrow[HR_FIELDS], str, values], edit, HTTP_SET);
    declare(g, "[method]fields.delete", [borrow[HR_FIELDS], str], edit, HTTP_DELETE);
    declare(g, "[method]fields.append", [borrow[HR_FIELDS], str, ctx.bytes_ty], edit, HTTP_APPEND);
    declare(g, "[method]fields.copy-all", [borrow[HR_FIELDS]], entries, HTTP_ENTRIES);
    declare(g, "[method]fields.clone", [borrow[HR_FIELDS]], own[HR_FIELDS], HTTP_CLONE);
    let optError = named_type(l, g, "request-options-error", 0x71, "not-supported immutable other", [0,0,text]);
    let changed = result_type(l, 0, optError);
    let opt = borrow[HR_OPTIONS];
    declare(g, "[constructor]request-options", unit, own[HR_OPTIONS], HTTP_OPTIONS);
    declare(g, "[method]request-options.clone", [opt], own[HR_OPTIONS], HTTP_CLONE_OPTIONS);
    declare(g, "[method]request-options.get-connect-timeout", [opt], duration, HTTP_CONNECT);
    declare(g, "[method]request-options.set-connect-timeout", [opt,duration], changed, HTTP_SET_CONNECT);
    declare(g, "[method]request-options.get-first-byte-timeout", [opt], duration, HTTP_FIRST);
    declare(g, "[method]request-options.set-first-byte-timeout", [opt,duration], changed, HTTP_SET_FIRST);
    declare(g, "[method]request-options.get-between-bytes-timeout", [opt], duration, HTTP_BETWEEN);
    declare(g, "[method]request-options.set-between-bytes-timeout", [opt,duration], changed, HTTP_SET_BETWEEN);
    declare(g, "[method]request.get-options", [borrow[HR_REQUEST]], maybeOptions, HTTP_REQ_OPTIONS);
    declare(g, "[static]request.new", [own[HR_FIELDS], contents, trailers, maybeOptions], net_tuple(l, [own[HR_REQUEST], done]), HTTP_REQUEST);
    declare(g, "[method]request.get-method", [borrow[HR_REQUEST]], method, HTTP_REQ_METHOD);
    declare(g, "[method]request.set-method", [borrow[HR_REQUEST], method], ctx.unit_result, HTTP_SET_METHOD);
    declare(g, "[method]request.get-path-with-query", [borrow[HR_REQUEST]], text, HTTP_REQ_PATH);
    declare(g, "[method]request.set-path-with-query", [borrow[HR_REQUEST], text], ctx.unit_result, HTTP_SET_PATH);
    declare(g, "[method]request.get-scheme", [borrow[HR_REQUEST]], schemeOpt, HTTP_REQ_SCHEME);
    declare(g, "[method]request.set-scheme", [borrow[HR_REQUEST], schemeOpt], ctx.unit_result, HTTP_SET_SCHEME);
    declare(g, "[method]request.get-authority", [borrow[HR_REQUEST]], text, HTTP_REQ_AUTHORITY);
    declare(g, "[method]request.set-authority", [borrow[HR_REQUEST], text], ctx.unit_result, HTTP_SET_AUTHORITY);
    declare(g, "[method]request.get-headers", [borrow[HR_REQUEST]], own[HR_FIELDS], HTTP_REQ_HEADERS);
    declare(g, "[static]request.consume-body", [own[HR_REQUEST],done], consume, HTTP_CONSUME);
    declare(g, "[static]response.new", [own[HR_FIELDS],contents,trailers], net_tuple(l, [own[HR_RESPONSE],done]), HTTP_RESPONSE);
    declare(g, "[method]response.set-status-code", [borrow[HR_RESPONSE],wcomp::U16], ctx.unit_result, HTTP_SET_CODE);
    declare(g, "[method]response.get-status-code", [borrow[HR_RESPONSE]], wcomp::U16, HTTP_STATUS);
    declare(g, "[method]response.get-headers", [borrow[HR_RESPONSE]], own[HR_FIELDS], HTTP_RES_HEADERS);
    declare(g, "[static]response.consume-body", [own[HR_RESPONSE],done], consume, HTTP_RES_CONSUME);
    declare(handler, "send", [own[HR_REQUEST]], result_type(l, own[HR_RESPONSE], code), HTTP_HANDLE);
    return wcomp::ComponentError {};
}
