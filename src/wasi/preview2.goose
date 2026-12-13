namespace wwasi;

import std;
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

let P2_RUN = "wasi:cli/run@0.2.0";
let P2_STDOUT: u32 = 1;
let P2_STDERR: u32 = 2;
let P2_WRITE_FLUSH: u32 = 3;
let P2_EXIT: u32 = 4;
let P2_EXIT_CODE: u32 = 5;

let P2_STDIN: u32 = 6;
let P2_CHECK_WRITE: u32 = 7;
let P2_WRITE: u32 = 8;
let P2_FLUSH: u32 = 9;
let P2_OUT_SUBSCRIBE: u32 = 10;
let P2_ENV: u32 = 11;
let P2_TERM_IN: u32 = 12;
let P2_TERM_OUT: u32 = 13;
let P2_TIMER: u32 = 14;
let P2_BLOCK: u32 = 15;
let P2_POLL: u32 = 16;
let P2_READY: u32 = 17;
let P2_NOW: u32 = 18;
let P2_INSTANT: u32 = 19;
let P2_ARGS: u32 = 20;
let P2_WALL: u32 = 21;
let P2_WALL_RES: u32 = 22;
let P2_MONO_RES: u32 = 23;
let P2_ZEROES: u32 = 24;
let P2_ZEROES_FLUSH: u32 = 25;
let P2_READ: u32 = 26;
let P2_BLOCK_READ: u32 = 27;
let P2_SKIP: u32 = 28;
let P2_BLOCK_SKIP: u32 = 29;
let P2_IN_SUBSCRIBE: u32 = 30;
let P2_TERM_ERR: u32 = 31;
let ZEROES_LIMIT: u64 = 16777216;

struct Output {
    stream: u32,
    permit: u64 = 0,
}

root struct Preview2 {
    input: u32 = 0,
    own_input: i64 = 0,
    next_input: u64 = 0,
    closed_inputs: dictionary<u64, bool> = dictionary<u64, bool> {},
    error_id: u32 = 0,
    own_error: i64 = 0,
    stream_error: i64 = 0,
    bytes_ty: i64 = 0,
    seed_ty: i64 = 0,
    detect_terminals: bool = false,
    terminal_overrides: i64[3] = [-1; 3],
    read_result: i64 = 0,
    output: u32 = 0,
    own_output: i64 = 0,
    next_output: u64 = 0,
    outputs: dictionary<u64, Output> = dictionary<u64, Output> {},
    pollable: u32 = 0,
    own_poll: i64 = 0,
    indices: i64 = 0,
    environment: i64 = 0,
    arguments: i64 = 0,
    datetime: i64 = 0,
    terminal_in_id: u32 = 0,
    terminal_out_id: u32 = 0,
    terminal_in: i64 = 0,
    terminal_out: i64 = 0,
    check_result: i64 = 0,
    write_result: i64 = 0,
    unit_result: i64 = 0,
    exited: bool = false,
    code: i32 = 0,
}

fn result_type(l: wcomp::ComponentLinker&, ok: i64, err: i64) -> i64 {
    let first = l.fields.len;
    l.fields.push(wcomp::TypeField { ty: ok, .. });
    l.fields.push(wcomp::TypeField { ty: err, .. });
    return wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x6a, first: first, end: l.fields.len, .. });
}

fn unary_type(l: wcomp::ComponentLinker&, tag: u8, elem: i64) -> i64 {
    l.fields.push(wcomp::TypeField { ty: elem, .. });
    return wcomp::intern_type(l, wcomp::RuntimeType { tag: tag, first: l.fields.len-1, end: l.fields.len, .. });
}

fn add_poll(l: wcomp::ComponentLinker&, ctx: Preview2&, streams: i64) -> wcomp::ComponentError {
    let group = wcomp::linker_instance(l, 0, "wasi:io/poll@0.2.0");
    let clock = wcomp::linker_instance(l, 0, "wasi:clocks/monotonic-clock@0.2.0");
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
    let flush = wcomp::linker_func(l, streams, "[method]output-stream.blocking-flush", out, ctx.write_result, P2_FLUSH);
    if flush.kind != wcomp::ComponentErrorKind.None { return flush; }
    let sub = wcomp::linker_func(l, streams, "[method]output-stream.subscribe", out, ctx.own_poll, P2_OUT_SUBSCRIBE);
    if sub.kind != wcomp::ComponentErrorKind.None { return sub; }

    let env = wcomp::linker_instance(l, 0, "wasi:cli/environment@0.2.0");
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
    let methods = ["get-terminal-stdin", "get-terminal-stdout", "get-terminal-stderr"];
    for i in 5 {
        let is_in = i == 0 || i == 2;
        let group = wcomp::linker_instance(l, 0, interfaces[i]);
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
    let exits = wcomp::linker_instance(l, 0, "wasi:cli/exit@0.2.0");
    let status: i64[1] = [ctx.unit_result];
    let e = wcomp::linker_func(l, exits, "exit", status, 0, P2_EXIT);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    let code: i64[1] = [wcomp::U8];
    return wcomp::linker_func(l, exits, "exit-with-code", code, 0, P2_EXIT_CODE);
}

fn p2_handle(inst: wcomp::ComponentInstance&, result: wcomp::ComponentVal&, id: u32, own: i64, data: u64) -> wcomp::ComponentError {
    let h, err = wcomp::new_host_own(inst.resources, id, id, data);
    if err.kind != wcomp::ComponentErrorKind.None { return err; }
    result.ty = own;
    result.bits = h.table_id as u64;
    return wcomp::ComponentError {};
}

fn p2_emit(stream: u32, bytes: const u8[:]) {
    if stream == P2_STDOUT { write_stdout(bytes); } else { write_stderr(bytes); }
}

fn p2_output(ctx: Preview2&, inst: wcomp::ComponentInstance&, id: u32, args: const wcomp::ComponentVal[:],
    result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let key, found = wcomp::get_payload(inst.resources, ctx.output, args[0].bits as u32, ctx.output);
    if found.kind != wcomp::ComponentErrorKind.None { return found; }
    let entry = ctx.outputs.get(key);
    if entry {
        if id == P2_OUT_SUBSCRIBE { return p2_stdio_pollable(ctx, inst, result, ctx.output, entry.stream as u64); }
        if id == P2_CHECK_WRITE {
            let bit: i64 = 1 << entry.stream;
            let ready = stdio_poll(bit, 0);
            if ready > 0 && (ready & (bit << 3)) != 0 {
                entry.permit = 0;
                result = wcomp::variant_value(inst, ctx.check_result, 1, wcomp::ComponentVal { ty: ctx.stream_error, bits: 1, .. });
                return wcomp::ComponentError {};
            }
            entry.permit = if ready > 0 { 65536 } else { 0 };
            result = wcomp::variant_value(inst, ctx.check_result, 0, wcomp::ComponentVal { ty: wcomp::U64, bits: entry.permit, .. });
            return wcomp::ComponentError {};
        }
        let zeroes = id == P2_ZEROES || id == P2_ZEROES_FLUSH;
        let size: u64 = if zeroes { args[1].bits } else if id == P2_FLUSH { 0 } else { args[1].length as u64 };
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
                p2_emit(entry.stream, chunk[..n]);
                remaining -= n;
            }
        } else if !zeroes && size > 0 { p2_emit(entry.stream, wcomp::byte_contents(inst, args[1])); }
        result.ty = ctx.write_result;
        return wcomp::ComponentError {};
    }
    return wcomp::resource_error("unknown output stream");
}

fn p2_stdio_pollable(ctx: Preview2&, inst: wcomp::ComponentInstance&, result: wcomp::ComponentVal&,
    kind: u32, fd: u64) -> wcomp::ComponentError {
    let h, e = wcomp::new_host_own(inst.resources, ctx.pollable, kind, fd);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    result.ty = ctx.own_poll;
    result.bits = h.table_id as u64;
    return wcomp::ComponentError {};
}

fn p2_read(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, id: u32,
    args: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let key, found = wcomp::get_payload(inst.resources, ctx.input, args[0].bits as u32, ctx.input);
    if found.kind != wcomp::ComponentErrorKind.None { return found; }
    if id == P2_IN_SUBSCRIBE {
        if !s.wasi_inherit_stdin { return p2_handle(inst, result, ctx.pollable, ctx.own_poll, 0); }
        return p2_stdio_pollable(ctx, inst, result, ctx.input, 0);
    }
    let skip = id == P2_SKIP || id == P2_BLOCK_SKIP;
    let blocking = id == P2_BLOCK_READ || id == P2_BLOCK_SKIP;
    let ty = if skip { ctx.check_result } else { ctx.read_result };
    let start = inst.bytes.len;
    let want: i64 = if args[1].bits > 65536 { 65536 } else { args[1].bits as i64 };
    var n: i64 = 0;
    var closed = ctx.closed_inputs.contains(key);
    if !closed && want > 0 {
        if !s.wasi_inherit_stdin {
            let left = s.wasi_stdin.len-s.wasi_stdin_pos;
            n = if left < want { left } else { want };
            if !skip { inst.bytes.append(s.wasi_stdin[s.wasi_stdin_pos..s.wasi_stdin_pos+n]); }
            s.wasi_stdin_pos += n;
        } else {
            inst.bytes.resize(start+want, 0);
            loop {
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
                var error = wcomp::ComponentVal {};
                let e = p2_handle(inst, error, ctx.error_id, ctx.own_error, (0-n) as u64);
                if e.kind != wcomp::ComponentErrorKind.None { return e; }
                let failed = wcomp::variant_value(inst, ctx.stream_error, 0, error);
                result = wcomp::variant_value(inst, ty, 1, failed);
                return wcomp::ComponentError {};
            }
        }
        // Zero bytes means EOF. EAGAIN means the stream is still open.
        if n == 0 { closed = true; let _ = ctx.closed_inputs.insert(key, true); }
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

struct Subscription {
    mask: i64 = 0,
    deadline: u64 = 0,
}

fn p2_poll(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, id: u32, arg: wcomp::ComponentVal,
    result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let count: i64 = if id == P2_POLL { arg.length } else { 1 };
    if count == 0 { return wcomp::canon_error("poll list must not be empty"); }
    var events: Subscription[>..] = [];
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
        } else if (p.kind == ctx.input || p.kind == ctx.output) && p.key <= 2 {
            let bit: i64 = 1 << (p.key as u32);
            mask |= bit;
            events.push(Subscription { mask: bit, .. });
        } else { return wcomp::resource_error("invalid pollable"); }
    }
    var now = wasi_peek_time(s, 1);
    var ready: i64 = 0;
    loop {
        if s.cancelled { return wcomp::component_error(wcomp::ComponentErrorKind.Runtime, "execution cancelled during poll"); }
        let immediate = id == P2_READY || (timer && now >= earliest);
        var timeout: i64 = 0;
        if !immediate && !(s.wasi_virtual_clock && timer) {
            let ms = if timer { (earliest-now-1)/1000000+1 } else { 10 };
            timeout = if ms > 10 { 10 } else { ms as i64 };
        }
        if mask != 0 {
            ready = stdio_poll(mask, timeout);
            if ready == -4 { now = wasi_peek_time(s, 1); continue; }
            if ready < 0 { return wcomp::component_error(wcomp::ComponentErrorKind.Runtime, "stdio polling unavailable on this host"); }
        } else if timeout > 0 { sleep_ms(timeout); }
        if !immediate && ready == 0 && s.wasi_virtual_clock && timer { wasi_advance(s, earliest-now); }
        now = wasi_peek_time(s, 1);
        if ready != 0 || id == P2_READY || (timer && now >= earliest) { break; }
    }
    if id == P2_READY {
        result.ty = wcomp::BOOL;
        result.bits = if ready != 0 || (timer && now >= earliest) { 1 } else { 0 };
    } else if id == P2_POLL {
        result.ty = ctx.indices;
        result.first = inst.children.len;
        for i in count {
            let event = events[i];
            if (event.mask != 0 && (event.mask & ready) != 0) || (event.mask == 0 && event.deadline <= now) {
                inst.children.push(wcomp::ComponentVal { ty: wcomp::U32, bits: i as u64, .. });
                result.length += 1;
            }
        }
    }
    return wcomp::ComponentError {};
}

fn p2_string(inst: wcomp::ComponentInstance&, value: const u8[:]) {
    let start = inst.bytes.len;
    inst.bytes.append(value);
    inst.children.push(wcomp::ComponentVal { ty: wcomp::STRING, bits: start as u64, length: value.len, .. });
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

fn preview2_call(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, event: wcomp::ComponentHostCall,
    args: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    if event.destructor.callback.kind == wcomp::DestructorKind.Payload {
        if event.destructor.payload.kind == ctx.input { let _ = ctx.closed_inputs.remove(event.destructor.payload.key); }
        if event.destructor.payload.kind == ctx.output { let _ = ctx.outputs.remove(event.destructor.payload.key); }
        return wcomp::ComponentError {};
    }
    let id = event.id;
    if id >= P2_RANDOM_BYTES && id <= P2_INSECURE_SEED {
        return p2_random(s, inst, ctx.bytes_ty, ctx.seed_ty, id, args, result);
    }
    if id == P2_STDOUT || id == P2_STDERR {
        ctx.next_output += 1;
        let err = p2_handle(inst, result, ctx.output, ctx.own_output, ctx.next_output);
        if err.kind != wcomp::ComponentErrorKind.None { return err; }
        let _ = ctx.outputs.insert(ctx.next_output, Output { stream: id, .. });
    } else if id == P2_STDIN {
        ctx.next_input += 1;
        return p2_handle(inst, result, ctx.input, ctx.own_input, ctx.next_input);
    } else if id >= P2_READ && id <= P2_IN_SUBSCRIBE { return p2_read(ctx, s, inst, id, args, result); }
    else if id == P2_WRITE_FLUSH || id == P2_ZEROES || id == P2_ZEROES_FLUSH || (id >= P2_CHECK_WRITE && id <= P2_OUT_SUBSCRIBE) {
        return p2_output(ctx, inst, id, args, result);
    } else if id == P2_POLL || id == P2_BLOCK || id == P2_READY {
        return p2_poll(ctx, s, inst, id, args[0], result);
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
