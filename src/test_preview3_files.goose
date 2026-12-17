import std;
import os;
import dictionary;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import component.linker;
import component.indirect;
import component.channels;
import component.resource;
import component.canonical;
import component.instance;
import component.error;
import wasi.context;
import wasi.filesystem;
import wasi.preview3;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print(label); exit(1); }
}

fn success(e: wcomp::ComponentError) {
    if e.kind != wcomp::ComponentErrorKind.None { print(e.kind, " ", e.message); exit(1); }
}

fn main() {
    let argv = args();
    let root = argv[1];
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var link = wcomp::ComponentLinker {};
    var ctx = wwasi::Preview2 {};
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    var path: u8[>..] = [];
    var msg: u8[>..] = [];
    format(path, root, "/work::/work");
    check(wwasi::mount_dir(ctx, path, false, msg), msg);
    success(wwasi::add_preview3(link, ctx));
    path.clear();
    format(path, root, "/p3-files.wasm");
    var raw: u8[>..] = [];
    check(read_file(path, raw), "missing filesystem fixture");
    let err = wcomp::instantiate_component(eng, s, link, raw, inst) { event, params, out =>
        wwasi::preview3_call(ctx, s, inst, event, params, out)
    };
    success(err);
    let unit: wcomp::ComponentVal[0] = [];
    var result = wcomp::ComponentVal {};
    let e = wcomp::call_interface(eng, s, inst, "", "run-fs", unit, result) { event, params, out =>
        wwasi::preview3_call(ctx, s, inst, event, params, out)
    };
    success(e);
    check(result.ty == wcomp::STRING && wcomp::byte_contents(inst, result) == "hello-wasi-0.3", "file content");
    check(inst.live_handles == 0 && inst.buffered_items == 0 && table.handles.count == 0, "guest handle leak");
    check(ctx.directories.count == 0 && ctx.descriptors.count == 0 && ctx.fs_streams.count == 0, "open files");
    // A filesystem can return DT_UNKNOWN. Its optional detail must
    // not displace the name in the two-field directory entry.
    var cursor = wwasi::DirectoryCursor { end: 24, .. };
    cursor.data[16] = 24;
    cursor.data[19] = 'x';
    var next = wcomp::ComponentVal { ty: ctx.fs_next, .. };
    check(wwasi::read_directory(inst, cursor, -1, next) == 0 && next.bits == 1, "unknown file type");
    let entry = inst.children[next.first];
    check(inst.children[entry.first].bits == 7 && wcomp::byte_contents(inst, inst.children[entry.first+1]) == "x", "unknown entry name");
    wwasi::close_files(ctx);
    streams(eng, root, true);
    streams(eng, root, false);
}

fn streams(eng: wrt::Engine&, root: const u8[:], readonly: bool) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var link = wcomp::ComponentLinker {};
    var ctx = wwasi::Preview2 {};
    var l = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: l, resources: table, .. };
    var path: u8[>..] = [];
    var msg: u8[>..] = [];
    format(path, root, if readonly { "/ro::/ro" } else { "/rw::/work" });
    check(wwasi::mount_dir(ctx, path, readonly, msg), msg);
    success(wwasi::add_preview3(link, ctx));
    path.clear();
    format(path, root, if readonly { "/p3-readonly.wasm" } else { "/p3-writers.wasm" });
    var raw: u8[>..] = [];
    check(read_file(path, raw), "missing read-only fixture");
    fn host(event: wcomp::ComponentHostCall, params: const wcomp::ComponentVal[:], out: wcomp::ComponentVal&) -> wcomp::ComponentError {
        return wwasi::preview3_call(ctx, s, inst, event, params, out);
    }
    let linked = wcomp::instantiate_component(eng, s, link, raw, inst) { event, params, out => host(event, params, out) };
    success(linked);
    let fs = "wasi:filesystem/types@0.3.0";
    let bag = wcomp::binding_index(l, inst.exports, fs, 5);
    fn invoke(name: const u8[:], args: const wcomp::ComponentVal[:]) -> wcomp::ComponentVal {
        let group = if name == "write-via-stream" { "wasi:cli/stdout@0.3.0" }
            else if name == "get-arguments" { "wasi:cli/environment@0.3.0" }
            else if name == "get-directories" { "wasi:filesystem/preopens@0.3.0" } else { fs };
        var result = wcomp::ComponentVal {};
        let e = wcomp::call_interface(eng, s, inst, group, name, args, result) { event, params, out => host(event, params, out) };
        success(e);
        return result;
    }
    fn flags(name: const u8[:], bits: u64) -> wcomp::ComponentVal {
        let i = wcomp::binding_index(l, l.members[bag].index, name, 3);
        check(i >= 0, name);
        return wcomp::ComponentVal { ty: l.members[i].index, bits: bits, .. };
    }
    fn text(name: const u8[:]) -> wcomp::ComponentVal {
        let value = wcomp::ComponentVal { ty: wcomp::STRING, bits: inst.bytes.len as u64, length: name.len, .. };
        inst.bytes.append(name);
        return value;
    }
    fn release(val: wcomp::ComponentVal) {
        let entry, err = wcomp::get_checked(table, ctx.descriptor, val.bits as u32);
        success(err);
        let dropped = wcomp::drop_resource(eng, s, inst, entry.handle) { event, params, out => host(event, params, out) };
        success(dropped);
    }
    let unit: wcomp::ComponentVal[0] = [];
    let dirs = invoke("get-directories", unit);
    let dir = inst.children[inst.children[dirs.first].first];
    fn open(name: const u8[:], mode: u64) -> wcomp::ComponentVal {
        let path = flags("path-flags", 0);
        let name_arg = text(name);
        let how = flags("open-flags", mode);
        let rights = flags("descriptor-flags", if readonly { 1 } else { 3 });
        let result = invoke("[method]descriptor.open-at", [dir, path, name_arg, how, rights]);
        check(result.bits == 0, "read-only open");
        return inst.children[result.first];
    }
    fn index(val: wcomp::ComponentVal) -> i64 {
        let i = wcomp::find_channel(inst, val.ty, val.bits as u32, true);
        check(i >= 0, "unknown channel");
        return i;
    }
    fn completion(val: wcomp::ComponentVal, failure: bool) {
        let i = index(val);
        let status, e = wcomp::take_future(inst, i);
        success(e);
        check((status.ty == ctx.fs_unit || status.ty == ctx.cli.status) && (status.bits == 1) == failure, "unexpected file completion");
        if failure { check(status.first >= 0, "missing error payload"); }
        wcomp::close_endpoint(inst, i, true);
    }
    let offset = wcomp::ComponentVal { ty: wcomp::U64, .. };
    fn read(file: wcomp::ComponentVal, bytes: u8[>..]&) {
        let pair = invoke("[method]descriptor.read-via-stream", [file, offset]);
        let i = index(inst.children[pair.first]);
        for _ in 100 {
            let code, err = wcomp::pull_bytes(inst, i, 16384, bytes) { event, params, out => host(event, params, out) };
            success(err);
            if code == wcomp::CHANNEL_DROPPED { break; }
            check(code != wcomp::CHANNEL_BLOCKED && (code>>4) > 0, "file read stalled");
        }
        wcomp::close_endpoint(inst, i, true);
        completion(inst.children[pair.first+1], false);
    }
    if !readonly {
        fn write(file: wcomp::ComponentVal, mode: i64, chunks: const u8[:][:]) {
            let channel, created = wcomp::new_channel(inst, ctx.cli.stream);
            success(created);
            let sr = wcomp::ComponentVal { ty: ctx.cli.stream, bits: inst.channels[channel].reader as u64, .. };
            let future = if mode == 0 { invoke("write-via-stream", [sr]) }
                else if mode == 1 { invoke("[method]descriptor.write-via-stream", [file, sr, offset]) }
                else { invoke("[method]descriptor.append-via-stream", [file, sr]) };
            let f = index(future);
            for chunk in chunks {
                check(!inst.channels[f].ready, "early completion");
                let n, e = wcomp::push_bytes(inst, channel, chunk) { event, params, out => host(event, params, out) };
                success(e);
                check(n == (chunk.len as u32)<<4, "short stream write");
            }
            let closed = wcomp::close_stream(inst, channel, false) { event, params, out => host(event, params, out) };
            success(closed);
            completion(future, false);
        }
        write(wcomp::ComponentVal {}, 0, ["chunk-1-", "chunk-2"]);
        let _ = invoke("get-arguments", unit);
        let rw = open("streamed.txt", 9);
        write(rw, 1, ["hello-", "async"]);
        write(rw, 2, ["-appended!"]);
        release(rw);
        release(dir);
        check(inst.live_handles == 0 && inst.buffered_items == 0 && table.handles.count == 0, "writer leak");
        check(ctx.fs_streams.count == 0 && ctx.descriptors.count == 0, "open writers");
        wwasi::close_files(ctx);
        return;
    }
    let file = open("hello.txt", 0);
    var small: u8[>..] = [];
    read(file, small);
    check(small == "read-only-content", "small file");
    for name in ["[method]descriptor.sync", "[method]descriptor.sync-data"] {
        check(invoke(name, [file]).bits == 0, "read-only sync");
    }
    let write, created = wcomp::new_channel(inst, ctx.cli.stream);
    success(created);
    wcomp::close_endpoint(inst, write, false);
    let stream = wcomp::ComponentVal { ty: ctx.cli.stream, bits: inst.channels[write].reader as u64, .. };
    let failed = invoke("[method]descriptor.write-via-stream", [file, stream, offset]);
    completion(failed, true);
    release(file);
    let big = open("big.bin", 0);
    var data: u8[>..] = [];
    read(big, data);
    check(data.len == 150000, "large file size");
    for i in data.len { check(data[i] == (i%251) as u8, "large file bytes"); }
    release(big);
    let link_name = text("link.txt");
    let target = invoke("[method]descriptor.readlink-at", [dir, link_name]);
    check(target.bits == 0 && wcomp::byte_contents(inst, inst.children[target.first]) == "hello.txt", "readlink-at");
    let many = open("many", 2);
    let pair = invoke("[method]descriptor.read-directory", [many]);
    let cursor = index(inst.children[pair.first]);
    var seen: bool[140] = [false; 140];
    var lossy = false;
    var n: i64 = 0;
    loop {
        let entry, e = wcomp::pull_item(inst, cursor) { event, params, out => host(event, params, out) };
        success(e);
        if entry.ty == 0 { break; }
        let name = wcomp::byte_contents(inst, inst.children[entry.first+1]);
        if name == "bad-\xef\xbf\xbd.bin" && !lossy {
            lossy = true;
            continue;
        }
        check(name.len == 9 && name[..2] == "f_" && name[5..] == ".txt", "directory entry");
        var id: i64 = 0;
        for i in 2..5 { id = id*10+(name[i] as i64)-48; }
        check(id >= 0 && id < 140 && !seen[id], "duplicate entry");
        seen[id] = true;
        n += 1;
    }
    check(n == 140 && lossy, "missing directory entries");
    wcomp::close_endpoint(inst, cursor, true);
    completion(inst.children[pair.first+1], false);
    release(many);
    release(dir);
    check(inst.live_handles == 0 && inst.buffered_items == 0 && table.handles.count == 0, "remaining handles");
    check(ctx.directories.count == 0 && ctx.descriptors.count == 0 && ctx.fs_streams.count == 0, "stream leak");
    wwasi::close_files(ctx);
}
