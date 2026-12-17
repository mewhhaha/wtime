namespace wwasi;

import runtime.store;
import component.linker;
import component.error;
import wasi.context;
import wasi.http_dispatch;
import wasi.preview2;

fn run_wasi_http_incoming_handler(eng: wrt::Engine&, s: wrt::Store&, inst: wcomp::ComponentInstance&,
    ctx: Preview2&, req: HttpRequest, response: HttpResponse&) -> wcomp::ComponentError {
    let empty: HttpField[0] = [];
    return run_http_handler(eng,s,inst,ctx,req,response,empty) { event, params, out =>
        preview2_call(ctx,s,inst,event,params,out)
    };
}
