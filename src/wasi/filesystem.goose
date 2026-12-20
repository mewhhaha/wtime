namespace wwasi;

import std;
import binary;
import dictionary;
import decode.reader;
import component.linker;
import component.resource;
import component.indirect;
import component.error;
import runtime.store;
import wasi.clock;
import wasi.cli_error;
import wasi.native;
import wasi.directory;
import wasi.context;
import wasi.fs_types;

fn parse_mount(spec: const u8[:], msg: u8[>..]&) -> i64, i64, bool {
    var end = spec.len;
    var start: i64 = 0;
    for i in spec.len {
        if spec[i] == ':' && i+1 < spec.len && spec[i+1] == ':' { end = i; start = i+2; break; }
    }
    if end == 0 || start == spec.len || !wdec::is_valid_utf8(spec[start..]) {
        var display: u8[>..] = [];
        wdec::append_lossy_utf8(spec,display);
        if end == 0 { format(msg, "empty host path in mount \x60", display, "\x60"); }
        else if start == spec.len { format(msg, "empty guest path in mount \x60", display, "\x60"); }
        else if start != 0 { format(msg, "guest mount path in \x60", display, "\x60 must be valid UTF-8"); }
        else { format(msg, "non-UTF-8 mount path \x60", display, "\x60 requires explicit \x60HOST::GUEST\x60 with UTF-8 guest path"); }
        return 0,0,false;
    }
    return end,start,true;
}

fn mount_dir(ctx: Preview2&, spec: const u8[:], readonly: bool, msg: u8[>..]&) -> bool {
    let end,start,ok = parse_mount(spec,msg);
    return ok && mount_at(ctx,spec[..end],spec[start..],readonly,msg);
}

fn mount_at(ctx: Preview2&, host: const u8[:], guest: const u8[:], readonly: bool, msg: u8[>..]&) -> bool {
    let fd = native_preopen(host);
    if fd < 0 {
        msg.append("failed to preopen \x60");
        wdec::append_lossy_utf8(host,msg);
        format(msg, "\x60 as \x60", guest, "\x60: ");
        cli_os_error(msg,fd);
        return false;
    }
    let offset = ctx.mount_names.len;
    ctx.mount_names.append(guest);
    ctx.mounts.push(Mount { fd: fd, flags: if readonly { 1 } else { 33 }, start: offset, end: ctx.mount_names.len });
    return true;
}

fn close_file(fd: i64) {
    if fd >= 0 { let _ = native_ctl(fd, 0, 0); }
}

fn release_file(ctx: Preview2&, kind: u32, key: u64) {
    if kind == ctx.input {
        let slot = slot_remove(ctx.slot_map, ctx.slot_free, SLOT_TAG_FILE_IN, key);
        if slot >= 0 {
            ctx.file_inputs.count -= 1;
            close_file(ctx.file_inputs.items[slot].fd);
        }
    } else if kind == ctx.output {
        let slot = slot_get(ctx.slot_map, SLOT_TAG_OUTPUT, key);
        if slot >= 0 { close_file(ctx.outputs.items[slot].file.fd); }
    } else if kind == ctx.descriptor {
        if slot_remove(ctx.slot_map, ctx.slot_free, SLOT_TAG_DESC, key) >= 0 {
            ctx.descriptors.count -= 1;
            close_file(key as i64);
        }
    } else if kind == ctx.dir_stream {
        if slot_remove(ctx.slot_map, ctx.slot_free, SLOT_TAG_DIR, key) >= 0 {
            ctx.directories.count -= 1;
            close_file(key as i64);
        }
    }
}

// Clean up also on proc_exit, instantiation errors and guest traps.
fn close_files(ctx: Preview2&) {
    var keys: u64[>..] = [];
    slot_collect_keys(ctx.slot_map, SLOT_TAG_FS_STREAM, keys);
    for k in keys {
        let slot = slot_get(ctx.slot_map, SLOT_TAG_FS_STREAM, k);
        if slot >= 0 {
            let stream = ctx.fs_streams.items[slot];
            // A directory cursor shares the stream descriptor.
            if slot_get(ctx.slot_map, SLOT_TAG_DIR, stream.fd as u64) < 0 { close_file(stream.fd); }
        }
    }
    slot_clear_tag(ctx.slot_map, ctx.slot_free, SLOT_TAG_FS_STREAM); ctx.fs_streams.items.clear(); ctx.fs_streams.count = 0;
    keys.clear();
    slot_collect_keys(ctx.slot_map, SLOT_TAG_DESC, keys);
    for fd in keys { close_file(fd as i64); }
    keys.clear();
    slot_collect_keys(ctx.slot_map, SLOT_TAG_DIR, keys);
    for fd in keys { close_file(fd as i64); }
    keys.clear();
    slot_collect_keys(ctx.slot_map, SLOT_TAG_FILE_IN, keys);
    for k in keys {
        let slot = slot_get(ctx.slot_map, SLOT_TAG_FILE_IN, k);
        if slot >= 0 { close_file(ctx.file_inputs.items[slot].fd); }
    }
    keys.clear();
    slot_collect_keys(ctx.slot_map, SLOT_TAG_OUTPUT, keys);
    for k in keys {
        let slot = slot_get(ctx.slot_map, SLOT_TAG_OUTPUT, k);
        if slot >= 0 { close_file(ctx.outputs.items[slot].file.fd); }
    }
    for mount in ctx.mounts { close_file(mount.fd); }
    ctx.mounts.clear();
    ctx.mount_names.clear();
    slot_clear_tag(ctx.slot_map, ctx.slot_free, SLOT_TAG_DESC); ctx.descriptors.items.clear(); ctx.descriptors.count = 0;
    slot_clear_tag(ctx.slot_map, ctx.slot_free, SLOT_TAG_DIR); ctx.directories.items.clear(); ctx.directories.count = 0;
    slot_clear_tag(ctx.slot_map, ctx.slot_free, SLOT_TAG_FILE_IN); ctx.file_inputs.items.clear(); ctx.file_inputs.count = 0;
    slot_clear_tag(ctx.slot_map, ctx.slot_free, SLOT_TAG_OUTPUT); ctx.outputs.items.clear(); ctx.outputs.count = 0;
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
        let error_ty = field_type(inst, ty, 1);
        var code = file_error(rc);
        if inst.bindings.types[error_ty-128].tag == 0x71 {
            // Preview 3 removes would-block. I/O on files completes synchronously.
            if code == 1 { code = 12; } else if code > 1 { code -= 1; }
        }
        let err = wcomp::ComponentVal { ty: error_ty, bits: code, .. };
        result = wcomp::variant_value(inst, ty, 1, err);
    } else if value.ty == 0 { result.ty = ty; }
    else { result = wcomp::variant_value(inst, ty, 0, value); }
    return wcomp::ComponentError {};
}

fn file_handle(ctx: Preview2&, inst: wcomp::ComponentInstance&, fd: i64, access: FileAccess, out: wcomp::ComponentVal&, ty: i64) -> wcomp::ComponentError {
    let e = p2_handle(inst, out, ctx.descriptor, ty, fd as u64);
    if e.kind != wcomp::ComponentErrorKind.None { close_file(fd); return e; }
    let dslot, dnew = slot_put(ctx.slot_map, ctx.slot_free, SLOT_TAG_DESC, fd as u64, ctx.descriptors.items.len);
    if dnew { ctx.descriptors.items.push(access); } else { ctx.descriptors.items[dslot] = access; }
    ctx.descriptors.count += 1;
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
        let access = FileAccess { flags: m.flags, directory: true, writable_mount: (m.flags & 32) != 0 };
        let e = file_handle(ctx, inst, fd, access, handle, own);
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

fn descriptor_kind(inst: wcomp::ComponentInstance&, ty: i64, kind: u64) -> wcomp::ComponentVal {
    if inst.bindings.types[ty-128].tag == 0x71 {
        if kind == 0 {
            let unknown = wcomp::ComponentVal { ty: field_type(inst, ty, 7), .. };
            return wcomp::variant_value(inst, ty, 7, unknown);
        }
        return wcomp::ComponentVal { ty: ty, bits: kind-1, .. };
    }
    return wcomp::ComponentVal { ty: ty, bits: kind, .. };
}

fn read_directory(inst: wcomp::ComponentInstance&, cursor: DirectoryCursor&, fd: i64, out: wcomp::ComponentVal&) -> i64 {
    let rec,rc = directory_next(cursor,fd);
    if rc <= 0 { return rc; }
    let ty = field_type(inst, out.ty, 0);
    let entry = wcomp::ComponentVal { ty: ty, length: 2, first: inst.children.len, .. };
    let kind = field_type(inst, ty, 0);
    inst.children.push(wcomp::ComponentVal {});
    let start = inst.bytes.len;
    wdec::append_lossy_utf8(cursor.data[rec.start..rec.end],inst.bytes);
    inst.children.push(wcomp::ComponentVal { ty: wcomp::STRING, bits: start as u64, length: inst.bytes.len-start, .. });
    let item = descriptor_kind(inst, kind, file_kind(rec.mode));
    inst.children[entry.first] = item;
    out = wcomp::variant_value(inst, out.ty, 1, entry);
    return 0;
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
    if id == FS_TYPE { out = descriptor_kind(inst, out.ty, kind); return 0; }
    out.first = inst.children.len;
    if id == FS_HASH || id == FS_HASH_AT {
        out.length = 2;
        for i in [1, 0] { inst.children.push(wcomp::ComponentVal { ty: wcomp::U64, bits: stat[i], .. }); }
        return 0;
    }
    out.length = 6;
    let kind_ty = field_type(inst, out.ty, 0);
    inst.children.push(wcomp::ComponentVal {});
    for i in [2, 6] { inst.children.push(wcomp::ComponentVal { ty: wcomp::U64, bits: stat[i], .. }); }
    inst.children.resize(out.first+6, wcomp::ComponentVal {});
    let type_value = descriptor_kind(inst, kind_ty, kind);
    inst.children[out.first] = type_value;
    let option = field_type(inst, out.ty, 3);
    let ty = field_type(inst, option, 0);
    for i in 3 {
        let date = wcomp::ComponentVal { ty: ty, length: 2, first: inst.children.len, .. };
        inst.children.push(wcomp::ComponentVal { ty: field_type(inst, ty, 0), bits: stat[9+i*2], .. });
        inst.children.push(wcomp::ComponentVal { ty: wcomp::U32, bits: stat[10+i*2], .. });
        let value = wcomp::variant_value(inst, option, 1, date);
        inst.children[out.first+3+i] = value;
    }
    return 0;
}

fn file_times(inst: const wcomp::ComponentInstance&, fd: i64, args: const wcomp::ComponentVal[:], now: u64) -> i64 {
    var buf: u8[>..] = [];
    for stamp in args {
        if stamp.bits == 2 {
            let date = inst.children[stamp.first];
            let secs = inst.children[date.first].bits;
            let nanos = inst.children[date.first+1].bits;
            let ns: u64 = if secs > 18446744073 { 0xffffffffffffffff } else { advance_ns(secs*1000000000, nanos) };
            binary::write_u64le(buf, ns/1000000000);
            binary::write_u64le(buf, ns%1000000000);
        } else if stamp.bits == 1 {
            binary::write_u64le(buf, now/1000000000);
            binary::write_u64le(buf, now%1000000000);
        } else {
            binary::write_u64le(buf, 0);
            binary::write_u64le(buf, 1073741822); // UTIME_OMIT
        }
    }
    return native_write(buf, fd, 0, 2);
}

fn open_file(fd: i64, parent: FileAccess, path: const u8[:], follow: bool, open: u64, flags: u64) -> i64 {
    let want_dir = (open & 2) != 0;
    if want_dir && (open & 13) != 0 { return -22; }
    if !parent.directory { return -20; }
    if (parent.flags & 33) == 0 { return -1; }
    if (open & 9) != 0 && (parent.flags & 32) == 0 { return -1; }
    if !want_dir && (flags & 34) != 0 && !parent.writable_mount { return -1; }
    var mode: i64 = 0x800;
    if !follow { mode |= 0x20000; }
    if !want_dir && ((flags & 34) != 0 || (open & 9) != 0) {
        mode |= if (flags & 1) != 0 { 2 } else { 1 };
    }
    if (flags & 20) != 0 { mode |= 0x101000; }
    if (flags & 8) != 0 { mode |= 4096; }
    if (open & 1) != 0 { mode |= 64; }
    if (open & 2) != 0 { mode |= 65536; }
    if (open & 4) != 0 { mode |= 128; }
    if (open & 8) != 0 { mode |= 512; }
    return native_open(path, fd, mode);
}

fn file_identity(fd: i64) -> u64, u64, u64, i64 {
    var data: u8[144] = [0; 144];
    let rc = native_read(data, fd, 0, 3);
    if rc < 0 { return 0, 0, 0, rc; }
    let dev, _ = binary::read_u64le(data, 0);
    let ino, _ = binary::read_u64le(data, 8);
    let mode, _ = binary::read_u64le(data, 24);
    return dev, ino, file_kind(mode >> 12), 0;
}

fn same_file(ctx: Preview2&, inst: wcomp::ComponentInstance&, args: const wcomp::ComponentVal[:],
    result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let a, ea = wcomp::get_payload(inst.resources, ctx.descriptor, args[0].bits as u32, ctx.descriptor);
    if ea.kind != wcomp::ComponentErrorKind.None { return ea; }
    let b, eb = wcomp::get_payload(inst.resources, ctx.descriptor, args[1].bits as u32, ctx.descriptor);
    if eb.kind != wcomp::ComponentErrorKind.None { return eb; }
    result.ty = wcomp::BOOL;
    if slot_get(ctx.slot_map, SLOT_TAG_DESC, a) < 0 || slot_get(ctx.slot_map, SLOT_TAG_DESC, b) < 0 {
        return wcomp::resource_error("unknown file descriptor");
    }
    if a == b { result.bits = 1; return wcomp::ComponentError {}; }
    let dev, ino, _, rc = file_identity(a as i64);
    let other_dev, other_ino, _, err = file_identity(b as i64);
    if rc == 0 && err == 0 && dev == other_dev && ino == other_ino { result.bits = 1; }
    return wcomp::ComponentError {};
}

fn file_io(inst: wcomp::ComponentInstance&, fd: i64, access: FileAccess, id: u32,
    args: const wcomp::ComponentVal[:], out: wcomp::ComponentVal&) -> i64 {
    let rights = access.flags;
    if id == FS_ADVISE {
        // Like Preview 1, advice is a hint and may be ignored on files.
        if args[3].bits > 5 { return -22; }
        if access.directory || (rights & 1) == 0 { return -1; }
        return 0;
    }
    if access.directory { return -21; }
    var stream = FileStream { fd: fd, offset: args[2].bits, .. };
    if id == FS_PWRITE {
        if (rights & 2) == 0 { return -1; }
        let status = write_file_stream(stream, wcomp::byte_contents(inst, args[1]));
        if status == 0 { out.bits = args[1].length as u64; }
        return status;
    }
    if (rights & 1) == 0 { return -1; }
    let want: i64 = if args[1].bits > 65536 { 65536 } else { args[1].bits as i64 };
    let start = inst.bytes.len;
    inst.bytes.resize(start+want, 0);
    let n = read_file_stream(stream, inst.bytes[start..]);
    inst.bytes.resize(if n > 0 { start+n } else { start }, 0);
    if n < 0 { return n; }
    out.length = 2;
    out.first = inst.children.len;
    let bytes = field_type(inst, out.ty, 0);
    inst.children.push(wcomp::ComponentVal { ty: bytes, bits: start as u64, length: n, .. });
    inst.children.push(wcomp::ComponentVal { ty: wcomp::BOOL, bits: if want > 0 && n == 0 { 1 } else { 0 }, .. });
    return 0;
}

fn file_call(ctx: Preview2&, s: const wrt::Store&, inst: wcomp::ComponentInstance&, id: u32,
    args: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    if id == FS_DIRS { return directories(ctx, inst, result); }
    if id == FS_SAME { return same_file(ctx, inst, args, result); }
    if id == FS_ERROR {
        let failure_key, err = wcomp::get_payload(inst.resources, ctx.error_id, args[0].bits as u32, ctx.error_id);
        if err.kind != wcomp::ComponentErrorKind.None { return err; }
        result.ty = ctx.fs_error_option;
        let fslot = slot_get(ctx.slot_map, SLOT_TAG_FAIL, failure_key);
        if fslot >= 0 {
            let failure = ctx.failures.items[fslot];
            if failure.http >= 0 || failure.http_output || failure.errno == 0 { return wcomp::ComponentError {}; }
            let item = wcomp::ComponentVal { ty: field_type(inst, result.ty, 0), bits: file_error(failure.errno), .. };
            result = wcomp::variant_value(inst, result.ty, 1, item);
        }
        return wcomp::ComponentError {};
    }
    let ty = ctx.fs_results[id-FS_DIRS];
    var value = wcomp::ComponentVal { ty: field_type(inst, ty, 0), .. };
    let kind = if id == FS_NEXT { ctx.dir_stream } else { ctx.descriptor };
    let key, e = wcomp::get_payload(inst.resources, kind, args[0].bits as u32, kind);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    let fd = key as i64;
    var rc: i64 = -9;
    if id == FS_NEXT {
        let cslot = slot_get(ctx.slot_map, SLOT_TAG_DIR, key);
        if cslot >= 0 { rc = read_directory(inst, &ctx.directories.items[cslot], fd, value); }
        return file_result(inst, result, ty, rc, value);
    }
    let dslot = slot_get(ctx.slot_map, SLOT_TAG_DESC, key);
    var access = FileAccess { flags: 0, directory: false, writable_mount: false };
    if dslot >= 0 { access = ctx.descriptors.items[dslot]; } else { return file_result(inst, result, ty, rc, value); }
    let rights = access.flags;
    if id == FS_FLAGS { value.bits = rights; rc = 0; }
    else if id == FS_PREAD || id == FS_PWRITE || id == FS_ADVISE {
        rc = file_io(inst, fd, access, id, args, value);
    } else if id == FS_OPEN {
        let flags = args[4].bits;
        rc = open_file(fd, access, wcomp::byte_contents(inst, args[2]), args[1].bits != 0, args[3].bits, flags);
        if rc >= 0 {
            let _, _, file_type, status = file_identity(rc);
            if status < 0 { close_file(rc); return file_result(inst, result, ty, status, value); }
            let directory = file_type == 3;
            var actual = flags & (if directory { 61 } else { 31 });
            if directory && (flags & 32) != 0 {
                actual |= 1;
                if !access.writable_mount { actual &= 31; }
            }
            let child = FileAccess { flags: actual, directory: directory, writable_mount: access.writable_mount };
            let made = file_handle(ctx, inst, rc, child, value, value.ty);
            if made.kind != wcomp::ComponentErrorKind.None { return made; }
        }
    } else if id == FS_READ || id == FS_WRITE || id == FS_APPEND {
        let input = id == FS_READ;
        let need: u64 = if input { 1 } else { 2 };
        // Creation retains the descriptor. Rust reports an access failure
        // through the stream error resource only on the first actual IO.
        let denied: i64 = if access.directory { -21 } else if (rights & need) == 0 { -1 } else { 0 };
        rc = native_ctl(fd, if id == FS_APPEND && denied == 0 { 5 } else { 1 }, 0);
        if rc >= 0 {
            let stream = FileStream { fd: rc, offset: if id == FS_APPEND { 0 } else { args[1].bits }, append: id == FS_APPEND, denied: denied };
            if input { ctx.next_input += 1; } else { ctx.next_output += 1; }
            let serial = if input { ctx.next_input } else { ctx.next_output };
            let made = p2_handle(inst, value, if input { ctx.input } else { ctx.output }, value.ty, serial);
            if made.kind != wcomp::ComponentErrorKind.None { close_file(rc); return made; }
            if input {
                let sslot, snew = slot_put(ctx.slot_map, ctx.slot_free, SLOT_TAG_FILE_IN, serial, ctx.file_inputs.items.len);
                if snew { ctx.file_inputs.items.push(stream); } else { ctx.file_inputs.items[sslot] = stream; }
                ctx.file_inputs.count += 1;
            } else {
                let oslot, onew = slot_put(ctx.slot_map, ctx.slot_free, SLOT_TAG_OUTPUT, serial, ctx.outputs.items.len);
                let oval = Output { file: stream, stream: 0, .. };
                if onew { ctx.outputs.items.push(oval); } else { ctx.outputs.items[oslot] = oval; }
                ctx.outputs.count += 1;
            }
        }
    } else if id == FS_STAT || id == FS_HASH || id == FS_TYPE {
        rc = file_stat(inst, fd, id, value);
    } else if id == FS_STAT_AT || id == FS_HASH_AT || id == FS_READLINK {
        let index: i64 = if id == FS_READLINK { 1 } else { 2 };
        let follow = id != FS_READLINK && args[1].bits != 0;
        if !access.directory { return file_result(inst, result, ty, -20, value); }
        if (rights & 1) == 0 { return file_result(inst, result, ty, -1, value); }
        let tmp = native_open(wcomp::byte_contents(inst, args[index]), fd, if follow { 0x200000 } else { 0x220000 });
        rc = tmp;
        if tmp >= 0 {
            if id == FS_READLINK {
                var link: u8[4096] = [0;4096];
                rc = native_readlink(fd,wcomp::byte_contents(inst,args[index]),tmp,link);
                let start = inst.bytes.len;
                if rc >= 0 { inst.bytes.append(link[..rc]); }
                if rc >= 0 {
                    if rc > 0 && inst.bytes[start] == '/' { rc = -1; }
                    else if !wdec::is_valid_utf8(inst.bytes[start..]) { rc = -84; }
                    else {
                        value.bits = start as u64;
                        value.length = rc;
                    }
                }
                if rc < 0 { inst.bytes.resize(start, 0); }
            } else { rc = file_stat(inst, tmp, id, value); }
            close_file(tmp);
        }
    } else if id == FS_SYNC || id == FS_SYNC_DATA {
        rc = if (rights & 2) == 0 && !ctx.preview3 { -1 } else { native_ctl(fd, if id == FS_SYNC { 3 } else { 4 }, 0) };
    } else if id == FS_SIZE || id == FS_TIMES {
        let need: u64 = if access.directory && id == FS_TIMES { 32 } else { 2 };
        if (rights & need) == 0 { rc = -1; }
        else if id == FS_SIZE { rc = native_ctl(fd, 2, args[1].bits as! i64); }
        else { rc = file_times(inst, fd, args[1..], wasi_peek_time(s, 0)); }
    } else if id == FS_LIST {
        if !access.directory { return file_result(inst, result, ty, -20, value); }
        if (rights & 1) == 0 { return file_result(inst, result, ty, -1, value); }
        rc = native_open(".", fd, 65536);
        if rc >= 0 {
            let made = p2_handle(inst, value, ctx.dir_stream, value.ty, rc as u64);
            if made.kind != wcomp::ComponentErrorKind.None { close_file(rc); return made; }
            let cslot, cnew = slot_put(ctx.slot_map, ctx.slot_free, SLOT_TAG_DIR, rc as u64, ctx.directories.items.len);
            let cval = DirectoryCursor {};
            if cnew { ctx.directories.items.push(cval); } else { ctx.directories.items[cslot] = cval; }
            ctx.directories.count += 1;
        }
    } else if !access.directory { rc = -20; }
    else if (rights & 32) == 0 { rc = -1; }
    else if id == FS_TIMES_AT {
        let follow = args[1].bits != 0;
        let tmp = native_open(wcomp::byte_contents(inst, args[2]), fd, if follow { 0x200000 } else { 0x220000 });
        if tmp < 0 { rc = tmp; }
        else {
            rc = file_times(inst, tmp, args[3..], wasi_peek_time(s, 0));
            close_file(tmp);
        }
    } else if id == FS_SYMLINK {
        rc = native_mutate(wcomp::byte_contents(inst, args[1]), wcomp::byte_contents(inst, args[2]), fd, fd, 6);
    } else if id == FS_RENAME || id == FS_LINK {
        let pos: i64 = if id == FS_RENAME { 2 } else { 3 };
        let other, err = wcomp::get_payload(inst.resources, kind, args[pos].bits as u32, kind);
        if err.kind != wcomp::ComponentErrorKind.None { return err; }
        let tslot = slot_get(ctx.slot_map, SLOT_TAG_DESC, other);
        if tslot >= 0 {
            let target = ctx.descriptors.items[tslot];
            if !target.directory { rc = -20; }
            else if (target.flags & 32) == 0 { rc = -1; }
            else {
                let op: i64 = if id == FS_RENAME { 3 } else if args[1].bits == 0 { 4 } else { 5 };
                rc = native_mutate(wcomp::byte_contents(inst, args[pos-1]), wcomp::byte_contents(inst, args[pos+1]), fd, other as i64, op);
            }
        }
    } else if id == FS_MKDIR || id == FS_RMDIR || id == FS_UNLINK {
        rc = native_mutate(wcomp::byte_contents(inst, args[1]), "", fd, -1, if id == FS_MKDIR { 0 } else if id == FS_RMDIR { 1 } else { 2 });
    }
    return file_result(inst, result, ty, rc, value);
}

fn read_file_stream(stream: FileStream&, buf: u8[:]) -> i64 {
    if stream.denied != 0 && buf.len != 0 { return stream.denied; }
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
    if stream.denied != 0 && buf.len != 0 { return stream.denied; }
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
