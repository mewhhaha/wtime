namespace wwasi;

import dictionary;
import component.linker;
import component.channels;
import component.resource;
import component.error;
import wasi.context;
import wasi.native;
import wasi.filesystem;
import wasi.fs_types;

// Attach one host endpoint and return either a completion future to a
// writer or a (stream, completion) pair to a reader.
fn connect_stream(inst: wcomp::ComponentInstance&, stream: i64, completion: i64, pair: i64,
    host: u32, input: bool, handle: u32, result: wcomp::ComponentVal&) -> i64, wcomp::ComponentError {
    var index: i64 = -1;
    if input {
        let i, e = wcomp::new_channel(inst, stream);
        if e.kind != wcomp::ComponentErrorKind.None { return -1, e; }
        index = i;
    } else {
        index = wcomp::find_channel(inst, stream, handle, true);
        if index < 0 { return -1, wcomp::canon_error("invalid output stream"); }
    }
    // Reserve completion space before data can fill the shared buffer.
    // Like the Rust host, still accept a stream if it starts under pressure.
    var future: i64 = -1;
    var e = wcomp::ComponentError {};
    if wcomp::channel_capacity(inst) > 0 {
        future, e = wcomp::new_reserved_future(inst, completion);
    } else {
        future, e = wcomp::new_channel(inst, completion);
    }
    if e.kind != wcomp::ComponentErrorKind.None {
        if input {
            wcomp::close_endpoint(inst, index, true);
            wcomp::close_endpoint(inst, index, false);
        }
        return -1, e;
    }
    let value = wcomp::ComponentVal { ty: completion, bits: inst.channels[future].reader as u64, .. };
    inst.channels[future].host = host;
    inst.channels[index].host = host;
    inst.channels[index].host_reads = !input;
    inst.channels[index].completion = future;
    if input {
        result = wcomp::ComponentVal { ty: pair, length: 2, first: inst.children.len, .. };
        inst.children.push(wcomp::ComponentVal { ty: stream, bits: inst.channels[index].reader as u64, .. });
        inst.children.push(value);
    } else { result = value; }
    return index, wcomp::ComponentError {};
}

fn finish_file(ctx: Preview2&, inst: wcomp::ComponentInstance&, index: i64, rc: i64) -> wcomp::ComponentError {
    let ch = inst.channels[index];
    let key = ch.host_key;
    let stream = ctx.fs_streams.get(key);
    if stream {
        if ch.host == FS_LIST { let _ = ctx.directories.remove(stream.fd as! u64); }
        close_file(stream.fd);
    }
    let _ = ctx.fs_streams.remove(key);
    wcomp::close_endpoint(inst, index, ch.host_reads);
    inst.channels[index].host = 0;
    var state = wcomp::ComponentVal {};
    let start = inst.children.len;
    let _ = file_result(inst, state, ctx.fs_unit, rc, wcomp::ComponentVal {});
    let status, e = wcomp::resolve_future(inst, ch.completion, state);
    inst.children.resize(start, wcomp::ComponentVal {});
    wcomp::close_endpoint(inst, ch.completion, false);
    if status == wcomp::CHANNEL_BLOCKED { return wcomp::component_error(wcomp::ComponentErrorKind.LimitExceeded, "async buffer full"); }
    return e;
}

fn drive_file(ctx: Preview2&, inst: wcomp::ComponentInstance&, index: i64, count: i64,
    out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let ch = inst.channels[index];
    let file = ctx.fs_streams.get(ch.host_key);
    if !file { return wcomp::resource_error("missing file stream"); }
    if file.denied != 0 { return finish_file(ctx, inst, index, file.denied); }
    if ch.host_reads {
        let rc = write_file_stream(file, inst.channel_bytes[ch.first..ch.first+ch.length]);
        wcomp::consume_bytes(inst, index, ch.length);
        if rc < 0 || ch.writer == 0 { return finish_file(ctx, inst, index, rc); }
    } else if ch.reader == 0 { return finish_file(ctx, inst, index, 0); }
    else if ch.host == FS_LIST {
        let cursor = ctx.directories.get(file.fd as u64);
        if !cursor { return finish_file(ctx, inst, index, -9); }
        var entry = wcomp::ComponentVal { ty: ctx.fs_next, .. };
        let rc = read_directory(inst, cursor, file.fd, entry);
        if rc < 0 || entry.bits == 0 { return finish_file(ctx, inst, index, rc); }
        out = inst.children[entry.first];
    } else {
        let room = wcomp::channel_capacity(inst);
        let want = if count < room { count } else { room };
        if want <= 0 { return wcomp::ComponentError {}; }
        var bytes: u8[>..] = [];
        bytes.resize(want, 0);
        let n = read_file_stream(file, bytes);
        if n <= 0 { return finish_file(ctx, inst, index, n); }
        let first = wcomp::reserve_bytes(inst, index, n);
        for i in n { inst.channel_bytes[first+i] = bytes[i]; }
    }
    return wcomp::ComponentError {};
}

fn open_stream(ctx: Preview2&, inst: wcomp::ComponentInstance&, id: u32, args: const wcomp::ComponentVal[:],
    result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let key, e = wcomp::get_payload(inst.resources, ctx.descriptor, args[0].bits as u32, ctx.descriptor);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    let access = ctx.descriptors.get(key);
    if !access { return wcomp::resource_error("missing file descriptor"); }
    let input = id == FS_READ || id == FS_LIST;
    let stream = if id == FS_LIST { ctx.fs_entries } else { ctx.cli.stream };
    let pair = if id == FS_LIST { ctx.fs_list } else { ctx.fs_read };
    let handle: u32 = if input { 0 } else { args[1].bits as! u32 };
    let index, linked = connect_stream(inst, stream, ctx.fs_future, pair, id, input, handle, result);
    if linked.kind != wcomp::ComponentErrorKind.None { return linked; }
    let rights: u64 = if input { 1 } else { 2 };
    if (access.flags & rights) == 0 { return finish_file(ctx, inst, index, -1); }
    if access.directory != (id == FS_LIST) { return finish_file(ctx, inst, index, if access.directory { -21 } else { -20 }); }
    let fd = if id == FS_LIST { native_open(".", key as i64, 65536) }
        else { native_ctl(key as i64, if id == FS_APPEND { 5 } else { 1 }, 0) };
    if fd < 0 { return finish_file(ctx, inst, index, fd); }
    let offset: u64 = if id == FS_READ { args[1].bits } else if id == FS_WRITE { args[2].bits } else { 0 };
    // Separate instances may share this context and reuse channel slots.
    ctx.next_input += 1;
    inst.channels[index].host_key = ctx.next_input;
    let _ = ctx.fs_streams.insert(ctx.next_input, FileStream { fd: fd, offset: offset, append: id == FS_APPEND, .. });
    if id == FS_LIST { let _ = ctx.directories.insert(fd as u64, DirectoryCursor {}); }
    if input { return wcomp::ComponentError {}; }
    var empty = wcomp::ComponentVal {};
    return drive_file(ctx, inst, index, 0, empty);
}
