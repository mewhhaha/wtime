// Port the descriptor lifetime, handle cap and zero-fill scenarios from
// tools/wtime-component-host/tests/native_component.rs.
import std;
import os;
import dictionary;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import component.instance;
import component.reader;
import component.canonical;
import component.linker;
import component.indirect;
import component.error;
import component.resource;
import wasi.clock;
import wasi.context;
import wasi.filesystem;
import wasi.fs_types;
import wasi.preview2;

fn check(ok: bool, label: const u8[:]) {
    if !ok { write_stderr(label); exit(1); }
}

// The guest gets exactly two slots. A failed store of a returned
// descriptor must reclaim both the handle and the open file.
fn check_return_cleanup(root: const u8[:]) {
    var path: u8[>..] = [];
    format(path, root, "/open-return.wasm");
    var bytes: u8[>..] = [];
    check(read_file(path, bytes), "open return fixture");
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var link = wcomp::ComponentLinker {};
    var ctx = wwasi::Preview2 {};
    var l = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: l, resources: table, .. };
    var msg: u8[>..] = [];
    check(wwasi::mount_dir(ctx, root, true, msg), "open return mount");
    let registered = wwasi::add_preview2(link, ctx);
    check(registered.kind == wcomp::ComponentErrorKind.None, "register Preview 2");
    let limits = wcomp::ComponentLimits { max_resource_handles: 2, .. };
    let linked = wcomp::instantiate_component(eng, s, link, bytes, inst, limits) { event, params, out =>
        wwasi::preview2_call(ctx, s, inst, event, params, out)
    };
    check(linked.kind == wcomp::ComponentErrorKind.None, linked.message);
    fn invoke(name: const u8[:], args: const wcomp::ComponentVal[:], trap: bool = false) -> wcomp::ComponentVal {
        var result = wcomp::ComponentVal {};
        let e = wcomp::call_interface(eng, s, inst, "", name, args, result) { event, params, out =>
            wwasi::preview2_call(ctx, s, inst, event, params, out)
        };
        if trap { check(e.kind == wcomp::ComponentErrorKind.CanonicalAbi, "expected output pointer trap"); }
        else { check(e.kind == wcomp::ComponentErrorKind.None, e.message); }
        return result;
    }
    fn word(n: u64) -> wcomp::ComponentVal { return wcomp::ComponentVal { ty: wcomp::U32, bits: n, .. }; }
    let none: wcomp::ComponentVal[0] = [];
    let dir = invoke("init-preopen", none);
    check(table.handles.count == 1, "preopen");
    for attempt in 34 {
        if attempt == 0 || attempt == 33 {
            let _ = invoke("open-into", [dir, word(512)]);
            check(table.handles.count == 2, "exact handle limit");
            check(invoke("read-u32", [word(512)]).bits == 0, "open result");
            let fd = invoke("read-u32", [word(516)]);
            let _ = invoke("drop-h", [fd]);
        } else {
            let _ = invoke("open-into", [dir, word(0xffffff00)], true);
        }
        check(table.handles.count == 1 && ctx.descriptors.count == 1, "open result leaked a descriptor");
    }
    wwasi::close_files(ctx);
}

fn main() {
    let argv = args();
    check_return_cleanup(argv[1]);
    var fixture: u8[>..] = [];
    var path: u8[>..] = [];
    format(path, argv[1], "/filesystem.wasm");
    check(read_file(path, fixture), "re-export component");
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var link = wcomp::ComponentLinker {};
    var ctx = wwasi::Preview2 {};
    var l = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: l, resources: table, .. };
    let ok = wcomp::ComponentErrorKind.None;
    let limit = wcomp::ComponentErrorKind.LimitExceeded;
    let registered = wwasi::add_preview2(link, ctx);
    check(registered.kind == ok, "register Preview 2");
    let linked = wcomp::instantiate_component(eng, s, link, fixture, inst) { event, params, out =>
        wwasi::preview2_call(ctx, s, inst, event, params, out)
    };
    check(linked.kind == ok, "instantiate filesystem re-exports");
    table.max_handles = 2;
    let unit: wcomp::ComponentVal[0] = [];
    let files = "wasi:filesystem/types@0.2.0";
    let fs = wcomp::binding_index(l, inst.exports, files, 5);
    check(fs >= 0, "missing filesystem export");
    fn type_id(name: const u8[:]) -> i64 {
        let i = wcomp::binding_index(l, l.members[fs].index, name, 3);
        check(i >= 0, name);
        return l.members[i].index;
    }
    fn invoke(name: const u8[:], inputs: const wcomp::ComponentVal[:], want: wcomp::ComponentErrorKind) -> wcomp::ComponentVal {
        let group = if name == "get-directories" { "wasi:filesystem/preopens@0.2.0" }
            else if starts_with(name, "[method]output-stream.") || starts_with(name, "[method]input-stream.") {
                "wasi:io/streams@0.2.0"
            } else { files };
        var result = wcomp::ComponentVal {};
        let e = wcomp::call_interface(eng, s, inst, group, name, inputs, result) { event, params, out =>
            wwasi::preview2_call(ctx, s, inst, event, params, out)
        };
        if e.kind != want { print(name, " ", e.kind, " ", e.message); exit(1); }
        if want == ok && group != "wasi:io/streams@0.2.0" {
            var line: u8[>..] = [];
            format(line, "called ", name, "\n");
            if name == "[method]descriptor.is-same-object" {
                format(line, "trace ", name, " ", result.bits, "\n");
            } else if name == "filesystem-error-code" || result.bits == 1 {
                format(line, "trace ", name, " code ", inst.children[result.first].bits, "\n");
            } else if name == "[method]descriptor.read" {
                let pos = inst.children[result.first].first;
                format(line, "trace ", name, " ", inst.children[pos+1].bits, " ", wcomp::byte_contents(inst, inst.children[pos]), "\n");
            } else if name == "[method]descriptor.write" {
                format(line, "trace ", name, " ", inst.children[result.first].bits, "\n");
            }
            write_stdout(line);
        }
        return result;
    }
    fn call(name: const u8[:], params: const wcomp::ComponentVal[:], want: wcomp::ComponentErrorKind) -> wcomp::ComponentVal {
        let result = invoke(name, params, want);
        if want != ok || name == "get-directories" { return result; }
        if result.bits != 0 { print(name, " error ", inst.children[result.first].bits); exit(1); }
        if result.first < 0 { return wcomp::ComponentVal {}; }
        return inst.children[result.first];
    }
    fn drop(kind: u32, val: wcomp::ComponentVal) {
        let entry, err = wcomp::get_checked(table, kind, val.bits as u32);
        check(err.kind == ok, "lookup resource");
        let e = wcomp::drop_resource(eng, s, inst, entry.handle) { event, params, out =>
            wwasi::preview2_call(ctx, s, inst, event, params, out)
        };
        check(e.kind == ok, "destructor");
    }
    fn word(bits: u64) -> wcomp::ComponentVal {
        return wcomp::ComponentVal { ty: wcomp::U64, bits: bits, .. };
    }
    fn tagged(name: const u8[:], bits: u64) -> wcomp::ComponentVal {
        return wcomp::ComponentVal { ty: type_id(name), bits: bits, .. };
    }
    fn text(name: const u8[:]) -> wcomp::ComponentVal {
        let start = inst.bytes.len;
        inst.bytes.append(name);
        return wcomp::ComponentVal { ty: wcomp::STRING, bits: start as u64, length: name.len, .. };
    }
    fn data(value: const u8[:]) -> wcomp::ComponentVal {
        var item = text(value);
        item.ty = ctx.bytes_ty;
        return item;
    }
    var msg: u8[>..] = [];
    for _i in 3 { check(wwasi::mount_dir(ctx, argv[1], true, msg), "mount"); }
    let _ = call("get-directories", unit, limit);
    check(table.handles.count == 0 && ctx.descriptors.count == 0 && inst.children.len == 0, "partial preopens");
    wwasi::close_files(ctx);
    check(wwasi::mount_dir(ctx, argv[1], false, msg), "mount rw");
    let dirs = call("get-directories", unit, ok);
    let pre = inst.children[inst.children[dirs.first].first];
    fn open(name: const u8[:], mode: u64, flags: u64, want: wcomp::ComponentErrorKind) -> wcomp::ComponentVal {
        return call("[method]descriptor.open-at", [pre, tagged("path-flags", 0), text(name),
            tagged("open-flags", mode), tagged("descriptor-flags", flags)], want);
    }
    let first = open("a.txt", 0, 1, ok);
    for _i in 10 { let _ = open("a.txt", 0, 1, limit); }
    check(table.handles.count == 2 && ctx.descriptors.count == 2, "leaked handle");
    drop(ctx.descriptor, first);
    let file = open("a.txt", 0, 1, ok);
    table.max_handles = 4;
    let reader = call("[method]descriptor.read-via-stream", [file, word(0)], ok);
    drop(ctx.descriptor, file);
    let bytes = call("[method]input-stream.blocking-read", [reader, word(512)], ok);
    check(wcomp::byte_contents(inst, bytes) == "Hello, refcounted stream!", "read after parent drop");
    drop(ctx.input, reader);
    let out = open("out.txt", 9, 3, ok);
    let writer = call("[method]descriptor.write-via-stream", [out, word(0)], ok);
    let append = call("[method]descriptor.append-via-stream", [out], ok);
    drop(ctx.descriptor, out);
    let _ = call("[method]output-stream.blocking-write-and-flush", [writer, data("first-")], ok);
    drop(ctx.output, writer);
    let _ = call("[method]output-stream.blocking-write-and-flush", [append, data("second")], ok);
    drop(ctx.output, append);
    let sub = open("sub", 2, 1, ok);
    let cursor = call("[method]descriptor.read-directory", [sub], ok);
    drop(ctx.descriptor, sub);
    var one = false;
    var two = false;
    var lossy = false;
    loop {
        let opt = call("[method]directory-entry-stream.read-directory-entry", [cursor], ok);
        if opt.bits == 0 { break; }
        let entry = inst.children[opt.first];
        let name = wcomp::byte_contents(inst, inst.children[entry.first+1]);
        if name == "one.txt" { one = true; }
        else if name == "two.txt" { two = true; }
        else if name == "bad-\xef\xbf\xbd.bin" && !lossy { lossy = true; }
        else { check(false, "unknown entry"); }
    }
    check(one && two && lossy, "missing directory entries");
    drop(ctx.dir_stream, cursor);
    let zeros = open("zeroes.bin", 9, 3, ok);
    let stream = call("[method]descriptor.write-via-stream", [zeros, word(0)], ok);
    let _ = call("[method]output-stream.blocking-write-zeroes-and-flush", [stream, word(70000)], ok);
    let _ = call("[method]output-stream.blocking-write-zeroes-and-flush", [stream, word(0xffffffffffffffff)], limit);
    drop(ctx.output, stream);
    drop(ctx.descriptor, zeros);
    check(table.handles.count == 1, "live count");

    // wasi_p2_filesystem_link_at_set_times_at_advise_and_requested_write_sync
    fn rejected(name: const u8[:], params: const wcomp::ComponentVal[:], code: u64) {
        let response = invoke(name, params, ok);
        check(response.bits == 1 && response.first >= 0 && inst.children[response.first].bits == code, name);
    }
    let nofollow = tagged("path-flags", 0);
    let follow = tagged("path-flags", 1);
    let orig = text("orig.txt");
    let link = text("linked.txt");
    let make_link = "[method]descriptor.link-at";
    let _ = call(make_link, [pre, nofollow, orig, pre, link], ok);
    rejected(make_link, [pre, nofollow, orig, pre, text("../escape_link.txt")], 31);
    let date = wcomp::ComponentVal { ty: ctx.datetime, length: 2, first: inst.children.len, .. };
    inst.children.push(word(1700000123));
    inst.children.push(wcomp::ComponentVal { ty: wcomp::U32, bits: 0, .. });
    let ts = wcomp::variant_value(inst, type_id("new-timestamp"), 2, date);
    let times = "[method]descriptor.set-times-at";
    let _ = call(times, [pre, nofollow, link, ts, ts], ok);
    let stat = call("[method]descriptor.stat-at", [pre, nofollow, link], ok);
    check(inst.children[stat.first+1].bits == 2, "link count");
    let mtim = inst.children[stat.first+4];
    check(mtim.bits == 1 && inst.children[inst.children[mtim.first].first].bits == 1700000123, "modified time");
    let ro = open("orig.txt", 0, 1, ok);
    for hint in [1, 3] {
        let _ = call("[method]descriptor.advise", [ro, word(0), word(13), tagged("advice", hint as u64)], ok);
    }
    drop(ctx.descriptor, ro);
    let rw = open("orig.txt", 0, 19, ok);
    let flags = call("[method]descriptor.get-flags", [rw], ok);
    check((flags.bits & 16) != 0, "requested-write-sync flag");

    // Positional IO and alias results from a second run through the Rust
    // v0.15.0 re-export fixture, including zero-length and short reads.
    let write = "[method]descriptor.write";
    let read = "[method]descriptor.read";
    let count = call(write, [rw, data("XYZ"), word(3)], ok);
    check(count.bits == 3, "positional write");
    fn read_at(n: u64, offset: u64, expected: const u8[:], eof: u64) {
        let pair = call(read, [rw, word(n), word(offset)], ok);
        check(wcomp::byte_contents(inst, inst.children[pair.first]) == expected &&
              inst.children[pair.first+1].bits == eof, "positional read");
    }
    read_at(7, 1, "arXYZnk", 0);
    read_at(30, 10, "ata", 0);
    read_at(0, 13, "", 0);
    read_at(10, 13, "", 1);
    rejected(read, [rw, word(1), word(0xffffffffffffffff)], 12);
    rejected(read, [pre, word(1), word(0)], 14);
    let sym = text("sym");
    let _ = call("[method]descriptor.symlink-at", [pre, orig, sym], ok);
    fn modified_time(path_arg: wcomp::ComponentVal) -> u64 {
        let info = call("[method]descriptor.stat-at", [pre, nofollow, path_arg], ok);
        let timestamp = inst.children[inst.children[info.first+4].first];
        return inst.children[timestamp.first].bits*1000000000 + inst.children[timestamp.first+1].bits;
    }
    let before = modified_time(orig);
    let _ = call(times, [pre, nofollow, sym, ts, ts], ok);
    let link_ns = modified_time(sym);
    check(modified_time(orig) == before && link_ns == 1700000123000000000, "symlink-only mtime");
    var report: u8[..96] = "";
    format(report, "trace symlink-mtime ", link_ns, "\n");
    write_stdout(report);
    let _ = call(make_link, [pre, follow, sym, pre, text("via")], ok);
    let alias = open("via", 0, 1, ok);
    let same = "[method]descriptor.is-same-object";
    check(invoke(same, [rw, alias], ok).bits == 1, "same inode");
    check(invoke(same, [rw, pre], ok).bits == 0, "distinct inode");
    rejected(write, [alias, data("x"), word(0)], 31);
    rejected("[method]descriptor.sync", [alias], 31);
    rejected("[method]descriptor.sync-data", [alias], 31);
    rejected("[method]descriptor.set-size", [alias, word(0)], 31);
    rejected("[method]descriptor.read-directory", [rw], 24);
    rejected("[method]descriptor.advise", [pre, word(0), word(0), tagged("advice", 1)], 31);
    rejected("[method]descriptor.open-at", [pre, nofollow, text("dir"),
        tagged("open-flags", 3), tagged("descriptor-flags", 1)], 12);
    rejected("[method]descriptor.open-at", [pre, nofollow, orig,
        tagged("open-flags", 2), tagged("descriptor-flags", 1)], 24);
    let denied = call("[method]descriptor.write-via-stream", [alias, word(0)], ok);
    drop(ctx.descriptor, alias);
    let failure = invoke("[method]output-stream.blocking-write-and-flush", [denied, data("x")], ok);
    check(failure.bits == 1 && inst.children[failure.first].bits == 0, "deferred stream failure");
    let reason = inst.children[inst.children[failure.first].first];
    let why = invoke("filesystem-error-code", [reason], ok);
    check(why.bits == 1 && inst.children[why.first].bits == 31, "deferred write permission error");
    drop(ctx.error_id, reason);
    drop(ctx.output, denied);

    let kind = call("[method]descriptor.get-type", [rw], ok);
    check(kind.bits == 6, "regular file type");
    let hash = call("[method]descriptor.metadata-hash", [rw], ok);
    let other = call("[method]descriptor.metadata-hash-at", [pre, follow, sym], ok);
    for i in 2 {
        check(inst.children[hash.first+i].bits == inst.children[other.first+i].bits, "device and inode");
    }
    let target = call("[method]descriptor.readlink-at", [pre, sym], ok);
    check(wcomp::byte_contents(inst, target) == "orig.txt", "literal link target");
    let _ = call("[method]descriptor.sync", [rw], ok);
    let _ = call("[method]descriptor.sync-data", [rw], ok);
    let _ = call("[method]descriptor.set-size", [rw, word(13)], ok);
    let _ = call("[method]descriptor.set-times", [rw, ts, ts], ok);
    let dir = text("scratch");
    let _ = call("[method]descriptor.create-directory-at", [pre, dir], ok);
    let moved = text("scratch/sym");
    let _ = call("[method]descriptor.rename-at", [pre, sym, pre, moved], ok);
    let _ = call("[method]descriptor.rename-at", [pre, moved, pre, sym], ok);
    let via_parent = text("scratch/../orig.txt");
    check(modified_time(via_parent) == 1700000123000000000, "internal parent resolution");
    rejected("[method]descriptor.readlink-at", [pre, text("absolute")], 31);
    let _ = call("[method]descriptor.remove-directory-at", [pre, dir], ok);
    let _ = call(make_link, [pre, nofollow, orig, pre, text("spare")], ok);
    let _ = call("[method]descriptor.unlink-file-at", [pre, text("spare")], ok);
    wwasi::wasi_deterministic_clock(s, 1700000123000000789, 0, 1, 0);
    let keep = tagged("new-timestamp", 0);
    let now = tagged("new-timestamp", 1);
    let _ = call(times, [pre, follow, sym, keep, now], ok);
    let after = call("[method]descriptor.stat", [rw], ok);
    let m = inst.children[after.first+4];
    let modified = inst.children[m.first];
    check(inst.children[modified.first].bits == 1700000123 && inst.children[modified.first+1].bits == 789, "virtual timestamp");
    let bad = call("[method]descriptor.read-via-stream", [rw, word(0xffffffffffffffff)], ok);
    let failed = invoke("[method]input-stream.blocking-read", [bad, word(1)], ok);
    check(failed.bits == 1 && inst.children[failed.first].bits == 0, "last-operation-failed");
    let error = inst.children[inst.children[failed.first].first];
    let code = invoke("filesystem-error-code", [error], ok);
    check(code.bits == 1 && inst.children[code.first].bits == 12, "invalid file offset");
    drop(ctx.error_id, error);
    drop(ctx.input, bad);
    drop(ctx.descriptor, rw);
    drop(ctx.descriptor, pre);
    check(ctx.directories.count == 0 && ctx.descriptors.count == 0 &&
          ctx.outputs.count == 0 && ctx.file_inputs.count == 0, "unreleased host resource");
    wwasi::close_files(ctx);
}
