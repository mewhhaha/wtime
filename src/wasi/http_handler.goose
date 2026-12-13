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
import wasi.http_dispatch;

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
fn run_wasi_http_incoming_handler(eng: wrt::Engine&, s: wrt::Store&, inst: wcomp::ComponentInstance&,
    ctx: Preview2&, req: HttpRequest, response: HttpResponse&) -> wcomp::ComponentError {
    var data: u8[>..] = [];
    var count: i64 = 0;
    for field in req.headers {
        if add_header(ctx,data,count,field.name,field.value) >= 0 { return wcomp::canon_error("invalid incoming HTTP request headers"); }
    }
    var m = HttpMessage { immutable: true, .. };
    http_put(ctx,m.headers,data);
    http_put(ctx,m.method,req.method);
    http_put(ctx,m.scheme,req.scheme);
    http_put(ctx,m.path,req.path_with_query);
    http_put(ctx,m.authority,req.authority);
    http_put(ctx,m.body,req.body);
    return invoke_http_message(eng,s,inst,ctx,m,response);
}
