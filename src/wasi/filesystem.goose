namespace wwasi;

import std;
import binary;
import dictionary;
import decode.reader;
import component.linker;
import component.resource;
import component.indirect;
import component.error;
import wasi.native;
import wasi.context;
import wasi.fs_types;

fn mount_dir(ctx: Preview2&, spec: const u8[:], readonly: bool, msg: u8[>..]&) -> bool {
    var end = spec.len;
    var start: i64 = 0;
    for i in spec.len {
        if spec[i] == ':' && i+1 < spec.len && spec[i+1] == ':' { end = i; start = i+2; break; }
    }
    if end == 0 || start == spec.len || !wdec::is_valid_utf8(spec[start..]) {
        format(msg, "invalid directory mount ", spec);
        return false;
    }
    let fd = native_preopen(spec[..end]);
    if fd < 0 { format(msg, "failed to preopen ", spec[..end], " as ", spec[start..]); return false; }
    let offset = ctx.mount_names.len;
    ctx.mount_names.append(spec[start..]);
    ctx.mounts.push(Mount { fd: fd, flags: if readonly { 1 } else { 33 }, start: offset, end: ctx.mount_names.len });
    return true;
}

fn close_file(fd: i64) {
    if fd >= 0 { let _ = native_ctl(fd, 0, 0); }
}

fn release_file(ctx: Preview2&, kind: u32, key: u64) {
    if kind == ctx.input {
        let input = ctx.file_inputs.get(key);
        if input { close_file(input.fd); }
        let _ = ctx.file_inputs.remove(key);
    } else if kind == ctx.output {
        let output = ctx.outputs.get(key);
        if output { close_file(output.file.fd); }
    } else if kind == ctx.descriptor {
        if ctx.descriptors.remove(key) { close_file(key as i64); }
    } else if kind == ctx.dir_stream {
        if ctx.directories.remove(key) { close_file(key as i64); }
    }
}

// Clean up also on proc_exit, instantiation errors and guest traps.
fn close_files(ctx: Preview2&) {
    ctx.descriptors.each() { fd, rights => let _ = rights; close_file(fd as i64); };
    ctx.directories.each() { fd, stream => let _ = stream; close_file(fd as i64); };
    ctx.file_inputs.each() { key, input => let _ = key; close_file(input.fd); };
    ctx.outputs.each() { key, output => let _ = key; close_file(output.file.fd); };
    for mount in ctx.mounts { close_file(mount.fd); }
    ctx.mounts.clear();
    ctx.mount_names.clear();
    ctx.descriptors.clear();
    ctx.directories.clear();
    ctx.file_inputs.clear();
    ctx.outputs.clear();
}

fn file_error(code: i64) -> u64 {
    // Linux errno corresponding to each case of wasi:filesystem/error-code.
    let codes: i64[37] = [13,11,114,9,16,35,122,17,27,84,115,4,22,5,21,40,31,90,36,19,2,37,12,28,20,39,131,95,25,6,75,1,32,30,29,26,18];
    for i in codes.len { if code == -codes[i] { return i as u64; } }
    return if code == -38 { 27 } else { 13 };
}

fn file_kind(mode: u64) -> u64 {
    let kinds: u64[16] = [0,4,2,0,3,0,1,0,6,0,5,0,7,0,0,0];
    return kinds[mode & 15];
}

fn field_type(inst: const wcomp::ComponentInstance&, ty: i64, pos: i64) -> i64 {
    return inst.bindings.fields[inst.bindings.types[ty-128].first+pos].ty;
}

fn file_result(inst: wcomp::ComponentInstance&, result: wcomp::ComponentVal&, ty: i64,
    rc: i64, value: wcomp::ComponentVal) -> wcomp::ComponentError {
    if rc < 0 {
        let err = wcomp::ComponentVal { ty: field_type(inst, ty, 1), bits: file_error(rc), .. };
        result = wcomp::variant_value(inst, ty, 1, err);
    } else if value.ty == 0 { result.ty = ty; }
    else { result = wcomp::variant_value(inst, ty, 0, value); }
    return wcomp::ComponentError {};
}

fn file_handle(ctx: Preview2&, inst: wcomp::ComponentInstance&, fd: i64, flags: u64, out: wcomp::ComponentVal&, ty: i64) -> wcomp::ComponentError {
    let e = p2_handle(inst, out, ctx.descriptor, ty, fd as u64);
    if e.kind != wcomp::ComponentErrorKind.None { close_file(fd); return e; }
    let _ = ctx.descriptors.insert(fd as u64, flags);
    return e;
}

fn rollback_directories(ctx: Preview2&, inst: wcomp::ComponentInstance&, start: i64, count: i64, bytes: i64) {
    for i in count {
        let handle = inst.children[inst.children[start+i].first];
        let pending, err = wcomp::drop_handle(inst.resources, ctx.descriptor, handle.bits as u32);
        if err.kind == wcomp::ComponentErrorKind.None { release_file(ctx, ctx.descriptor, pending.payload.key); }
    }
    inst.children.resize(start, wcomp::ComponentVal {});
    inst.bytes.resize(bytes, 0);
}

fn directories(ctx: Preview2&, inst: wcomp::ComponentInstance&, result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let bytes = inst.bytes.len;
    result.ty = ctx.fs_results[0];
    result.first = inst.children.len;
    result.length = ctx.mounts.len;
    inst.children.resize(result.first+result.length, wcomp::ComponentVal {});
    let pair = wcomp::list_element(inst.bindings, result.ty);
    let own = field_type(inst, pair, 0);
    for m, i in ctx.mounts {
        let fd = native_ctl(m.fd, 1, 0);
        if fd < 0 {
            rollback_directories(ctx, inst, result.first, i, bytes);
            return wcomp::resource_error("failed to duplicate preopen");
        }
        var handle = wcomp::ComponentVal {};
        let e = file_handle(ctx, inst, fd, m.flags, handle, own);
        if e.kind != wcomp::ComponentErrorKind.None {
            rollback_directories(ctx, inst, result.first, i, bytes);
            return e;
        }
        inst.children[result.first+i] = wcomp::ComponentVal { ty: pair, length: 2, first: inst.children.len, .. };
        inst.children.push(handle);
        p2_string(inst, ctx.mount_names[m.start..m.end]);
    }
    return wcomp::ComponentError {};
}

fn read_directory(inst: wcomp::ComponentInstance&, cursor: DirectoryCursor&, fd: i64, out: wcomp::ComponentVal&) -> i64 {
    loop {
        if cursor.pos == cursor.end {
            let n = native_read(cursor.data, fd, 0, 1);
            if n == -4 { continue; }
            if n <= 0 { return n; }
            cursor.pos = 0;
            cursor.end = n;
        }
        let pos = cursor.pos;
        if cursor.end-pos < 20 { return -5; }
        let size, _ = binary::read_u16le(cursor.data, pos+16);
        if size < 20 || (size as i64) > cursor.end-pos { return -5; }
        cursor.pos += size as i64;
        var end = pos+19;
        while end < cursor.pos && cursor.data[end] != 0 { end += 1; }
        let name = cursor.data[pos+19..end];
        if name == "." || name == ".." { continue; }
        if !wdec::is_valid_utf8(name) { return -84; }
        let ty = field_type(inst, out.ty, 0);
        let entry = wcomp::ComponentVal { ty: ty, length: 2, first: inst.children.len, .. };
        let kind = field_type(inst, ty, 0);
        inst.children.push(wcomp::ComponentVal { ty: kind, bits: file_kind(cursor.data[pos+18] as u64), .. });
        p2_string(inst, name);
        out = wcomp::variant_value(inst, out.ty, 1, entry);
        return 0;
    }
}

fn file_stat(inst: wcomp::ComponentInstance&, fd: i64, id: u32, out: wcomp::ComponentVal&) -> i64 {
    var buf: u8[144] = [0; 144];
    let rc = native_read(buf, fd, 0, 3);
    if rc < 0 { return rc; }
    var stat: u64[18] = [0; 18];
    for i in 18 {
        let n, _ = binary::read_u64le(buf, 8*i);
        stat[i] = n;
    }
    let kind = file_kind(stat[3] >> 12);
    if id == FS_TYPE { out.bits = kind; return 0; }
    out.first = inst.children.len;
    if id == FS_HASH || id == FS_HASH_AT {
        out.length = 2;
        for i in [1, 0] { inst.children.push(wcomp::ComponentVal { ty: wcomp::U64, bits: stat[i], .. }); }
        return 0;
    }
    out.length = 6;
    let kind_ty = field_type(inst, out.ty, 0);
    inst.children.push(wcomp::ComponentVal { ty: kind_ty, bits: kind, .. });
    for i in [2, 6] { inst.children.push(wcomp::ComponentVal { ty: wcomp::U64, bits: stat[i], .. }); }
    inst.children.resize(out.first+6, wcomp::ComponentVal {});
    let option = field_type(inst, out.ty, 3);
    let ty = field_type(inst, option, 0);
    for i in 3 {
        let date = wcomp::ComponentVal { ty: ty, length: 2, first: inst.children.len, .. };
        inst.children.push(wcomp::ComponentVal { ty: wcomp::U64, bits: stat[9+i*2], .. });
        inst.children.push(wcomp::ComponentVal { ty: wcomp::U32, bits: stat[10+i*2], .. });
        let value = wcomp::variant_value(inst, option, 1, date);
        inst.children[out.first+3+i] = value;
    }
    return 0;
}

fn file_times(inst: const wcomp::ComponentInstance&, fd: i64, args: const wcomp::ComponentVal[:]) -> i64 {
    var buf: u8[>..] = [];
    for i in 1..3 {
        let stamp = args[i];
        if stamp.bits == 2 {
            let date = inst.children[stamp.first];
            let secs = inst.children[date.first].bits;
            let nanos = inst.children[date.first+1].bits;
            if secs > 0x7fffffffffffffff || nanos >= 1000000000 { return -22; }
            binary::write_u64le(buf, secs);
            binary::write_u64le(buf, nanos);
        } else {
            binary::write_u64le(buf, 0);
            binary::write_u64le(buf, if stamp.bits == 0 { 1073741822 } else { 1073741823 });
        }
    }
    return native_write(buf, fd, 0, 2);
}

fn open_file(fd: i64, rights: u64, path: const u8[:], follow: bool, open: u64, flags: u64) -> i64 {
    if (rights & 1) == 0 { return -13; }
    if ((flags & 34) != 0 || (open & 9) != 0) && (rights & 32) == 0 { return -13; }
    var mode: i64 = 0x800;
    if !follow { mode |= 0x20000; }
    if (flags & 2) != 0 { mode |= if (flags & 1) != 0 { 2 } else { 1 }; }
    if (flags & 20) != 0 { mode |= 0x101000; }
    if (flags & 8) != 0 { mode |= 4096; }
    if (open & 1) != 0 { mode |= 64; }
    if (open & 2) != 0 { mode |= 65536; }
    if (open & 4) != 0 { mode |= 128; }
    if (open & 8) != 0 { mode |= 512; }
    return native_open(path, fd, mode);
}

fn file_call(ctx: Preview2&, inst: wcomp::ComponentInstance&, id: u32,
    args: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    if id == FS_DIRS { return directories(ctx, inst, result); }
    let ty = ctx.fs_results[id-FS_DIRS];
    var value = wcomp::ComponentVal { ty: field_type(inst, ty, 0), .. };
    let kind = if id == FS_NEXT { ctx.dir_stream } else { ctx.descriptor };
    let key, e = wcomp::get_payload(inst.resources, kind, args[0].bits as u32, kind);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    let fd = key as i64;
    var rc: i64 = -9;
    if id == FS_NEXT {
        let cursor = ctx.directories.get(key);
        if cursor { rc = read_directory(inst, cursor, fd, value); }
        return file_result(inst, result, ty, rc, value);
    }
    let found = ctx.descriptors.get(key);
    var rights: u64 = 0;
    if found { rights = found; } else { return file_result(inst, result, ty, rc, value); }
    if id == FS_FLAGS { value.bits = rights; rc = 0; }
    else if id == FS_OPEN {
        let flags = args[4].bits;
        rc = open_file(fd, rights, wcomp::byte_contents(inst, args[2]), args[1].bits != 0, args[3].bits, flags);
        if rc >= 0 {
            let made = file_handle(ctx, inst, rc, flags, value, value.ty);
            if made.kind != wcomp::ComponentErrorKind.None { return made; }
        }
    } else if id == FS_READ || id == FS_WRITE || id == FS_APPEND {
        let input = id == FS_READ;
        let need: u64 = if input { 1 } else { 2 };
        if (rights & need) == 0 { return file_result(inst, result, ty, -13, value); }
        rc = native_ctl(fd, if id == FS_APPEND { 5 } else { 1 }, 0);
        if rc >= 0 {
            let stream = FileStream { fd: rc, offset: if id == FS_APPEND { 0 } else { args[1].bits }, append: id == FS_APPEND };
            if input { ctx.next_input += 1; } else { ctx.next_output += 1; }
            let serial = if input { ctx.next_input } else { ctx.next_output };
            let made = p2_handle(inst, value, if input { ctx.input } else { ctx.output }, value.ty, serial);
            if made.kind != wcomp::ComponentErrorKind.None { close_file(rc); return made; }
            if input { let _ = ctx.file_inputs.insert(serial, stream); }
            else { let _ = ctx.outputs.insert(serial, Output { file: stream, stream: 0, .. }); }
        }
    } else if id == FS_STAT || id == FS_HASH || id == FS_TYPE {
        rc = file_stat(inst, fd, id, value);
    } else if id == FS_STAT_AT || id == FS_HASH_AT || id == FS_READLINK {
        let index: i64 = if id == FS_READLINK { 1 } else { 2 };
        let follow = id != FS_READLINK && args[1].bits != 0;
        if (rights & 1) == 0 { return file_result(inst, result, ty, -13, value); }
        let tmp = native_open(wcomp::byte_contents(inst, args[index]), fd, if follow { 0x200000 } else { 0x220000 });
        rc = tmp;
        if tmp >= 0 {
            if id == FS_READLINK {
                let start = inst.bytes.len;
                inst.bytes.resize(start+4096, 0);
                rc = native_read(inst.bytes[start..], tmp, 0, 2);
                if rc >= 0 {
                    inst.bytes.resize(start+rc, 0);
                    if !wdec::is_valid_utf8(inst.bytes[start..]) { rc = -84; }
                    value.bits = start as u64;
                    value.length = rc;
                }
            } else { rc = file_stat(inst, tmp, id, value); }
            close_file(tmp);
        }
    } else if id == FS_SYNC || id == FS_SYNC_DATA { rc = native_ctl(fd, if id == FS_SYNC { 3 } else { 4 }, 0); }
    else if id == FS_SIZE || id == FS_TIMES {
        if (rights & 2) == 0 { rc = -13; }
        else if id == FS_SIZE { rc = native_ctl(fd, 2, args[1].bits as! i64); }
        else { rc = file_times(inst, fd, args); }
    } else if id == FS_LIST {
        if (rights & 1) == 0 { return file_result(inst, result, ty, -13, value); }
        rc = native_open(".", fd, 65536);
        if rc >= 0 {
            let made = p2_handle(inst, value, ctx.dir_stream, value.ty, rc as u64);
            if made.kind != wcomp::ComponentErrorKind.None { close_file(rc); return made; }
            let _ = ctx.directories.insert(rc as u64, DirectoryCursor {});
        }
    } else if (rights & 32) == 0 { rc = -13; }
    else if id == FS_RENAME {
        let other, err = wcomp::get_payload(inst.resources, kind, args[2].bits as u32, kind);
        if err.kind != wcomp::ComponentErrorKind.None { return err; }
        let target = ctx.descriptors.get(other);
        if target {
            if (target & 32) == 0 { rc = -13; }
            else { rc = native_mutate(wcomp::byte_contents(inst, args[1]), wcomp::byte_contents(inst, args[3]), fd, other as i64, 3); }
        }
    } else if id == FS_MKDIR || id == FS_RMDIR || id == FS_UNLINK {
        rc = native_mutate(wcomp::byte_contents(inst, args[1]), "", fd, -1, if id == FS_MKDIR { 0 } else if id == FS_RMDIR { 1 } else { 2 });
    }
    return file_result(inst, result, ty, rc, value);
}

fn read_file_stream(stream: FileStream&, buf: u8[:]) -> i64 {
    var pos: i64 = 0;
    while pos < buf.len {
        let n = native_read(buf[pos..], stream.fd, stream.offset as! i64, 0);
        if n == -4 { continue; }
        if n <= 0 { return if pos > 0 { pos } else { n }; }
        pos += n;
        stream.offset += n as u64;
    }
    return pos;
}

fn write_file_stream(stream: FileStream&, buf: const u8[:]) -> i64 {
    var pos: i64 = 0;
    while pos < buf.len {
        let n = native_write(buf[pos..], stream.fd, stream.offset as! i64, if stream.append { 1 } else { 0 });
        if n == -4 { continue; }
        if n <= 0 { return if n == 0 { -5 } else { n }; }
        pos += n;
        stream.offset += n as u64;
    }
    return 0;
}
