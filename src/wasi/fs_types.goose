namespace wwasi;

import std;
import component.linker;
import component.resource;
import component.error;
import wasi.context;

let FS_DIRS: u32 = 64;
let FS_READ: u32 = 65;
let FS_WRITE: u32 = 66;
let FS_APPEND: u32 = 67;
let FS_FLAGS: u32 = 68;
let FS_SIZE: u32 = 69;
let FS_TIMES: u32 = 70;
let FS_LIST: u32 = 71;
let FS_SYNC: u32 = 72;
let FS_MKDIR: u32 = 73;
let FS_STAT: u32 = 74;
let FS_STAT_AT: u32 = 75;
let FS_OPEN: u32 = 76;
let FS_READLINK: u32 = 77;
let FS_RMDIR: u32 = 78;
let FS_RENAME: u32 = 79;
let FS_UNLINK: u32 = 80;
let FS_HASH: u32 = 81;
let FS_HASH_AT: u32 = 82;
let FS_NEXT: u32 = 83;
let FS_SYNC_DATA: u32 = 84;
let FS_TYPE: u32 = 85;
let FS_ADVISE: u32 = 86;
let FS_PREAD: u32 = 87;
let FS_PWRITE: u32 = 88;
let FS_TIMES_AT: u32 = 89;
let FS_LINK: u32 = 90;
let FS_SYMLINK: u32 = 91;
let FS_SAME: u32 = 92;
let FS_ERROR: u32 = 93;

fn named_type(l: wcomp::ComponentLinker&, group: i64, name: const u8[:], tag: u8,
    names: const u8[:], fields: const i64[:]) -> i64 {
    let first = l.fields.len;
    var start: i64 = 0;
    for i in names.len+1 {
        if i < names.len && names[i] != ' ' { continue; }
        let label = wcomp::save_name(l, names[start..i]);
        let ty: i64 = if fields.len == 0 { 0 } else { fields[l.fields.len-first] };
        l.fields.push(wcomp::TypeField { name: label, ty: ty });
        start = i+1;
    }
    let id = wcomp::intern_type(l, wcomp::RuntimeType { tag: tag, first: first, end: l.fields.len, .. });
    wcomp::bind_member(l, group, name, 3, id);
    return id;
}

fn add_filesystem(l: wcomp::ComponentLinker&, ctx: Preview2&) -> wcomp::ComponentError {
    let p3 = ctx.preview3;
    let g = wcomp::linker_instance(l, 0, if p3 { "wasi:filesystem/types@0.3.0" } else { "wasi:filesystem/types@0.2.0" });
    let pre = wcomp::linker_instance(l, 0, if p3 { "wasi:filesystem/preopens@0.3.0" } else { "wasi:filesystem/preopens@0.2.0" });
    ctx.descriptor = wcomp::fresh_resource_type_id();
    ctx.dir_stream = wcomp::fresh_resource_type_id();
    let groups = [g, pre, g, g, g, g];
    let ids = [ctx.descriptor, ctx.descriptor, ctx.dir_stream, ctx.input, ctx.output, ctx.error_id];
    let names = ["descriptor", "descriptor", "directory-entry-stream", "input-stream", "output-stream", "error"];
    for i in groups.len {
        if p3 && i >= 2 { break; }
        let r = wcomp::linker_resource(l, groups[i], names[i], ids[i]);
        if r.kind != wcomp::ComponentErrorKind.None { return r; }
    }
    let own = wcomp::handle_type(l, ctx.descriptor, true);
    let fd = wcomp::handle_type(l, ctx.descriptor, false);
    let own_dir = wcomp::handle_type(l, ctx.dir_stream, true);
    let dir = wcomp::handle_type(l, ctx.dir_stream, false);
    let unit: i64[0] = [];
    let first = l.fields.len;
    l.fields.push(wcomp::TypeField { ty: own, .. });
    l.fields.push(wcomp::TypeField { ty: wcomp::STRING, .. });
    let pair = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x6f, first: first, end: l.fields.len, .. });
    ctx.fs_results[0] = unary_type(l, 0x70, pair);
    let dirs = wcomp::linker_func(l, pre, "get-directories", unit, ctx.fs_results[0], FS_DIRS);
    if dirs.kind != wcomp::ComponentErrorKind.None { return dirs; }

    wcomp::bind_member(l, g, if p3 { "instant" } else { "datetime" }, 3, ctx.datetime);
    wcomp::bind_member(l, g, "filesize", 3, wcomp::U64);
    wcomp::bind_member(l, g, "link-count", 3, wcomp::U64);
    var err: i64 = 0;
    var kind: i64 = 0;
    if p3 {
        let other = unary_type(l, 0x6b, wcomp::STRING);
        var errors: i64[37] = [0; 37];
        errors[36] = other;
        err = named_type(l, g, "error-code", 0x71,
            "access already bad-descriptor busy deadlock quota exist file-too-large illegal-byte-sequence in-progress interrupted invalid io is-directory loop too-many-links message-size name-too-long no-device no-entry no-lock insufficient-memory insufficient-space not-directory not-empty not-recoverable unsupported no-tty no-such-device overflow not-permitted pipe read-only invalid-seek text-file-busy cross-device other", errors);
        kind = named_type(l, g, "descriptor-type", 0x71,
            "block-device character-device directory fifo symbolic-link regular-file socket other", [0,0,0,0,0,0,0,other]);
    } else {
        err = named_type(l, g, "error-code", 0x6d,
            "access would-block already bad-descriptor busy deadlock quota exist file-too-large illegal-byte-sequence in-progress interrupted invalid io is-directory loop too-many-links message-size name-too-long no-device no-entry no-lock insufficient-memory insufficient-space not-directory not-empty not-recoverable unsupported no-tty no-such-device overflow not-permitted pipe read-only invalid-seek text-file-busy cross-device", unit);
        kind = named_type(l, g, "descriptor-type", 0x6d,
            "unknown block-device character-device directory fifo symbolic-link regular-file socket", unit);
    }
    let flags = named_type(l, g, "descriptor-flags", 0x6e,
        "read write file-integrity-sync data-integrity-sync requested-write-sync mutate-directory", unit);
    let path = named_type(l, g, "path-flags", 0x6e, "symlink-follow", unit);
    let open = named_type(l, g, "open-flags", 0x6e, "create directory exclusive truncate", unit);
    let times: i64[3] = [0, 0, ctx.datetime];
    let stamp = named_type(l, g, "new-timestamp", 0x71, "no-change now timestamp", times);
    let date = unary_type(l, 0x6b, ctx.datetime);
    let stats = [kind, wcomp::U64, wcomp::U64, date, date, date];
    let stat = named_type(l, g, "descriptor-stat", 0x72,
        "type link-count size data-access-timestamp data-modification-timestamp status-change-timestamp", stats);
    let entry = named_type(l, g, "directory-entry", 0x72, "type name", [kind, wcomp::STRING]);
    let hash = named_type(l, g, "metadata-hash-value", 0x72, "lower upper", [wcomp::U64, wcomp::U64]);
    let next = unary_type(l, 0x6b, entry);
    let advice = named_type(l, g, "advice", 0x6d, "normal sequential random will-need dont-need no-reuse", unit);
    let read_start = l.fields.len;
    l.fields.push(wcomp::TypeField { ty: ctx.bytes_ty, .. });
    l.fields.push(wcomp::TypeField { ty: wcomp::BOOL, .. });
    let read = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x6f, first: read_start, end: l.fields.len, .. });
    if p3 {
        ctx.fs_unit = result_type(l, 0, err);
        ctx.fs_future = unary_type(l, 0x65, ctx.fs_unit);
        ctx.fs_entries = unary_type(l, 0x66, entry);
        ctx.fs_next = next;
        for stream in [ctx.cli.stream, ctx.fs_entries] {
            let at = l.fields.len;
            l.fields.push(wcomp::TypeField { ty: stream, .. });
            l.fields.push(wcomp::TypeField { ty: ctx.fs_future, .. });
            let declared = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x6f, first: at, end: l.fields.len, .. });
            if stream == ctx.cli.stream { ctx.fs_read = declared; }
            else { ctx.fs_list = declared; }
        }
    }
    let methods = ["read-via-stream", "write-via-stream", "append-via-stream", "get-flags", "set-size",
        "set-times", "read-directory", "sync", "create-directory-at", "stat", "stat-at", "open-at", "readlink-at",
        "remove-directory-at", "rename-at", "unlink-file-at", "metadata-hash", "metadata-hash-at",
        "read-directory-entry", "sync-data", "get-type", "advise", "read", "write", "set-times-at", "link-at", "symlink-at"];
    let ok: i64[27] = [ctx.own_input, ctx.own_output, ctx.own_output, flags, 0, 0, own_dir, 0, 0, stat, stat, own,
        wcomp::STRING, 0, 0, 0, hash, hash, next, 0, kind, 0, read, wcomp::U64, 0, 0, 0];
    for i in methods.len {
        let id = FS_READ+(i as u32);
        if p3 && (id == FS_NEXT || id == FS_PREAD || id == FS_PWRITE) { continue; }
        var params: i64[..5] = [];
        params.push(if id == FS_NEXT { dir } else { fd });
        if p3 && (id == FS_WRITE || id == FS_APPEND) { params.push(ctx.cli.stream); }
        if id == FS_READ || id == FS_WRITE || id == FS_SIZE { params.push(wcomp::U64); }
        if id == FS_ADVISE || id == FS_PREAD { params.push(wcomp::U64); params.push(wcomp::U64); }
        if id == FS_ADVISE { params.push(advice); }
        if id == FS_PWRITE { params.push(ctx.bytes_ty); params.push(wcomp::U64); }
        if id == FS_STAT_AT || id == FS_OPEN || id == FS_HASH_AT || id == FS_TIMES_AT || id == FS_LINK {
            params.push(path);
            params.push(wcomp::STRING);
        }
        if id == FS_TIMES || id == FS_TIMES_AT { params.push(stamp); params.push(stamp); }
        if id == FS_SYMLINK { params.push(wcomp::STRING); params.push(wcomp::STRING); }
        if id == FS_OPEN { params.push(open); params.push(flags); }
        if id == FS_READLINK || id == FS_MKDIR || id == FS_RMDIR || id == FS_RENAME || id == FS_UNLINK { params.push(wcomp::STRING); }
        if id == FS_RENAME || id == FS_LINK { params.push(fd); params.push(wcomp::STRING); }
        var method: u8[..96] = "";
        format(method, if id == FS_NEXT { "[method]directory-entry-stream." } else { "[method]descriptor." }, methods[i]);
        let stream = p3 && (id == FS_WRITE || id == FS_APPEND || id == FS_READ || id == FS_LIST);
        if stream {
            ctx.fs_results[i+1] = if id == FS_READ { ctx.fs_read } else if id == FS_LIST { ctx.fs_list } else { ctx.fs_future };
        } else { ctx.fs_results[i+1] = result_type(l, ok[i], err); }
        let f = wcomp::linker_func(l, g, method, params, ctx.fs_results[i+1], id, p3 && !stream);
        if f.kind != wcomp::ComponentErrorKind.None { return f; }
    }
    let same = wcomp::linker_func(l, g, "[method]descriptor.is-same-object", [fd, fd], wcomp::BOOL, FS_SAME, p3);
    if p3 || same.kind != wcomp::ComponentErrorKind.None { return same; }
    let io_error = wcomp::handle_type(l, ctx.error_id, false);
    ctx.fs_error_option = unary_type(l, 0x6b, err);
    return wcomp::linker_func(l, g, "filesystem-error-code", [io_error], ctx.fs_error_option, FS_ERROR);
}
