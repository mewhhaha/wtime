namespace wwasi;

import std;
import wasi.pool;
import wasi.h2_transport;
import os;
import dictionary;
import wasi.clock;
import wasi.stdio;
import wasi.random;
import component.linker;
import component.resource;
import component.indirect;
import component.error;
import runtime.store;

import wasi.context;
import wasi.fs_types;
import wasi.http_types;
import wasi.http_fields;
import wasi.http;
import wasi.http_send;
import wasi.http_client;
import wasi.net_types;
import wasi.sockets;
import wasi.socket_io;
import wasi.resolver;
import wasi.filesystem;

// Reuse a prelinked Preview 2 component with a fresh context. Only the
// type indices and resource identities belong to the shared linker.
// Grants, limits, descriptors and live resources belong to each Store.
fn copy_preview2_types(src: const Preview2&, dst: Preview2&) {
    dst.http = src.http;
    dst.net = src.net;
    dst.descriptor = src.descriptor;
    dst.dir_stream = src.dir_stream;
    dst.fs_results = src.fs_results;
    dst.fs_error_option = src.fs_error_option;
    dst.input = src.input;
    dst.own_input = src.own_input;
    dst.error_id = src.error_id;
    dst.own_error = src.own_error;
    dst.stream_error = src.stream_error;
    dst.bytes_ty = src.bytes_ty;
    dst.seed_ty = src.seed_ty;
    dst.read_result = src.read_result;
    dst.output = src.output;
    dst.own_output = src.own_output;
    dst.stdio_wait = src.stdio_wait;
    dst.pollable = src.pollable;
    dst.own_poll = src.own_poll;
    dst.indices = src.indices;
    dst.environment = src.environment;
    dst.arguments = src.arguments;
    dst.datetime = src.datetime;
    dst.terminal_in_id = src.terminal_in_id;
    dst.terminal_out_id = src.terminal_out_id;
    dst.terminal_in = src.terminal_in;
    dst.terminal_out = src.terminal_out;
    dst.check_result = src.check_result;
    dst.write_result = src.write_result;
    dst.unit_result = src.unit_result;
}

fn add_poll(l: wcomp::ComponentLinker&, ctx: Preview2&, streams: i64) -> wcomp::ComponentError {
    let group = wcomp::linker_instance(l, 0, "wasi:io/poll@0.2.0");
    let clock = wcomp::linker_instance(l, 0, "wasi:clocks/monotonic-clock@0.2.0");
    ctx.stdio_wait = wcomp::fresh_resource_type_id();
    ctx.pollable = wcomp::fresh_resource_type_id();
    ctx.own_poll = wcomp::handle_type(l, ctx.pollable, true);
    let borrow = wcomp::handle_type(l, ctx.pollable, false);
    let groups: i64[3] = [group, clock, streams];
    for g in groups {
        let r = wcomp::linker_resource(l, g, "pollable", ctx.pollable);
        if r.kind != wcomp::ComponentErrorKind.None { return r; }
    }
    let one: i64[1] = [borrow];
    let block_fn = wcomp::linker_func(l, group, "[method]pollable.block", one, 0, P2_BLOCK);
    if block_fn.kind != wcomp::ComponentErrorKind.None { return block_fn; }
    let ready = wcomp::linker_func(l, group, "[method]pollable.ready", one, wcomp::BOOL, P2_READY);
    if ready.kind != wcomp::ComponentErrorKind.None { return ready; }
    let many: i64[1] = [unary_type(l, 0x70, borrow)];
    ctx.indices = unary_type(l, 0x70, wcomp::U32);
    let poll = wcomp::linker_func(l, group, "poll", many, ctx.indices, P2_POLL);
    if poll.kind != wcomp::ComponentErrorKind.None { return poll; }

    wcomp::bind_member(l, clock, "duration", 3, wcomp::U64);
    wcomp::bind_member(l, clock, "instant", 3, wcomp::U64);
    let unit: i64[0] = [];
    let now = wcomp::linker_func(l, clock, "now", unit, wcomp::U64, P2_NOW);
    if now.kind != wcomp::ComponentErrorKind.None { return now; }
    let res = wcomp::linker_func(l, clock, "resolution", unit, wcomp::U64, P2_MONO_RES);
    if res.kind != wcomp::ComponentErrorKind.None { return res; }
    let wall = wcomp::linker_instance(l, 0, "wasi:clocks/wall-clock@0.2.0");
    let start = l.fields.len;
    let seconds = wcomp::save_name(l, "seconds");
    let nanos = wcomp::save_name(l, "nanoseconds");
    l.fields.push(wcomp::TypeField { name: seconds, ty: wcomp::U64 });
    l.fields.push(wcomp::TypeField { name: nanos, ty: wcomp::U32 });
    ctx.datetime = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x72, first: start, end: l.fields.len, .. });
    wcomp::bind_member(l, wall, "datetime", 3, ctx.datetime);
    let date = wcomp::linker_func(l, wall, "now", unit, ctx.datetime, P2_WALL);
    if date.kind != wcomp::ComponentErrorKind.None { return date; }
    let resolution = wcomp::linker_func(l, wall, "resolution", unit, ctx.datetime, P2_WALL_RES);
    if resolution.kind != wcomp::ComponentErrorKind.None { return resolution; }
    let duration: i64[1] = [wcomp::U64];
    let timer = wcomp::linker_func(l, clock, "subscribe-duration", duration, ctx.own_poll, P2_TIMER);
    if timer.kind != wcomp::ComponentErrorKind.None { return timer; }
    return wcomp::linker_func(l, clock, "subscribe-instant", duration, ctx.own_poll, P2_INSTANT);
}

fn add_stdio(l: wcomp::ComponentLinker&, ctx: Preview2&, streams: i64, bytes: i64, stream_err: i64) -> wcomp::ComponentError {
    let unit: i64[0] = [];
    let stdin = wcomp::linker_instance(l, 0, "wasi:cli/stdin@0.2.0");
    ctx.input = wcomp::fresh_resource_type_id();
    ctx.own_input = wcomp::handle_type(l, ctx.input, true);
    let groups: i64[2] = [stdin, streams];
    for group in groups {
        let declared = wcomp::linker_resource(l, group, "input-stream", ctx.input);
        if declared.kind != wcomp::ComponentErrorKind.None { return declared; }
    }
    let input = wcomp::linker_func(l, stdin, "get-stdin", unit, ctx.own_input, P2_STDIN);
    if input.kind != wcomp::ComponentErrorKind.None { return input; }
    let borrowed = wcomp::handle_type(l, ctx.output, false);
    ctx.check_result = result_type(l, wcomp::U64, stream_err);
    ctx.read_result = result_type(l, bytes, stream_err);
    let read_args: i64[2] = [wcomp::handle_type(l, ctx.input, false), wcomp::U64];
    let reads = ["[method]input-stream.read", "[method]input-stream.blocking-read",
        "[method]input-stream.skip", "[method]input-stream.blocking-skip"];
    for i in reads.len {
        let read = wcomp::linker_func(l, streams, reads[i], read_args,
            if i < 2 { ctx.read_result } else { ctx.check_result }, P2_READ+(i as u32));
        if read.kind != wcomp::ComponentErrorKind.None { return read; }
    }
    let splice_args: i64[3] = [borrowed, read_args[0], wcomp::U64];
    let splices = ["[method]output-stream.splice", "[method]output-stream.blocking-splice"];
    for i in splices.len {
        let e = wcomp::linker_func(l, streams, splices[i], splice_args, ctx.check_result, P2_SPLICE+(i as u32));
        if e.kind != wcomp::ComponentErrorKind.None { return e; }
    }
    let subscribe = wcomp::linker_func(l, streams, "[method]input-stream.subscribe", read_args[..1], ctx.own_poll, P2_IN_SUBSCRIBE);
    if subscribe.kind != wcomp::ComponentErrorKind.None { return subscribe; }
    let out: i64[1] = [borrowed];
    let check = wcomp::linker_func(l, streams, "[method]output-stream.check-write", out, ctx.check_result, P2_CHECK_WRITE);
    if check.kind != wcomp::ComponentErrorKind.None { return check; }
    let write_args: i64[2] = [borrowed, bytes];
    let write = wcomp::linker_func(l, streams, "[method]output-stream.write", write_args, ctx.write_result, P2_WRITE);
    if write.kind != wcomp::ComponentErrorKind.None { return write; }
    let zero_args: i64[2] = [borrowed, wcomp::U64];
    let zero = wcomp::linker_func(l, streams, "[method]output-stream.write-zeroes", zero_args, ctx.write_result, P2_ZEROES);
    if zero.kind != wcomp::ComponentErrorKind.None { return zero; }
    let blocking = wcomp::linker_func(l, streams, "[method]output-stream.blocking-write-zeroes-and-flush", zero_args, ctx.write_result, P2_ZEROES_FLUSH);
    if blocking.kind != wcomp::ComponentErrorKind.None { return blocking; }
    let drain = wcomp::linker_func(l, streams, "[method]output-stream.flush", out, ctx.write_result, P2_ASYNC_FLUSH);
    if drain.kind != wcomp::ComponentErrorKind.None { return drain; }
    let flush = wcomp::linker_func(l, streams, "[method]output-stream.blocking-flush", out, ctx.write_result, P2_FLUSH);
    if flush.kind != wcomp::ComponentErrorKind.None { return flush; }
    let sub = wcomp::linker_func(l, streams, "[method]output-stream.subscribe", out, ctx.own_poll, P2_OUT_SUBSCRIBE);
    if sub.kind != wcomp::ComponentErrorKind.None { return sub; }

    return add_environment(l, ctx);
}

fn add_environment(l: wcomp::ComponentLinker&, ctx: Preview2&) -> wcomp::ComponentError {
    let unit: i64[0] = [];
    let env = wcomp::linker_instance(l, 0, if ctx.preview3 { "wasi:cli/environment@0.3.0" } else { "wasi:cli/environment@0.2.0" });
    let first = l.fields.len;
    for _i in 2 { l.fields.push(wcomp::TypeField { ty: wcomp::STRING, .. }); }
    let pair = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x6f, first: first, end: l.fields.len, .. });
    ctx.environment = unary_type(l, 0x70, pair);
    let env_fn = wcomp::linker_func(l, env, "get-environment", unit, ctx.environment, P2_ENV);
    if env_fn.kind != wcomp::ComponentErrorKind.None { return env_fn; }

    ctx.arguments = unary_type(l, 0x70, wcomp::STRING);
    let args_fn = wcomp::linker_func(l, env, "get-arguments", unit, ctx.arguments, P2_ARGS);
    if args_fn.kind != wcomp::ComponentErrorKind.None { return args_fn; }

    let in_id = wcomp::fresh_resource_type_id();
    let out_id = wcomp::fresh_resource_type_id();
    ctx.terminal_in_id = in_id;
    ctx.terminal_out_id = out_id;
    ctx.terminal_in = unary_type(l, 0x6b, wcomp::handle_type(l, in_id, true));
    ctx.terminal_out = unary_type(l, 0x6b, wcomp::handle_type(l, out_id, true));
    let interfaces = ["wasi:cli/terminal-input@0.2.0", "wasi:cli/terminal-output@0.2.0",
        "wasi:cli/terminal-stdin@0.2.0", "wasi:cli/terminal-stdout@0.2.0", "wasi:cli/terminal-stderr@0.2.0"];
    let interfaces3 = ["wasi:cli/terminal-input@0.3.0", "wasi:cli/terminal-output@0.3.0",
        "wasi:cli/terminal-stdin@0.3.0", "wasi:cli/terminal-stdout@0.3.0", "wasi:cli/terminal-stderr@0.3.0"];
    let methods = ["get-terminal-stdin", "get-terminal-stdout", "get-terminal-stderr"];
    for i in 5 {
        let is_in = i == 0 || i == 2;
        let group = wcomp::linker_instance(l, 0, if ctx.preview3 { interfaces3[i] } else { interfaces[i] });
        let res = wcomp::linker_resource(l, group, if is_in { "terminal-input" } else { "terminal-output" }, if is_in { in_id } else { out_id });
        if res.kind != wcomp::ComponentErrorKind.None { return res; }
        if i >= 2 {
            let f = wcomp::linker_func(l, group, methods[i-2], unit, if is_in { ctx.terminal_in } else { ctx.terminal_out },
                if is_in { P2_TERM_IN } else if i == 3 { P2_TERM_OUT } else { P2_TERM_ERR });
            if f.kind != wcomp::ComponentErrorKind.None { return f; }
        }
    }
    return wcomp::ComponentError {};
}

fn add_preview2(l: wcomp::ComponentLinker&, ctx: Preview2&) -> wcomp::ComponentError {
    let unit: i64[0] = [];
    let err_id = wcomp::fresh_resource_type_id();
    let errors = wcomp::linker_instance(l, 0, "wasi:io/error@0.2.0");
    let r = wcomp::linker_resource(l, errors, "error", err_id);
    if r.kind != wcomp::ComponentErrorKind.None { return r; }
    let debug = wcomp::linker_func(l, errors, "[method]error.to-debug-string",
        [wcomp::handle_type(l,err_id,false)], wcomp::STRING, P2_ERROR_DEBUG);
    if debug.kind != wcomp::ComponentErrorKind.None { return debug; }
    let own_err = wcomp::handle_type(l, err_id, true);
    let first = l.fields.len;
    let failed = wcomp::save_name(l, "last-operation-failed");
    let closed = wcomp::save_name(l, "closed");
    l.fields.push(wcomp::TypeField { name: failed, ty: own_err });
    l.fields.push(wcomp::TypeField { name: closed, ty: 0 });
    let stream_err = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x71, first: first, end: l.fields.len, .. });
    ctx.write_result = result_type(l, 0, stream_err);
    ctx.unit_result = result_type(l, 0, 0);
    l.fields.push(wcomp::TypeField { ty: wcomp::U8, .. });
    let bytes = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x70, first: l.fields.len-1, end: l.fields.len, .. });

    ctx.stream_error = stream_err;
    ctx.error_id = err_id;
    ctx.own_error = own_err;
    ctx.bytes_ty = bytes;
    let random = add_random(l, bytes, ctx.seed_ty);
    if random.kind != wcomp::ComponentErrorKind.None { return random; }
    // stdout, stderr and streams expose the very same nominal resource.
    ctx.output = wcomp::fresh_resource_type_id();
    ctx.own_output = wcomp::handle_type(l, ctx.output, true);
    let borrowed = wcomp::handle_type(l, ctx.output, false);
    let streams = wcomp::linker_instance(l, 0, "wasi:io/streams@0.2.0");
    wcomp::bind_member(l, streams, "stream-error", 3, stream_err);
    for j in 3 {
        var group = streams;
        if j != 2 {
            group = wcomp::linker_instance(l, 0, if j == 0 { "wasi:cli/stdout@0.2.0" } else { "wasi:cli/stderr@0.2.0" });
            let declared = wcomp::linker_func(l, group, if j == 0 { "get-stdout" } else { "get-stderr" },
                unit, ctx.own_output, if j == 0 { P2_STDOUT } else { P2_STDERR });
            if declared.kind != wcomp::ComponentErrorKind.None { return declared; }
        }
        let resource = wcomp::linker_resource(l, group, "output-stream", ctx.output);
        if resource.kind != wcomp::ComponentErrorKind.None { return resource; }
    }
    let write_args: i64[2] = [borrowed, bytes];
    let write = wcomp::linker_func(l, streams, "[method]output-stream.blocking-write-and-flush", write_args, ctx.write_result, P2_WRITE_FLUSH);
    if write.kind != wcomp::ComponentErrorKind.None { return write; }
    let err_res = wcomp::linker_resource(l, streams, "error", err_id);
    if err_res.kind != wcomp::ComponentErrorKind.None { return err_res; }
    let poll = add_poll(l, ctx, streams);
    if poll.kind != wcomp::ComponentErrorKind.None { return poll; }
    let stdio = add_stdio(l, ctx, streams, bytes, stream_err);
    if stdio.kind != wcomp::ComponentErrorKind.None { return stdio; }
    let files = add_filesystem(l, ctx);
    if files.kind != wcomp::ComponentErrorKind.None { return files; }
    let sockets = add_sockets(l, ctx);
    if sockets.kind != wcomp::ComponentErrorKind.None { return sockets; }
    let http = add_http(l, ctx);
    if http.kind != wcomp::ComponentErrorKind.None { return http; }
    return add_exit(l, ctx);
}

fn add_exit(l: wcomp::ComponentLinker&, ctx: Preview2&) -> wcomp::ComponentError {
    let exits = wcomp::linker_instance(l, 0, if ctx.preview3 { "wasi:cli/exit@0.3.0" } else { "wasi:cli/exit@0.2.0" });
    let status: i64[1] = [ctx.unit_result];
    let e = wcomp::linker_func(l, exits, "exit", status, 0, P2_EXIT);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    let code: i64[1] = [wcomp::U8];
    return wcomp::linker_func(l, exits, "exit-with-code", code, 0, P2_EXIT_CODE);
}

fn p2_emit(ctx: Preview2&, entry: Output&, socket: u64, blocking: bool, bytes: const u8[:]) -> i64 {
    if entry.http != 0 { return http_write(ctx,entry.http,bytes); }
    if socket != 0 { return tcp_write(ctx, socket, bytes, blocking, false); }
    if entry.file.fd >= 0 { return write_file_stream(entry.file, bytes); }
    let stream = entry.stream;
    command_output(ctx,stream == P2_STDOUT,bytes);
    return 0;
}

fn error_debug(ctx: Preview2&, inst: wcomp::ComponentInstance&, arg: wcomp::ComponentVal,
    result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let key,e = wcomp::get_payload(inst.resources,ctx.error_id,arg.bits as u32,ctx.error_id);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    let fslot = slot_get(ctx.slot_map, SLOT_TAG_FAIL, key);
    if fslot >= 0 {
        let failure = ctx.failures.items[fslot];
        var msg: u8[..256] = "";
        if failure.http >= 0 {
            msg.append("HTTP incoming body error: ");
            match failure.http {
                7 => msg.append("ConnectionTerminated"),
                9 => msg.append("ConnectionReadTimeout"),
                17 => format(msg,"HttpRequestBodySize(Some(",failure.limit,"))"),
                25 => msg.append("HttpResponseIncomplete"),
                29 => format(msg,"HttpResponseTrailerSectionSize(Some(",failure.limit,"))"),
                35 => msg.append("HttpProtocolError"),
                _ => msg.append("InternalError(None)"),
            }
        } else if failure.http_output && failure.errno == -27 {
            format(msg,"HTTP response body exceeded max_http_body_bytes (",failure.limit,")");
        } else { format(msg,"I/O error (os error ",0-failure.errno,")"); }
        result = http_scalar(inst,wcomp::STRING,msg);
        return wcomp::ComponentError {};
    }
    return wcomp::resource_error("missing stream error");
}

fn stream_failed(ctx: Preview2&, inst: wcomp::ComponentInstance&, result: wcomp::ComponentVal&, ty: i64,
    code: i64, input: u64 = 0, output: u64 = 0) -> wcomp::ComponentError {
    var failure = StreamFailure { errno: code, .. };
    if input != 0 {
        let m = ctx.messages.get(input);
        if m { failure.http = m.error; failure.limit = m.error_limit; }
    } else if output != 0 {
        failure.http_output = true;
        failure.limit = ctx.max_http_body_bytes;
    }
    var error = wcomp::ComponentVal {};
    ctx.next_error += 1;
    let e = p2_handle(inst, error, ctx.error_id, ctx.own_error, ctx.next_error);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    let fslot, fnew = slot_put(ctx.slot_map, ctx.slot_free, SLOT_TAG_FAIL, ctx.next_error, ctx.failures.items.len);
    if fnew { ctx.failures.items.push(failure); } else { ctx.failures.items[fslot] = failure; }
    ctx.failures.count += 1;
    let failed = wcomp::variant_value(inst, ctx.stream_error, 0, error);
    result = wcomp::variant_value(inst, ty, 1, failed);
    return wcomp::ComponentError {};
}

// The reference host allocates one scratch memory lazily for the
// Preview 1 bridge. Direct Goose calls use host buffers, but must still
// respect that slot before observing any I/O effects.
fn uses_bridge(id: u32) -> bool {
    if id == P2_ENV || id == P2_ARGS || id == P2_EXIT || id == P2_EXIT_CODE { return true; }
    if id == P2_NOW || id == P2_TIMER || id == P2_WALL || id == P2_WALL_RES || id == P2_MONO_RES { return true; }
    if id >= P2_RANDOM_BYTES && id <= P2_INSECURE_SEED { return true; }
    if id == FS_DIRS { return true; }
    return id >= FS_FLAGS && id <= FS_SAME && id != FS_LIST && id != FS_NEXT;
}

fn take_bridge(ctx: Preview2&) -> bool {
    if ctx.pool.limit == 0 || ctx.bridge_owned { return true; }
    if ctx.bridge_channel >= 0 {
        ctx.bridge_owned = request_http_bridge(ctx);
        return ctx.bridge_owned;
    }
    if take_slots(ctx.pool,SlotRequest { memories: 1,.. }) != 0 { return false; }
    ctx.held.memories += 1;
    ctx.bridge_owned = true;
    return true;
}

fn bridge_limit(ctx: const Preview2&) -> wcomp::ComponentError {
    return wcomp::component_error(wcomp::ComponentErrorKind.Runtime,
        str("maximum concurrent memories limit of ",ctx.pool.limit," reached"));
}

fn p2_output(ctx: Preview2&, inst: wcomp::ComponentInstance&, id: u32, args: const wcomp::ComponentVal[:],
    result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let key, found = wcomp::get_payload(inst.resources, ctx.output, args[0].bits as u32, ctx.output);
    if found.kind != wcomp::ComponentErrorKind.None { return found; }
    var socket: u64 = 0;
    let tslot = slot_get(ctx.slot_map, SLOT_TAG_SOCK_OUT, key);
    if tslot >= 0 {
        let target = ctx.socket_outputs.items[tslot];
        if id == P2_OUT_SUBSCRIBE { return net_pollable(ctx, inst, result, target); }
        socket = target.key;
    }
    let oslot = slot_get(ctx.slot_map, SLOT_TAG_OUTPUT, key);
    if oslot >= 0 {
        let entry = &ctx.outputs.items[oslot];
        if id == P2_OUT_SUBSCRIBE && entry.http != 0 { return http_pollable(ctx,inst,entry.http,result,true); }
        if id == P2_OUT_SUBSCRIBE && entry.file.fd >= 0 { return p2_handle(inst, result, ctx.pollable, ctx.own_poll, 0); }
        if id == P2_OUT_SUBSCRIBE { return p2_stdio_pollable(ctx, inst, result, entry.stream as u64); }
        if entry.http == 0 && !take_bridge(ctx) { return bridge_limit(ctx); }
        if entry.http != 0 {
            let msg = ctx.messages.get(entry.http);
            if msg {
                if !msg.finished && id == P2_CHECK_WRITE {
                    if !http_output_ready(ctx,entry.http) {
                        entry.permit = 0;
                        result = wcomp::variant_value(inst,ctx.check_result,0,wcomp::ComponentVal { ty: wcomp::U64, .. });
                        return wcomp::ComponentError {};
                    }
                    let left = http_remaining(ctx,entry.http,msg);
                    var space: i64 = 65536;
                    let tx = &ctx.transport;
                    if tx.key == entry.http && !tx.h2 && !tx.head && msg.status != 204 && msg.status != 304 {
                        space -= msg.body.len;
                    }
                    entry.permit = if left <= 0 || space <= 0 { 0 } else if left > space { space as u64 } else { left as u64 };
                    if ctx.transport.key == entry.http && (left <= 0 || ctx.transport.failed) {
                        return stream_failed(ctx,inst,result,ctx.check_result,if left <= 0 { -27 } else { -32 },0,entry.http);
                    }
                    result = wcomp::variant_value(inst,ctx.check_result,0,wcomp::ComponentVal { ty: wcomp::U64, bits: entry.permit, .. });
                    return wcomp::ComponentError {};
                }
                if msg.finished {
                    let ty = if id == P2_CHECK_WRITE { ctx.check_result } else { ctx.write_result };
                    entry.permit = 0;
                    result = wcomp::variant_value(inst,ty,1,wcomp::ComponentVal { ty: ctx.stream_error, bits: 1, .. });
                    return wcomp::ComponentError {};
                }
            }
        }
        if id == P2_CHECK_WRITE {
            if socket != 0 {
                let cap = tcp_capacity(ctx, socket);
                entry.permit = if cap < 0 { 0 } else { cap as u64 };
                if cap < 0 { return stream_failed(ctx, inst, result, ctx.check_result, cap); }
                result = wcomp::variant_value(inst, ctx.check_result, 0, wcomp::ComponentVal { ty: wcomp::U64, bits: entry.permit, .. });
                return wcomp::ComponentError {};
            }
            let bit: i64 = 1 << entry.stream;
            let ready = if entry.file.fd >= 0 { 1 } else { stdio_poll(bit, 0) };
            if ready > 0 && (ready & (bit << 3)) != 0 {
                entry.permit = 0;
                result = wcomp::variant_value(inst, ctx.check_result, 1, wcomp::ComponentVal { ty: ctx.stream_error, bits: 1, .. });
                return wcomp::ComponentError {};
            }
            entry.permit = if ready > 0 { 65536 } else { 0 };
            result = wcomp::variant_value(inst, ctx.check_result, 0, wcomp::ComponentVal { ty: wcomp::U64, bits: entry.permit, .. });
            return wcomp::ComponentError {};
        }
        let blocking = id == P2_WRITE_FLUSH || id == P2_ZEROES_FLUSH || id == P2_FLUSH;
        if id == P2_FLUSH || id == P2_ASYNC_FLUSH {
            entry.permit = 0;
            if entry.http != 0 {
                let rc = if blocking { http_flush(ctx,entry.http) } else { http_request_flush(ctx,entry.http) };
                if rc < 0 { return stream_failed(ctx,inst,result,ctx.write_result,rc,0,entry.http); }
            }
            if socket != 0 {
                let rc = tcp_write(ctx, socket, "", blocking, true);
                if rc < 0 { return stream_failed(ctx, inst, result, ctx.write_result, rc, 0, entry.http); }
            }
            result.ty = ctx.write_result;
            return wcomp::ComponentError {};
        }
        let zeroes = id == P2_ZEROES || id == P2_ZEROES_FLUSH;
        let size: u64 = if zeroes { args[1].bits } else { args[1].length as u64 };
        var msg: u8[..128] = "";
        if id == P2_WRITE || id == P2_ZEROES {
            if size > entry.permit {
                format(msg, "output-stream.write", if zeroes { "-zeroes" } else { "" },
                    " length ", size, " exceeds check-write permit ", entry.permit);
                return wcomp::canon_error(msg);
            }
            entry.permit -= size;
        } else {
            if zeroes && size > ZEROES_LIMIT {
                format(msg, "output-stream.blocking-write-zeroes-and-flush length ", size, " exceeds cap ", ZEROES_LIMIT);
                return wcomp::component_error(wcomp::ComponentErrorKind.LimitExceeded, msg);
            }
            entry.permit = 0;
        }
        if zeroes && size > 0 {
            var chunk: u8[>..] = [];
            chunk.resize(if size > 65536 { 65536 } else { size as i64 }, 0);
            var remaining = size as i64;
            while remaining > 0 {
                let n = if remaining > chunk.len { chunk.len } else { remaining };
                let rc = p2_emit(ctx, entry, socket, blocking, chunk[..n]);
                if rc < 0 { return stream_failed(ctx, inst, result, ctx.write_result, rc, 0, entry.http); }
                remaining -= n;
            }
        } else if !zeroes && size > 0 {
            let rc = p2_emit(ctx, entry, socket, blocking, wcomp::byte_contents(inst, args[1]));
            if rc < 0 { return stream_failed(ctx, inst, result, ctx.write_result, rc, 0, entry.http); }
        }
        if blocking && entry.http != 0 {
            let rc = http_flush(ctx,entry.http);
            if rc < 0 { return stream_failed(ctx,inst,result,ctx.write_result,rc,0,entry.http); }
        }
        result.ty = ctx.write_result;
        return wcomp::ComponentError {};
    }
    return wcomp::resource_error("unknown output stream");
}

fn p2_stdio_pollable(ctx: Preview2&, inst: wcomp::ComponentInstance&, result: wcomp::ComponentVal&,
    fd: u64) -> wcomp::ComponentError {
    let h, e = wcomp::new_host_own(inst.resources, ctx.pollable, ctx.stdio_wait, fd);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    result.ty = ctx.own_poll;
    result.bits = h.table_id as u64;
    return wcomp::ComponentError {};
}

fn p2_read(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, id: u32,
    args: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let key, found = wcomp::get_payload(inst.resources, ctx.input, args[0].bits as u32, ctx.input);
    if found.kind != wcomp::ComponentErrorKind.None { return found; }
    let tslot = slot_get(ctx.slot_map, SLOT_TAG_SOCK_IN, key);
    if id == P2_IN_SUBSCRIBE {
        if tslot >= 0 { return net_pollable(ctx, inst, result, ctx.socket_inputs.items[tslot]); }
        let http = ctx.http_inputs.get(key);
        if http { return http_pollable(ctx,inst,http as u64,result); }
        if slot_get(ctx.slot_map, SLOT_TAG_FILE_IN, key) >= 0 || !s.wasi_inherit_stdin { return p2_handle(inst, result, ctx.pollable, ctx.own_poll, 0); }
        return p2_stdio_pollable(ctx, inst, result, 0);
    }
    if tslot < 0 && !ctx.http_inputs.contains(key) && !take_bridge(ctx) { return bridge_limit(ctx); }
    let skip = id == P2_SKIP || id == P2_BLOCK_SKIP;
    let blocking = id == P2_BLOCK_READ || id == P2_BLOCK_SKIP;
    let ty = if skip { ctx.check_result } else { ctx.read_result };
    let start = inst.bytes.len;
    let want: i64 = if args[1].bits > 65536 { 65536 } else { args[1].bits as i64 };
    var n: i64 = 0;
    var closed = ctx.closed_inputs.contains(key);
    if !closed && want > 0 {
        let fslot = slot_get(ctx.slot_map, SLOT_TAG_FILE_IN, key);
        let http = ctx.http_inputs.get(key);
        if http {
            n = http_read(ctx,inst,http as u64,want,skip,blocking);
            if n < 0 && n != -11 { return stream_failed(ctx,inst,result,ty,n,http as u64); }
        } else if tslot >= 0 {
            let target = ctx.socket_inputs.items[tslot];
            inst.bytes.resize(start+want, 0);
            n = tcp_read(ctx, s, target.key, inst.bytes[start..], blocking);
            inst.bytes.resize(if !skip && n > 0 { start+n } else { start }, 0);
            if n < 0 && n != -11 { return stream_failed(ctx, inst, result, ty, n); }
        } else if fslot >= 0 {
            inst.bytes.resize(start+want, 0);
            n = read_file_stream(&ctx.file_inputs.items[fslot], inst.bytes[start..]);
            inst.bytes.resize(if !skip && n > 0 { start+n } else { start }, 0);
            if n < 0 { return stream_failed(ctx, inst, result, ty, n); }
        } else if !s.wasi_inherit_stdin {
            let left = s.wasi_stdin.len-s.wasi_stdin_pos;
            n = if left < want { left } else { want };
            if !skip { inst.bytes.append(s.wasi_stdin[s.wasi_stdin_pos..s.wasi_stdin_pos+n]); }
            s.wasi_stdin_pos += n;
        } else {
            inst.bytes.resize(start+want, 0);
            loop {
                if epoch_expired(ctx) { return epoch_error(); }
                if s.cancelled { return wcomp::component_error(wcomp::ComponentErrorKind.Runtime, "execution cancelled during read"); }
                n = stdio_read(inst.bytes[start..]);
                if n == -4 { continue; }
                if n != -11 || !blocking { break; }
                let ready = stdio_poll(1, 10);
                if ready < 0 && ready != -4 { n = ready; break; }
            }
            inst.bytes.resize(if !skip && n > 0 { start+n } else { start }, 0);
            if n == -38 {
                return wcomp::component_error(wcomp::ComponentErrorKind.Runtime, "stdin readiness unavailable on this host");
            }
            if n < 0 && n != -11 {
                return stream_failed(ctx, inst, result, ty, n);
            }
        }
        // Zero bytes means EOF. EAGAIN means the stream is still open.
        if n == 0 { closed = true; let _ = ctx.closed_inputs.insert(key, 1); }
        if n == -11 { n = 0; }
    }
    if closed {
        result = wcomp::variant_value(inst, ty, 1, wcomp::ComponentVal { ty: ctx.stream_error, bits: 1, .. });
    } else {
        let value = if skip { wcomp::ComponentVal { ty: wcomp::U64, bits: n as u64, .. } }
            else { wcomp::ComponentVal { ty: ctx.bytes_ty, bits: start as u64, length: n, .. } };
        result = wcomp::variant_value(inst, ty, 0, value);
    }
    return wcomp::ComponentError {};
}

// Reserve destination capacity before touching the source. Never leave
// a permit behind on EOF, an error, a zero-length transfer or a short read.
fn p2_splice(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, blocking: bool,
    args: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let key, found = wcomp::get_payload(inst.resources,ctx.output,args[0].bits as u32,ctx.output);
    if found.kind != wcomp::ComponentErrorKind.None { return found; }
    let oslot = slot_get(ctx.slot_map, SLOT_TAG_OUTPUT, key);
    if oslot >= 0 {
        let dst = &ctx.outputs.items[oslot];
        var want = args[2].bits;
        if blocking && want == 0 && dst.http != 0 {
            let msg = ctx.messages.get(dst.http);
            if msg {
                if !msg.finished && !ctx.transport.failed {
                    dst.permit = 0;
                    result = wcomp::variant_value(inst,ctx.check_result,0,wcomp::ComponentVal { ty: wcomp::U64, .. });
                    return wcomp::ComponentError {};
                }
            }
        }
        let tslot = slot_get(ctx.slot_map, SLOT_TAG_SOCK_OUT, key);
        var socket: u64 = 0;
        if tslot >= 0 { socket = ctx.socket_outputs.items[tslot].key; }
        loop {
            let start = inst.children.len;
            let e = p2_output(ctx,inst,P2_CHECK_WRITE,args[..1],result);
            let permit = dst.permit;
            dst.permit = 0;
            if e.kind != wcomp::ComponentErrorKind.None || result.bits != 0 { return e; }
            // The permit is internal. Do not retain its payload on retries.
            inst.children.resize(start,wcomp::ComponentVal {});
            if permit > 0 || want == 0 || !blocking || (dst.http != 0 && ctx.transport.key != dst.http) {
                if want > permit { want = permit; }
                break;
            }
            if epoch_expired(ctx) { return epoch_error(); }
            if s.cancelled { return wcomp::component_error(wcomp::ComponentErrorKind.Runtime,"execution cancelled during splice"); }
            if dst.http != 0 {
                let rc = http_flush(ctx,dst.http);
                if rc < 0 { return stream_failed(ctx,inst,result,ctx.check_result,rc,0,dst.http); }
            } else if socket != 0 {
                let rc = tcp_write(ctx,socket,"",true,true);
                if rc < 0 { return stream_failed(ctx,inst,result,ctx.check_result,rc,0,dst.http); }
            } else { let _ = stdio_poll(1 << dst.stream,10); }
        }
        if want == 0 {
            result = wcomp::variant_value(inst,ctx.check_result,0,wcomp::ComponentVal { ty: wcomp::U64, .. });
            return wcomp::ComponentError {};
        }
        let read_args = [args[1],wcomp::ComponentVal { ty: wcomp::U64, bits: want, .. }];
        var read = wcomp::ComponentVal {};
        let e = p2_read(ctx,s,inst,if blocking { P2_BLOCK_READ } else { P2_READ },read_args,read);
        if e.kind != wcomp::ComponentErrorKind.None { return e; }
        if read.bits != 0 {
            read.ty = ctx.check_result;
            result = read;
            return wcomp::ComponentError {};
        }
        let bytes = wcomp::byte_contents(inst,inst.children[read.first]);
        if bytes.len > 0 {
            let rc = p2_emit(ctx,dst,socket,blocking,bytes);
            if rc < 0 { return stream_failed(ctx,inst,result,ctx.check_result,rc,0,dst.http); }
        }
        result = wcomp::variant_value(inst,ctx.check_result,0,wcomp::ComponentVal { ty: wcomp::U64, bits: bytes.len as u64, .. });
        return wcomp::ComponentError {};
    }
    return wcomp::resource_error("unknown splice destination");
}

struct Subscription {
    resolver: u64 = 0,
    http: u64 = 0,
    done: bool = false,
    network: i64 = -1,
    mask: i64 = 0,
    deadline: u64 = 0,
}

fn p2_poll(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, id: u32, arg: wcomp::ComponentVal,
    result: wcomp::ComponentVal&, cooperative: bool) -> wcomp::ComponentError {
    let count: i64 = if id == P2_POLL { arg.length } else { 1 };
    if count == 0 { return wcomp::canon_error("poll list must not be empty"); }
    var events: Subscription[>..] = [];
    var sockets: u8[>..] = [];
    var mask: i64 = 0;
    var earliest: u64 = 0xffffffffffffffff;
    var timer = false;
    for i in count {
        let handle = if id == P2_POLL { inst.children[arg.first+i].bits } else { arg.bits };
        let entry, err = wcomp::owner_entry(inst.resources, ctx.pollable, handle as u32);
        if err.kind != wcomp::ComponentErrorKind.None { return err; }
        let p = entry.payload;
        if p.kind == ctx.pollable {
            events.push(Subscription { deadline: p.key, .. });
            if p.key < earliest { earliest = p.key; }
            timer = true;
        } else if p.kind == ctx.http.wait {
            events.push(Subscription { http: p.key, .. });
        } else if p.kind == ctx.net.wait {
            let wslot = slot_get(ctx.slot_map, SLOT_TAG_WAIT, p.key);
            if wslot >= 0 && ctx.socket_waits.items[wslot].resolver {
                events.push(Subscription { resolver: ctx.socket_waits.items[wslot].key, .. });
                continue;
            }
            let pos = network_event(ctx, p.key, sockets);
            events.push(Subscription { network: pos, .. });
            if pos < 0 { earliest = 0; timer = true; }
        } else if p.kind == ctx.stdio_wait && p.key <= 2 {
            let bit: i64 = 1 << (p.key as u32);
            mask |= bit;
            events.push(Subscription { mask: bit, .. });
        } else { return wcomp::resource_error("invalid pollable"); }
    }
    // Rust resolves every borrowed handle before it creates the bridge.
    // Preserve the canonical ABI error for an empty list above.
    if !take_bridge(ctx) { return bridge_limit(ctx); }
    let base = sockets.len;
    var now = wasi_peek_time(s, 1);
    var ready: i64 = 0;
    loop {
        if epoch_expired(ctx) { return epoch_error(); }
        if s.cancelled { return wcomp::component_error(wcomp::ComponentErrorKind.Runtime, "execution cancelled during poll"); }
        sockets.resize(base,0);
        var transfer_ready = false;
        // A handler can wait on a timer or on request data while a
        // response flush is outstanding. Drive it once per poll cycle.
        let output = ctx.transport.key;
        var writable = true;
        if output != 0 {
            writable = http_output_ready(ctx,output);
            if !writable { http_interest(ctx,output,sockets); }
        }
        for i in count {
            if events[i].resolver != 0 {
                let key = events[i].resolver;
                events[i].done = resolver_ready(ctx,key);
                if events[i].done { transfer_ready = true; }
                else {
                    let rslot = slot_get(ctx.slot_map, SLOT_TAG_RESOLVER, key);
                    if rslot >= 0 { dns_interest(ctx, ctx.resolvers.items[rslot].token, sockets); }
                }
                continue;
            }
            let k = events[i].http;
            if k != 0 {
                events[i].done = if k == output { writable } else { http_progress(ctx,k) };
                if events[i].done { transfer_ready = true; }
                else if k != output { http_interest(ctx,k,sockets); }
            }
        }
        let immediate = transfer_ready || id == P2_READY || (timer && now >= earliest);
        var timeout: i64 = 0;
        if !immediate && !(s.wasi_virtual_clock && timer) {
            let ms = if timer { (earliest-now-1)/1000000+1 } else { 10 };
            timeout = if ms > 10 { 10 } else { ms as i64 };
        }
        if ctx.epoch_deadline >= 0 {
            let left = ctx.epoch_deadline-clock_ns();
            if left <= 0 { return epoch_error(); }
            if timeout*1000000 > left { timeout = (left-1)/1000000+1; }
        }
        let delay = timeout;
        if cooperative { timeout = 0; }
        if mask != 0 {
            ready = stdio_poll(mask, if sockets.len == 0 { timeout } else { 0 });
            if ready == -4 { now = wasi_peek_time(s, 1); continue; }
            if ready < 0 { return wcomp::component_error(wcomp::ComponentErrorKind.Runtime, "stdio polling unavailable on this host"); }
        } else if sockets.len == 0 && timeout > 0 { sleep_ms(timeout); }
        if sockets.len > 0 {
            let n = poll_network(sockets, if ready > 0 { 0 } else { timeout });
            if n == -4 { now = wasi_peek_time(s, 1); continue; }
            if n < 0 { return wcomp::component_error(wcomp::ComponentErrorKind.Runtime, "socket poll failed"); }
            if n != 0 {
                for j in base/8 {
                    if sockets[8*j+6] != 0 || sockets[8*j+7] != 0 { ready |= 64; break; }
                }
            }
        }
        if transfer_ready { ready |= 128; }
        if !immediate && ready == 0 && s.wasi_virtual_clock && timer { wasi_advance(s, earliest-now); }
        now = wasi_peek_time(s, 1);
        if ready != 0 || id == P2_READY || (timer && now >= earliest) { break; }
        if cooperative {
            // Return to the embedding with lifted arguments still live.
            // Recheck descriptors on the next tick and timers at their
            // deadline, subject to the same epoch and cancellation checks.
            let tick = if mask != 0 || sockets.len != 0 { 1 } else { delay };
            inst.wake_ns = io_deadline(ctx,clock_ns()+tick*1000000);
            result.pending = true;
            return wcomp::ComponentError {};
        }
    }
    if id == P2_READY {
        result.ty = wcomp::BOOL;
        result.bits = if ready != 0 || (timer && now >= earliest) { 1 } else { 0 };
    } else if id == P2_POLL {
        result.ty = ctx.indices;
        result.first = inst.children.len;
        for i in count {
            let event = events[i];
            let active = if event.http != 0 || event.resolver != 0 { event.done } else if event.network >= 0 { sockets[event.network+6] != 0 || sockets[event.network+7] != 0 }
                         else if event.mask != 0 { (event.mask & ready) != 0 } else { event.deadline <= now };
            if active {
                inst.children.push(wcomp::ComponentVal { ty: wcomp::U32, bits: i as u64, .. });
                result.length += 1;
            }
        }
    }
    return wcomp::ComponentError {};
}

fn p2_environment(ctx: Preview2&, s: const wrt::Store&, inst: wcomp::ComponentInstance&, result: wcomp::ComponentVal&) {
    let pair = wcomp::list_element(inst.bindings, ctx.environment);
    result.ty = ctx.environment;
    result.length = s.wasi_env_starts.len;
    result.first = inst.children.len;
    inst.children.resize(result.first+result.length, wcomp::ComponentVal {});
    for i in result.length {
        let start = s.wasi_env_starts[i];
        let end = if i+1 == result.length { s.wasi_env.len-1 } else { s.wasi_env_starts[i+1]-1 };
        var eq = start;
        while eq < end && s.wasi_env[eq] != '=' { eq += 1; }
        inst.children[result.first+i] = wcomp::ComponentVal { ty: pair, length: 2, first: inst.children.len, .. };
        p2_string(inst, s.wasi_env[start..eq]);
        p2_string(inst, s.wasi_env[eq+1..end]);
    }
}

fn epoch_expired(ctx: Preview2&) -> bool {
    if ctx.epoch_deadline >= 0 && clock_ns() >= ctx.epoch_deadline { ctx.epoch_expired = true; }
    return ctx.epoch_expired;
}

fn epoch_error() -> wcomp::ComponentError {
    return wcomp::component_error(wcomp::ComponentErrorKind.Runtime,"execution interrupted");
}

fn preview2_call(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, event: wcomp::ComponentHostCall,
    args: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let err = preview2_dispatch(ctx,s,inst,event,args,result);
    if epoch_expired(ctx) { return epoch_error(); }
    return err;
}

fn preview2_dispatch(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, event: wcomp::ComponentHostCall,
    args: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    if event.destructor.callback.kind == wcomp::DestructorKind.Payload {
        if event.destructor.payload.kind == ctx.error_id {
            if slot_remove(ctx.slot_map, ctx.slot_free, SLOT_TAG_FAIL, event.destructor.payload.key) >= 0 {
                ctx.failures.count -= 1;
            }
        }
        release_http(ctx, event.destructor.payload.kind, event.destructor.payload.key);
        release_socket(ctx, event.destructor.payload.kind, event.destructor.payload.key);
        release_file(ctx, event.destructor.payload.kind, event.destructor.payload.key);
        if event.destructor.payload.kind == ctx.input { let _ = ctx.closed_inputs.remove(event.destructor.payload.key); }
        if event.destructor.payload.kind == ctx.output {
            if slot_remove(ctx.slot_map, ctx.slot_free, SLOT_TAG_OUTPUT, event.destructor.payload.key) >= 0 {
                ctx.outputs.count -= 1;
            }
        }
        return wcomp::ComponentError {};
    }
    let id = event.id;
    if uses_bridge(id) && !take_bridge(ctx) { return bridge_limit(ctx); }
    if id == P2_ERROR_DEBUG { return error_debug(ctx,inst,args[0],result); }
    if id == P2_SPLICE || id == P2_BLOCK_SPLICE { return p2_splice(ctx,s,inst,id == P2_BLOCK_SPLICE,args,result); }
    if id >= HTTP_ERR && id <= HTTP_HANDLE { return http_call(ctx, inst, id, args, result); }
    if id >= NET_INSTANCE && id <= NET_SUBSCRIBE { return socket_call(ctx, inst, id, args, result); }
    if id >= FS_DIRS && id <= FS_ERROR { return file_call(ctx, s, inst, id, args, result); }
    if id >= P2_RANDOM_BYTES && id <= P2_INSECURE_SEED {
        return p2_random(s, inst, ctx.bytes_ty, ctx.seed_ty, id, args, result);
    }
    if id == P2_STDOUT || id == P2_STDERR {
        ctx.next_output += 1;
        let err = p2_handle(inst, result, ctx.output, ctx.own_output, ctx.next_output);
        if err.kind != wcomp::ComponentErrorKind.None { return err; }
        let oslot, onew = slot_put(ctx.slot_map, ctx.slot_free, SLOT_TAG_OUTPUT, ctx.next_output, ctx.outputs.items.len);
        let oval = Output { stream: id, .. };
        if onew { ctx.outputs.items.push(oval); } else { ctx.outputs.items[oslot] = oval; }
        ctx.outputs.count += 1;
    } else if id == P2_STDIN {
        ctx.next_input += 1;
        return p2_handle(inst, result, ctx.input, ctx.own_input, ctx.next_input);
    } else if id >= P2_READ && id <= P2_IN_SUBSCRIBE { return p2_read(ctx, s, inst, id, args, result); }
    else if id == P2_ASYNC_FLUSH || id == P2_WRITE_FLUSH || id == P2_ZEROES || id == P2_ZEROES_FLUSH || (id >= P2_CHECK_WRITE && id <= P2_OUT_SUBSCRIBE) {
        return p2_output(ctx, inst, id, args, result);
    } else if id == P2_POLL || id == P2_BLOCK || id == P2_READY {
        return p2_poll(ctx, s, inst, id, args[0], result, inst.sync_lift >= 0 && event.poll >= 0);
    } else if id == P2_TIMER || id == P2_INSTANT {
        let deadline = if id == P2_TIMER { advance_ns(wasi_peek_time(s, 1), args[0].bits) } else { args[0].bits };
        return p2_handle(inst, result, ctx.pollable, ctx.own_poll, deadline);
    } else if id == P2_NOW || id == P2_MONO_RES {
        result.ty = wcomp::U64;
        result.bits = if id == P2_NOW { wasi_peek_time(s, 1) } else { s.wasi_resolution };
    } else if id == P2_WALL || id == P2_WALL_RES {
        let ns = if id == P2_WALL { wasi_peek_time(s, 0) } else { s.wasi_resolution };
        result.ty = ctx.datetime;
        result.first = inst.children.len;
        result.length = 2;
        inst.children.push(wcomp::ComponentVal { ty: wcomp::U64, bits: ns / 1000000000, .. });
        inst.children.push(wcomp::ComponentVal { ty: wcomp::U32, bits: ns % 1000000000, .. });
    } else if id == P2_ARGS {
        result.ty = ctx.arguments;
        result.first = inst.children.len;
        result.length = s.host_args_starts.len;
        for i in result.length {
            let start = s.host_args_starts[i];
            p2_string(inst, s.host_args_bytes[start..start+s.host_args_lens[i]]);
        }
    } else if id == P2_ENV { p2_environment(ctx, s, inst, result); }
    else if id == P2_TERM_IN || id == P2_TERM_OUT || id == P2_TERM_ERR {
        let fd: i64 = if id == P2_TERM_IN { 0 } else if id == P2_TERM_OUT { 1 } else { 2 };
        let ty = if fd == 0 { ctx.terminal_in } else { ctx.terminal_out };
        result.ty = ty;
        let mode = ctx.terminal_overrides[fd];
        if mode > 0 || (mode < 0 && ctx.detect_terminals && stdio_terminal(fd)) {
            let own = inst.bindings.fields[inst.bindings.types[ty-128].first].ty;
            let resource = if fd == 0 { ctx.terminal_in_id } else { ctx.terminal_out_id };
            var handle = wcomp::ComponentVal {};
            let made = p2_handle(inst, handle, resource, own, fd as u64);
            if made.kind != wcomp::ComponentErrorKind.None { return made; }
            result = wcomp::variant_value(inst, ty, 1, handle);
        }
    }
    else if event.id == P2_EXIT || event.id == P2_EXIT_CODE {
        ctx.exited = true;
        ctx.code = args[0].bits as i32;
        // An exit import unwinds the guest immediately, even for status 0.
        return wcomp::component_error(wcomp::ComponentErrorKind.Runtime, "WASI exit");
    } else { return wcomp::link_error("unsupported Preview 2 import"); }
    return wcomp::ComponentError {};
}
