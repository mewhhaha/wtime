namespace wwasi;

import std;
import os;
import runtime.store;
import component.linker;
import component.channels;
import component.error;
import wasi.context;
import wasi.stdio;
import wasi.preview2;

let P3_INPUT: u32 = 301;
let P3_OUTPUT: u32 = 302;
let P3_ERROR: u32 = 303;

fn finish_stdio(ctx: Preview2&, inst: wcomp::ComponentInstance&, index: i64) -> wcomp::ComponentError {
    let ch = inst.channels[index];
    wcomp::close_endpoint(inst, index, ch.host_reads);
    inst.channels[index].host = 0;
    let status, e = wcomp::resolve_future(inst, ch.completion, wcomp::ComponentVal { ty: ctx.cli.status, .. });
    wcomp::close_endpoint(inst, ch.completion, false);
    if status == wcomp::CHANNEL_BLOCKED { return wcomp::component_error(wcomp::ComponentErrorKind.LimitExceeded, "async buffer full"); }
    return e;
}

fn drive_stdio(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, index: i64, requested: i64,
    blocking: bool = true) -> wcomp::ComponentError {
    let ch = inst.channels[index];
    if ch.host_reads {
        let bytes = inst.channel_bytes[ch.first..ch.first+ch.length];
        command_output(ctx,ch.host == P3_OUTPUT,bytes);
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
            if !blocking { return wcomp::ComponentError {}; }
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
