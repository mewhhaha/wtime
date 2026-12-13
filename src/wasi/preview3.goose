namespace wwasi;

import std;
import binary;
import os;
import runtime.store;
import component.linker;
import component.error;
import component.channels;
import wasi.context;
import wasi.fs_types;
import wasi.net_types;
import wasi.preview2;
import wasi.stdio;
import wasi.clock;
import wasi.random;

let P3_RUN = "wasi:cli/run@0.3.0";
let P3_CWD: u32 = 300;
let P3_INPUT: u32 = 301;
let P3_OUTPUT: u32 = 302;
let P3_ERROR: u32 = 303;

fn add_preview3(l: wcomp::ComponentLinker&, ctx: Preview2&) -> wcomp::ComponentError {
    ctx.preview3 = true;
    ctx.unit_result = result_type(l, 0, 0);
    ctx.bytes_ty = unary_type(l, 0x70, wcomp::U8);
    let clocks = add_p3_clocks(l, ctx);
    if clocks.kind != wcomp::ComponentErrorKind.None { return clocks; }
    let random = add_random(l, ctx.bytes_ty, ctx.seed_ty, true);
    if random.kind != wcomp::ComponentErrorKind.None { return random; }
    let exits = add_exit(l, ctx);
    if exits.kind != wcomp::ComponentErrorKind.None { return exits; }
    let env = add_environment(l, ctx);
    if env.kind != wcomp::ComponentErrorKind.None { return env; }
    let unit: i64[0] = [];
    let environment = wcomp::linker_instance(l, 0, "wasi:cli/environment@0.3.0");
    ctx.cli.cwd = unary_type(l, 0x6b, wcomp::STRING);
    let cwd = wcomp::linker_func(l, environment, "get-initial-cwd", unit, ctx.cli.cwd, P3_CWD);
    if cwd.kind != wcomp::ComponentErrorKind.None { return cwd; }
    let types = wcomp::linker_instance(l, 0, "wasi:cli/types@0.3.0");
    let err = named_type(l, types, "error-code", 0x6d, "io illegal-byte-sequence pipe", unit);
    ctx.cli.stream = unary_type(l, 0x66, wcomp::U8);
    ctx.cli.status = result_type(l, 0, err);
    ctx.cli.completion = unary_type(l, 0x65, ctx.cli.status);
    let pair: i64[2] = [ctx.cli.stream, ctx.cli.completion];
    ctx.cli.stdin = net_tuple(l, pair);
    let interfaces = ["wasi:cli/stdin@0.3.0", "wasi:cli/stdout@0.3.0", "wasi:cli/stderr@0.3.0"];
    for i in 3 {
        let group = wcomp::linker_instance(l, 0, interfaces[i]);
        wcomp::bind_member(l, group, "error-code", 3, err);
        let f = wcomp::linker_func(l, group, if i == 0 { "read-via-stream" } else { "write-via-stream" },
            pair[..if i == 0 { 0 } else { 1 }], if i == 0 { ctx.cli.stdin } else { ctx.cli.completion }, P3_INPUT+(i as u32));
        if f.kind != wcomp::ComponentErrorKind.None { return f; }
    }
    return wcomp::ComponentError {};
}

fn finish_stdio(ctx: Preview2&, inst: wcomp::ComponentInstance&, index: i64) -> wcomp::ComponentError {
    let ch = inst.channels[index];
    wcomp::close_endpoint(inst, index, ch.host_reads);
    inst.channels[index].host = 0;
    let status, e = wcomp::resolve_future(inst, ch.completion, wcomp::ComponentVal { ty: ctx.cli.status, .. });
    wcomp::close_endpoint(inst, ch.completion, false);
    if status == wcomp::CHANNEL_BLOCKED { return wcomp::component_error(wcomp::ComponentErrorKind.LimitExceeded, "async buffer full"); }
    return e;
}

fn drive_stdio(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, index: i64, requested: i64) -> wcomp::ComponentError {
    let ch = inst.channels[index];
    if ch.host_reads {
        let bytes = inst.channel_bytes[ch.first..ch.first+ch.length];
        if ch.host == P3_OUTPUT { write_stdout(bytes); } else { write_stderr(bytes); }
        wcomp::consume_bytes(inst, index, ch.length);
        if ch.writer == 0 { return finish_stdio(ctx, inst, index); }
        return wcomp::ComponentError {};
    }
    if ch.reader == 0 { return finish_stdio(ctx, inst, index); }
    let room = wcomp::channel_capacity(inst);
    let want = if room < requested { room } else { requested };
    if want == 0 { return wcomp::ComponentError {}; }
    var n: i64 = 0;
    if s.wasi_inherit_stdin {
        var data: u8[>..] = [];
        data.resize(want, 0);
        loop {
            if epoch_expired(ctx) { return epoch_error(); }
            if s.cancelled { return wcomp::component_error(wcomp::ComponentErrorKind.Runtime, "execution cancelled during read"); }
            n = stdio_read(data);
            if n == -4 { continue; }
            if n != -11 { break; }
            let ready = stdio_poll(1, 10);
            if ready < 0 && ready != -4 { n = ready; break; }
        }
        if n < 0 { return wcomp::component_error(wcomp::ComponentErrorKind.Runtime, "stdin read failed"); }
        let start = wcomp::reserve_bytes(inst, index, n);
        for i in n { inst.channel_bytes[start+i] = data[i]; }
    } else {
        let left = s.wasi_stdin.len-s.wasi_stdin_pos;
        n = if left < want { left } else { want };
        let start = wcomp::reserve_bytes(inst, index, n);
        for i in n { inst.channel_bytes[start+i] = s.wasi_stdin[s.wasi_stdin_pos+i]; }
        s.wasi_stdin_pos += n;
    }
    if n == 0 { return finish_stdio(ctx, inst, index); }
    return wcomp::ComponentError {};
}

fn preview3_call(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, event: wcomp::ComponentHostCall,
    args: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    if event.id == P3_SYSTEM_NOW {
        let ns = wasi_peek_time(s, 0);
        result = wcomp::ComponentVal { ty: ctx.datetime, length: 2, first: inst.children.len, .. };
        inst.children.push(wcomp::ComponentVal { ty: wcomp::S64, bits: ns/1000000000, .. });
        inst.children.push(wcomp::ComponentVal { ty: wcomp::U32, bits: ns%1000000000, .. });
        return wcomp::ComponentError {};
    }
    if event.id == P3_WAIT_FOR || event.id == P3_WAIT_UNTIL {
        return wait_clock(ctx, s, inst, event.id == P3_WAIT_UNTIL, args[0].bits);
    }
    if event.id >= P2_RANDOM_BYTES && event.id <= P2_INSECURE_SEED {
        return p3_random(s, inst, ctx.bytes_ty, ctx.seed_ty, event.id, args, result);
    }
    if event.id < P3_CWD { return preview2_call(ctx, s, inst, event, args, result); }
    if event.id == P3_CWD {
        result.ty = ctx.cli.cwd;
        return wcomp::ComponentError {};
    }
    if event.channel >= 0 { return drive_stdio(ctx, s, inst, event.channel, event.requested); }
    let input = event.id == P3_INPUT;
    var index: i64 = -1;
    if input {
        let i, e = wcomp::new_channel(inst, ctx.cli.stream);
        if e.kind != wcomp::ComponentErrorKind.None { return e; }
        index = i;
    } else {
        index = wcomp::find_channel(inst, ctx.cli.stream, args[0].bits as! u32, true);
        if index < 0 { return wcomp::canon_error("invalid output stream"); }
    }
    let future, e = wcomp::new_channel(inst, ctx.cli.completion);
    if e.kind != wcomp::ComponentErrorKind.None {
        if input {
            wcomp::close_endpoint(inst, index, true);
            wcomp::close_endpoint(inst, index, false);
        }
        return e;
    }
    let value = wcomp::ComponentVal { ty: ctx.cli.completion, bits: inst.channels[future].reader as u64, .. };
    inst.channels[future].host = event.id;
    inst.channels[index].host = event.id;
    inst.channels[index].host_reads = !input;
    inst.channels[index].completion = future;
    if input {
        result = wcomp::ComponentVal { ty: ctx.cli.stdin, length: 2, first: inst.children.len, .. };
        inst.children.push(wcomp::ComponentVal { ty: ctx.cli.stream, bits: inst.channels[index].reader as u64, .. });
        inst.children.push(value);
        return wcomp::ComponentError {};
    }
    result = value;
    return drive_stdio(ctx, s, inst, index, 0);
}

let P3_SYSTEM = "wasi:clocks/system-clock@0.3.0";
let P3_MONOTONIC = "wasi:clocks/monotonic-clock@0.3.0";
let P3_WAIT_FOR: u32 = 304;
let P3_WAIT_UNTIL: u32 = 305;
let P3_SYSTEM_NOW: u32 = 306;

fn add_p3_clocks(l: wcomp::ComponentLinker&, ctx: Preview2&) -> wcomp::ComponentError {
    let types = wcomp::linker_instance(l, 0, "wasi:clocks/types@0.3.0");
    let mono = wcomp::linker_instance(l, 0, P3_MONOTONIC);
    let system = wcomp::linker_instance(l, 0, P3_SYSTEM);
    let fields: i64[2] = [wcomp::S64, wcomp::U32];
    ctx.datetime = named_type(l, system, "instant", 0x72, "seconds nanoseconds", fields);
    wcomp::bind_member(l, mono, "mark", 3, wcomp::U64);
    wcomp::bind_member(l, types, "duration", 3, wcomp::U64);
    let unit: i64[0] = [];
    for group in [mono, system] {
        wcomp::bind_member(l, group, "duration", 3, wcomp::U64);
        let now = wcomp::linker_func(l, group, "now", unit, if group == mono { wcomp::U64 } else { ctx.datetime },
            if group == mono { P2_NOW } else { P3_SYSTEM_NOW });
        if now.kind != wcomp::ComponentErrorKind.None { return now; }
        let res = wcomp::linker_func(l, group, "get-resolution", unit, wcomp::U64, P2_MONO_RES);
        if res.kind != wcomp::ComponentErrorKind.None { return res; }
    }
    let duration: i64[1] = [wcomp::U64];
    let wait = wcomp::linker_func(l, mono, "wait-for", duration, 0, P3_WAIT_FOR, true);
    if wait.kind != wcomp::ComponentErrorKind.None { return wait; }
    return wcomp::linker_func(l, mono, "wait-until", duration, 0, P3_WAIT_UNTIL, true);
}

fn wait_clock(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, until: bool, value: u64) -> wcomp::ComponentError {
    let base: u64 = if until { wasi_peek_time(s, 1) } else { 0 };
    if value <= base { return wcomp::ComponentError {}; }
    let delay = value-base;
    if s.wasi_virtual_clock { wasi_advance(s, delay); return wcomp::ComponentError {}; }
    let start = clock_ns();
    let deadline = if delay > ((9223372036854775807-start) as u64) { start+3600000000000 } else { start+(delay as i64) };
    if inst.cooperative && inst.call_depth == 1 {
        inst.wake_ns = if s.epoch_deadline >= 0 && s.epoch_deadline < deadline { s.epoch_deadline } else { deadline };
        return wcomp::ComponentError {};
    }
    loop {
        if epoch_expired(ctx) { return epoch_error(); }
        if s.cancelled { return wcomp::component_error(wcomp::ComponentErrorKind.Runtime, "execution cancelled"); }
        let left = deadline-clock_ns();
        if left <= 0 { break; }
        sleep_ms(if left > 10000000 { 10 } else { (left-1)/1000000+1 });
    }
    return wcomp::ComponentError {};
}

// In Preview 3 deterministic seeds affect only insecure interfaces. Derive
// their stream once from the same pair returned by get-insecure-seed.
fn p3_insecure_word(s: wrt::Store&) -> u64 {
    s.wasi_p3_insecure += 0x9e3779b97f4a7c15;
    return splitmix64(s.wasi_p3_insecure);
}

fn p3_random(s: wrt::Store&, inst: wcomp::ComponentInstance&, bytes: i64, pair: i64,
    id: u32, args: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let weak = id >= P2_INSECURE_BYTES;
    if weak && !s.wasi_p3_seeded {
        var seed: u8[16] = [0; 16];
        if !wasi_random_fill(s, seed) { return random_error(); }
        for i in 2 {
            let v, _ = binary::read_u64le(seed, i*8);
            s.wasi_p3_seed_pair[i] = v;
        }
        s.wasi_p3_insecure = s.wasi_p3_seed_pair[0] ^ s.wasi_p3_seed_pair[1];
        s.wasi_p3_seeded = true;
    }
    if id == P2_INSECURE_SEED {
        result = wcomp::ComponentVal { ty: pair, length: 2, first: inst.children.len, .. };
        for v in s.wasi_p3_seed_pair { inst.children.push(wcomp::ComponentVal { ty: wcomp::U64, bits: v, .. }); }
    } else if id == P2_RANDOM_WORD || id == P2_INSECURE_WORD {
        result.ty = wcomp::U64;
        if weak { result.bits = p3_insecure_word(s); }
        else {
            var raw: u8[8] = [0; 8];
            if !random_bytes(raw) { return random_error(); }
            let v, _ = binary::read_u64le(raw, 0);
            result.bits = v;
        }
    } else {
        let start = inst.bytes.len;
        let n = (if args[0].bits < MAX_RANDOM_BYTES { args[0].bits } else { MAX_RANDOM_BYTES }) as i64;
        inst.bytes.resize(start+n, 0);
        if weak {
            var word: u64 = 0;
            for i in n {
                if (i & 7) == 0 { word = p3_insecure_word(s); }
                inst.bytes[start+i] = word as! u8;
                word >>= 8;
            }
        } else if n > 0 && !random_bytes(inst.bytes[start..]) {
            inst.bytes.resize(start, 0);
            return random_error();
        }
        result = wcomp::ComponentVal { ty: bytes, bits: start as u64, length: n, .. };
    }
    return wcomp::ComponentError {};
}
