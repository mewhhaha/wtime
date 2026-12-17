namespace wgoose;

import std;
import os;
import binary;
import types.error;
import types.decimal;
import goose_host.pytext;
import types.types;
import decode.module;
import runtime.store;
import runtime.exec;

enum Op {
    Unknown, Write, PrintI64, PrintU64, PrintF64, PrintF32, FormatF64, FormatF32,
    PrintBool, Newline, Abort, Exit, Stdout, Stderr, ArgCount, Arg, Getenv, ResourceDir,
    Clock, Time, FileExists, IsDir, ReadFile, WriteFile, AppendFile, FindAny, FindPair,
    Barrier, System, Ignore, Input, FloatInput,
    ArgsSizes, ArgsGet, EnvSizes, EnvGet, ClockTime, FdWrite, FdRead, FdSeek, FdClose,
}

struct Binding {
    op: Op = Op.Unknown,
    params: i64 = 0,
    results: i64 = 0,
    result: wtype::ValKind = wtype::ValKind.I32,
}

struct Observation {
    op: Op,
    reply: Reply,
    start: i64,
    length: i64,
}

root struct Host {
    recording: bool = false,
    observations: Observation[>..] = [],
    observed: u8[>..] = [],
    replay: i64 = 0,
    output_count: u64 = 0,
    skip_output: u64 = 0,
    bindings: Binding[>..] = [],
    reserve: i64 = -1,
    origin: i64 = 0,
    input: u8[>..] = [],
    token_at: i64 = 0,
    input_at: i64 = 0,
    stderr: u8[>..] = [],
    failure: u8[>..] = [],
    // Stacked by offset so nested reserve calls may reallocate this buffer.
    pending: u8[>..] = [],
}

// On a native trap the interpreter reconstructs the exact Wasm backtrace.
// Suppress writes that have already reached stdout on the first attempt.
fn output(host: Host&, bytes: const u8[:]) {
    if host.skip_output > 0 { host.skip_output -= 1; return; }
    host.output_count += 1;
    write_stdout(bytes);
}

fn operation(module: const u8[:], name: const u8[:]) -> Op {
    if module == "goose" {
        if name == "write" { return Op.Write; }
        if name == "print_i64" { return Op.PrintI64; }
        if name == "print_u64" { return Op.PrintU64; }
        if name == "print_f64" { return Op.PrintF64; }
        if name == "print_f32" { return Op.PrintF32; }
        if name == "format_f64" { return Op.FormatF64; }
        if name == "format_f32" { return Op.FormatF32; }
        if name == "print_bool" { return Op.PrintBool; }
        if name == "newline" { return Op.Newline; }
        if name == "abort" { return Op.Abort; }
        if name == "exit" { return Op.Exit; }
    }
    if module == "env" {
        if name == "gs_os_write_stdout" { return Op.Stdout; }
        if name == "gs_os_write_stderr" { return Op.Stderr; }
        if name == "gs_os_arg_count" { return Op.ArgCount; }
        if name == "gs_os_arg" { return Op.Arg; }
        if name == "gs_os_getenv" { return Op.Getenv; }
        if name == "gs_os_resource_dir" { return Op.ResourceDir; }
        if name == "gs_os_time_ns" { return Op.Time; }
        if name == "gs_os_clock_ns" || name == "bench_clock" { return Op.Clock; }
        if name == "gs_os_file_exists" { return Op.FileExists; }
        if name == "gs_os_is_dir" { return Op.IsDir; }
        if name == "gs_os_read_file" { return Op.ReadFile; }
        if name == "gs_os_write_file" { return Op.WriteFile; }
        if name == "gs_os_append_file" { return Op.AppendFile; }
        if name == "gs_find_any" { return Op.FindAny; }
        if name == "gs_find_pair" { return Op.FindPair; }
        if name == "bench_input" { return Op.Input; }
        if name == "bench_input_f64" { return Op.FloatInput; }
        if name == "bench_barrier" { return Op.Barrier; }
        if name == "system" { return Op.System; }
        if name == "bench_sink" || name == "emscripten_notify_memory_growth" || name == "gs_os_flush_stdout" {
            return Op.Ignore;
        }
    }
    if module == "wasi_snapshot_preview1" {
        if name == "args_sizes_get" { return Op.ArgsSizes; }
        if name == "args_get" { return Op.ArgsGet; }
        if name == "environ_sizes_get" { return Op.EnvSizes; }
        if name == "environ_get" { return Op.EnvGet; }
        if name == "clock_time_get" { return Op.ClockTime; }
        if name == "fd_read" { return Op.FdRead; }
        if name == "fd_write" { return Op.FdWrite; }
        if name == "fd_close" { return Op.FdClose; }
        if name == "fd_seek" { return Op.FdSeek; }
        if name == "proc_exit" { return Op.Exit; }
    }
    return Op.Unknown;
}

fn goose_bind_module_imports(eng: wrt::Engine&, mod_id: i64, s: wrt::Store&, host: Host&) -> wtype::Error {
    let me = eng.modules[mod_id];
    for i in me.imports_start..me.imports_start + me.imports_len {
        let imp = eng.pool.imports[i];
        if imp.kind != wdec::ImportKindTag.Func && imp.kind != wdec::ImportKindTag.ExactFunc { continue; }
        let module = wrt::eng_mod_slice(eng, mod_id, imp.module_span);
        let name = wrt::eng_mod_slice(eng, mod_id, imp.name_span);
        let op = operation(module, name);
        if op == Op.Unknown {
            var msg: u8[>..] = [];
            format(msg, "unsupported direct host import: ", module, ".", name);
            return failure(msg);
        }
        let _, defined = wrt::store_lookup_link(s, module, name);
        if defined { return wtype::err_new(wtype::ErrorKind.Link, "duplicate definition"); }
        let ty = wrt::eng_subtype(eng, mod_id, imp.type_idx);
        var binding = Binding { op: op, params: ty.len1, results: ty.len2, .. };
        if ty.len2 == 1 { binding.result = eng.pool.val_types[ty.start2].kind; }
        let id = host.bindings.len as u32;
        host.bindings.push(binding);
        let addr, err = wrt::store_create_module_host_func(eng, s, mod_id, imp.type_idx, wrt::HOST_GOOSE, id);
        if !wtype::err_is_ok(err) { return err; }
        wrt::store_define_link(s, module, name, wrt::ExternVal { kind: wtype::ExternalKind.Func, addr: addr });
    }
    return wtype::err_ok();
}

fn failure(text: const u8[:]) -> wtype::Error {
    return wtype::err_new(wtype::ErrorKind.Host, text);
}

// Consume the declared arguments before a reentrant call can move the stack.
// 's' is a byte slice, 'v' accepts either an integer or a float.
struct Params {
    words: i64[5] = [0; 5],
    floating: bool = false,
    number: f64 = 0.0,
}

fn signature(op: Op) -> const u8[:] {
    match op {
        Write, Arg, ArgsSizes, ArgsGet, EnvSizes => "ii",
        ClockTime => "i-i",
        FdRead, FdWrite => "iiii",
        FdSeek, FdClose => "i",
        PrintI64, PrintU64, Exit => "i",
        PrintF64, PrintF32 => "f",
        FormatF64, FormatF32 => "if",
        PrintBool, Barrier => "v",
        Abort => "iii",
        Stdout, Stderr, FileExists, IsDir => "s",
        ReadFile, Getenv, FindAny => "si",
        WriteFile, AppendFile => "ss",
        FindPair => "siii",
        _ => "",
    }
}

fn arguments(s: wrt::Store&, binding: Binding, args: Params&) -> wtype::Error {
    let kinds = signature(binding.op);
    let base = s.stack.len - binding.params;
    let wide = binding.params > kinds.len;
    var at = base;
    var dst: i64 = 0;
    for kind in kinds {
        if kind == '-' { at += 1; dst += 1; continue; }
        let count = if kind == 's' && wide { 2 } else { 1 };
        for _ in count {
            if at >= s.stack.len { return failure("host import declared with too few parameters"); }
            let v = s.stack[at];
            at += 1;
            if kind == 'f' || (kind == 'v' && (v.kind == wtype::ValKind.F32 || v.kind == wtype::ValKind.F64)) {
                if v.kind == wtype::ValKind.F32 { args.number = binary::f32_of_bits(v.lo as! u32) as f64; }
                else if v.kind == wtype::ValKind.F64 { args.number = binary::f64_of_bits(v.lo); }
                else { return failure("host import declared with a parameter that is not a float"); }
                args.floating = true;
            } else {
                if v.kind == wtype::ValKind.I32 { args.words[dst] = wtype::val_as_i32(v) as i64; }
                else if v.kind == wtype::ValKind.I64 { args.words[dst] = wtype::val_as_i64(v); }
                else { return failure("host import declared with a parameter that is not an integer"); }
                if kind == 's' && !wide {
                    let bits = args.words[dst] as! u64;
                    args.words[dst] = (bits & 0xffffffff) as i64;
                    dst += 1;
                    args.words[dst] = (bits >> 32) as i64;
                }
            }
            dst += 1;
        }
    }
    s.stack.resize(base, wtype::Value {});
    return wtype::err_ok();
}

enum ResultKind { Nothing, Integer, Float }
struct Reply {
    kind: ResultKind = ResultKind.Nothing,
    append: bool = false,
    control: i64 = 0,
    value: i64 = 0,
    number: f64 = 0.0,
}

fn deliver(s: wrt::Store&, binding: Binding, reply: Reply) -> wtype::Error {
    if binding.results == 0 {
        if reply.kind == ResultKind.Nothing { return wtype::err_ok(); }
        return failure("callback produced results when it shouldn't");
    }
    if binding.results == 1 {
        if reply.kind == ResultKind.Integer {
            if binding.result == wtype::ValKind.I32 { s.stack.push(wtype::val_i32(reply.value as! i32)); return wtype::err_ok(); }
            if binding.result == wtype::ValKind.I64 { s.stack.push(wtype::val_i64(reply.value)); return wtype::err_ok(); }
        } else if reply.kind == ResultKind.Float {
            if binding.result == wtype::ValKind.F32 { s.stack.push(wtype::val_f32_bits(binary::bits_of_f32(reply.number as f32))); return wtype::err_ok(); }
            if binding.result == wtype::ValKind.F64 { s.stack.push(wtype::val_f64_bits(binary::bits_of_f64(reply.number))); return wtype::err_ok(); }
        }
    }
    return failure("host import result does not fit its declared type");
}

fn address(value: i64) -> i64 {
    return if value < 0 { value & 0xffffffff } else { value };
}

fn check_range(s: const wrt::Store&, ptr: i64, len: i64) -> wtype::Error {
    if ptr < 0 || len < 0 { return failure("negative host address"); }
    if s.wasi_memory < 0 { return failure("host memory is unavailable during module initialization"); }
    if !wrt::mem_check_range(s, s.wasi_memory as u32, ptr as u64, len as u64) {
        return failure("host write is outside exported memory");
    }
    return wtype::err_ok();
}

fn read(s: const wrt::Store&, ptr: i64, len: i64, out: u8[>..]&) -> wtype::Error {
    let e = check_range(s, ptr, len);
    if !wtype::err_is_ok(e) { return e; }
    return wrt::mem_read_slice(s, s.wasi_memory as u32, ptr as u64, len as u64, out);
}

fn write(s: wrt::Store&, ptr: i64, data: const u8[:]) -> wtype::Error {
    let e = check_range(s, ptr, data.len);
    if !wtype::err_is_ok(e) { return e; }
    return wrt::mem_write_slice(s, s.wasi_memory as u32, ptr as u64, data);
}

recursive fn append_bytes(eng: wrt::Engine&, s: wrt::Store&, host: Host&, control: i64, start: i64) -> wtype::Error {
    if host.reserve < 0 { return failure("module does not export goose.reserve"); }
    let bad = "goose.reserve is not (address, address) -> address";
    let f = s.funcs[host.reserve];
    let ty = wrt::eng_subtype(eng, f.mod_id, f.type_idx);
    if ty.len1 != 2 || ty.len2 != 1 { return failure(bad); }
    var params: wtype::Value[2] = [wtype::val_i64(control), wtype::val_i64(host.pending.len - start)];
    for i in 2 {
        let kind = eng.pool.val_types[ty.start1 + i].kind;
        if kind == wtype::ValKind.I32 { params[i] = wtype::val_i32(params[i].lo as! i32); }
        else if kind != wtype::ValKind.I64 { return failure(bad); }
    }
    let out = wrt::invoke_func_with_host(eng, s, host.reserve as u32, params) { k, id =>
        goose_dispatch(eng, s, host, id)
    };
    if out.kind == wrt::OutcomeKind.Error { return out.err; }
    if out.kind != wrt::OutcomeKind.Returned || out.results_len != 1 { return failure("goose.reserve did not return"); }
    let dest = s.last_results[out.results_start];
    if dest.kind != wtype::ValKind.I32 && dest.kind != wtype::ValKind.I64 { return failure(bad); }
    s.last_results.resize(out.results_start, wtype::Value {});
    // The guest may have grown memory. Validate the destination after reserve.
    let ptr = if dest.kind == wtype::ValKind.I32 { wtype::val_as_u32(dest) as i64 } else { address(wtype::val_as_i64(dest)) };
    return write(s, ptr, host.pending[start..]);
}

fn normalize_path(path: const u8[:], out: u8[>..]&) {
    var i: i64 = 0;
    while i < path.len && path[i] == '/' { i += 1; }
    if i != 0 { out.push('/'); }
    if i == 2 { out.push('/'); }
    while i < path.len {
        let start = i;
        while i < path.len && path[i] != '/' { i += 1; }
        if start < i && path[start..i] != "." {
            if out.len > 0 && out[out.len - 1] != '/' { out.push('/'); }
            out.append(path[start..i]);
        }
        i += 1;
    }
    if out.len == 0 { out.push('.'); }
}

fn lookup(s: wrt::Store&, host: Host&, op: Op, args: const Params&, reply: Reply&) -> wtype::Error {
    let a = args.words;
    var data: u8[>..] = [];
    if op == Op.Arg {
        if a[0] < 0 || a[0] >= s.host_args_starts.len { return wtype::err_ok(); }
        let start = s.host_args_starts[a[0]];
        data.append(s.host_args_bytes[start..start + s.host_args_lens[a[0]]]);
        reply.append = true;
        reply.control = a[1];
        host.pending.append(data);
        return wtype::err_ok();
    }
    reply.kind = ResultKind.Integer;
    var name: u8[>..] = [];
    let e = read(s, a[0], a[1], name);
    if !wtype::err_is_ok(e) { return e; }
    if op == Op.AppendFile || op == Op.WriteFile {
        let err = read(s, a[2], a[3], data);
        if !wtype::err_is_ok(err) { return err; }
    }
    for b in name {
        if b == 0 {
            if op == Op.Getenv || op == Op.FileExists || op == Op.IsDir { return wtype::err_ok(); }
            return failure("embedded null byte");
        }
    }
    var ok = false;
    if op == Op.Getenv {
        ok = env(name, data);
    } else if op == Op.ReadFile {
        var path: u8[>..] = [];
        normalize_path(name, path);
        ok = read_file(path, data);
    } else if op == Op.FileExists { ok = file_exists(name); }
    else if op == Op.IsDir { ok = is_dir(name); }
    else {
        ok = if op == Op.AppendFile { append_file(name, data) } else { write_file(name, data) };
    }
    if ok {
        reply.value = 1;
        if op == Op.ReadFile || op == Op.Getenv {
            reply.append = true;
            reply.control = a[2];
            host.pending.append(data);
        }
    }
    return wtype::err_ok();
}

fn search(s: const wrt::Store&, op: Op, args: const Params&, reply: Reply&) -> wtype::Error {
    let a = args.words;
    var text: u8[>..] = [];
    var first: u8[>..] = [];
    var second: u8[>..] = [];
    let et = read(s, a[0], a[1], text);
    if !wtype::err_is_ok(et) { return et; }
    let ef = read(s, address(a[2]), 256, first);
    if !wtype::err_is_ok(ef) { return ef; }
    if op == Op.FindPair {
        let es = read(s, address(a[4]), 256, second);
        if !wtype::err_is_ok(es) { return es; }
        if a[3] < 0 { return failure("negative gs_find_pair distance is not supported by this host"); }
    }
    reply.kind = ResultKind.Integer;
    reply.value = -1;
    if a[3] < text.len {
        for i in text.len - a[3] {
            if first[text[i]] != 0 && (op == Op.FindAny || second[text[i + a[3]]] != 0) {
                reply.value = i;
                break;
            }
        }
    }
    return wtype::err_ok();
}

fn handle(s: wrt::Store&, host: Host&, op: Op, args: const Params&, reply: Reply&) -> wtype::Error {
    let a = args.words;
    var buf: u8[>..] = [];
    match op {
        Input, FloatInput => {
            while host.token_at < host.input.len && skip_byte(host.input[host.token_at]) { host.token_at += 1; }
            if host.token_at == host.input.len {
                let eof = failure("generator raised StopIteration");
                wtype::format_error(host.failure, eof);
                return eof;
            }
            let start = host.token_at;
            while host.token_at < host.input.len && !skip_byte(host.input[host.token_at]) { host.token_at += 1; }
            let bits = input_bits(host.input[start..host.token_at], op == Op.FloatInput, host.failure);
            if host.failure.len != 0 { return failure(host.failure); }
            if op == Op.FloatInput {
                reply.kind = ResultKind.Float;
                reply.number = binary::f64_of_bits(bits);
            } else {
                reply.kind = ResultKind.Integer;
                reply.value = bits as! i64;
            }
        },
        PrintI64 => { format(buf, a[0]); output(host,buf); },
        PrintU64 => { format(buf, a[0] as! u64); output(host,buf); },
        PrintBool => {
            let yes = if args.floating { args.number != 0.0 } else { a[0] != 0 };
            output(host,if yes { "true" } else { "false" });
        },
        PrintF64, PrintF32, FormatF64, FormatF32 => {
            let narrow = op == Op.PrintF32 || op == Op.FormatF32;
            let bits = if narrow { binary::bits_of_f32(args.number as f32) as u64 } else { binary::bits_of_f64(args.number) };
            let _ = decimal::render(bits, if narrow { 0 } else { 1 }) { index, byte => buf.push(byte as u8); };
            if op == Op.PrintF64 || op == Op.PrintF32 { output(host,buf); }
            else {
                if buf.len > 32 { return failure("formatted float exceeds host buffer"); }
                let ptr = address(a[0]);
                let e = check_range(s, ptr, 32);
                if !wtype::err_is_ok(e) { return e; }
                reply.kind = ResultKind.Integer;
                reply.value = buf.len;
                return write(s, ptr, buf);
            }
        },
        Write, Stdout, Stderr, Abort => {
            let plain = op == Op.Write || op == Op.Abort;
            let ptr = if plain { address(a[0]) } else { a[0] };
            let size = if plain { address(a[1]) } else { a[1] };
            let e = read(s, ptr, size, buf);
            if !wtype::err_is_ok(e) { return e; }
            if op == Op.Stderr { host.stderr.append(buf); }
            else if op == Op.Abort {
                format(host.failure, "goose runtime error: ", buf, " (line ", a[2], ")");
                return failure(host.failure);
            } else { output(host,buf); }
        },
        Newline => { output(host,"\n"); },
        Exit => { s.wasi_exited = true; s.wasi_exit_code = a[0] as! i32; },
        Barrier => {
            reply.kind = if args.floating { ResultKind.Float } else { ResultKind.Integer };
            reply.number = args.number;
            reply.value = a[0];
        },
        System, Clock, Time, ArgCount, ResourceDir => {
            reply.kind = ResultKind.Integer;
            if op == Op.System { reply.value = -1; }
            else if op == Op.Clock { reply.value = clock_ns() - host.origin + 1000000000; }
            else if op == Op.Time { reply.value = time_ns(); }
            else if op == Op.ArgCount { reply.value = s.host_args_starts.len; }
        },
        Arg, Getenv, ReadFile, WriteFile, AppendFile, FileExists, IsDir => {
            return lookup(s, host, op, args, reply);
        },
        FindAny, FindPair => { return search(s, op, args, reply); },
        ArgsSizes, ArgsGet, EnvSizes, EnvGet, ClockTime, FdRead, FdWrite, FdSeek, FdClose => {
            return standalone_wasi(s, host, op, args, reply);
        },
        Ignore => {},
        Unknown => { return failure("unknown Goose host function"); },
    }
    return wtype::err_ok();
}

// A native trap may require the decoded engine to reconstruct a backtrace.
// Feed it the original external results and never repeat a completed write.
// Return to decoded execution before another effect once the log is full.
fn dispatch_effect(s: wrt::Store&, host: Host&, op: Op, params: const Params&, reply: Reply&) -> wtype::Error {
    let external = op == Op.Clock || op == Op.Time || op == Op.Getenv || op == Op.ReadFile ||
        op == Op.WriteFile || op == Op.AppendFile || op == Op.FileExists || op == Op.IsDir;
    if !external { return handle(s,host,op,params,reply); }
    if !host.recording {
        if host.replay == host.observations.len { return handle(s,host,op,params,reply); }
        let item = host.observations[host.replay];
        if item.op != op { return failure("inconsistent native callback sequence"); }
        host.replay += 1;
        reply = item.reply;
        if item.length > 0 { host.pending.append(host.observed[item.start..item.start+item.length]); }
        return wtype::err_ok();
    }
    if host.observations.len >= 65536 || host.observed.len >= 16777216 {
        return failure("native callback history full");
    }
    let prev = host.pending.len;
    let err = handle(s,host,op,params,reply);
    if wtype::err_is_ok(err) {
        host.observations.push(Observation {op,reply,host.observed.len,host.pending.len-prev});
        if host.pending.len > prev { host.observed.append(host.pending[prev..]); }
    }
    return err;
}

recursive fn goose_dispatch(eng: wrt::Engine&, s: wrt::Store&, host: Host&, id: u32) -> wtype::Error {
    let binding = host.bindings[id];
    var params = Params {};
    var reply = Reply {};
    var err = arguments(s, binding, params);
    let saved = host.pending.len;
    if wtype::err_is_ok(err) { err = dispatch_effect(s, host, binding.op, params, reply); }
    if wtype::err_is_ok(err) && reply.append {
        err = append_bytes(eng, s, host, reply.control, saved);
        host.pending.resize(saved, 0);
    }
    if wtype::err_is_ok(err) { err = deliver(s, binding, reply); }
    if err.kind == wtype::ErrorKind.Host && host.failure.len == 0 {
        host.failure.append(err.msg);
    }
    return err;
}

// The direct Goose host implements the C oracle's WASI subset. Its sizes,
// pointer fields and iovec pairs are always 64-bit, even with i32 parameters.
fn write_word(s: wrt::Store&, ptr: i64, n: i64) -> wtype::Error {
    if n < 0 { return failure("'Q' format requires 0 <= number <= 18446744073709551615"); }
    let err = check_range(s, ptr, 8);
    if !wtype::err_is_ok(err) { return err; }
    return wrt::mem_store_u64(s, s.wasi_memory as u32, ptr as u64, n as u64);
}

fn standalone_wasi(s: wrt::Store&, host: Host&, op: Op, args: const Params&, reply: Reply&) -> wtype::Error {
    let a = args.words;
    reply.kind = ResultKind.Integer;
    if op == Op.EnvGet { return wtype::err_ok(); }
    if op == Op.ArgsSizes || op == Op.EnvSizes || op == Op.ArgsGet {
        let n = if op == Op.ArgsGet { a[1] } else { if op == Op.ArgsSizes { 1 } else { 0 } };
        let e = write_word(s, a[0], n);
        if !wtype::err_is_ok(e) { return e; }
        if op == Op.ArgsGet { return write(s, a[1], "program\x00"); }
        return write_word(s, a[1], if op == Op.ArgsSizes { 8 } else { 0 });
    }
    if op == Op.ClockTime {
        if a[0] != 0 && a[0] != 1 { reply.value = 28; return wtype::err_ok(); }
        let now = if a[0] == 0 { time_ns() } else { clock_ns() - host.origin + 1000000000 };
        return write_word(s, a[2], now);
    }
    let fd = a[0];
    if op == Op.FdClose || op == Op.FdSeek {
        if fd < 0 || fd > 2 { reply.value = 8; }
        else if op == Op.FdSeek { reply.value = 70; }
        return wtype::err_ok();
    }
    let reading = op == Op.FdRead;
    if (reading && fd != 0) || (!reading && fd != 1 && fd != 2) {
        reply.value = 8;
        return wtype::err_ok();
    }
    if a[2] < 0 { return failure("negative host address"); }
    if a[2] > 0x7fffffffffffffff / 16 { return failure("host write is outside exported memory"); }
    // Snapshot the descriptor array before writing to any overlapping slices.
    var pairs: u8[>..] = [];
    let ep = read(s, a[1], a[2] * 16, pairs);
    if !wtype::err_is_ok(ep) { return ep; }
    var total: i64 = 0;
    var buf: u8[>..] = [];
    for i in a[2] {
        let ptr = binary::u64le(pairs, i * 16);
        let len = binary::u64le(pairs, i * 16 + 8);
        if ptr > 0x7fffffffffffffff { return failure("host write is outside exported memory"); }
        if reading {
            let left = host.input.len - host.input_at;
            let size = if len > (left as u64) { left } else { len as i64 };
            let start = host.input_at;
            host.input_at += size;
            let e = write(s, ptr as i64, host.input[start..host.input_at]);
            if !wtype::err_is_ok(e) { return e; }
            total += size;
            if (size as u64) < len { break; }
        } else {
            if len > 0x7fffffffffffffff { return failure("host write is outside exported memory"); }
            buf.clear();
            let e = read(s, ptr as i64, len as i64, buf);
            if !wtype::err_is_ok(e) { return e; }
            if fd == 1 { output(host,buf); } else { host.stderr.append(buf); }
            total += buf.len;
        }
    }
    return write_word(s, a[3], total);
}
