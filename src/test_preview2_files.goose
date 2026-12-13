// Port the descriptor lifetime, handle cap and zero-fill scenarios from
// tools/wtime-component-host/tests/native_component.rs.
import std;
import os;
import dictionary;
import runtime.store;
import component.linker;
import component.indirect;
import component.error;
import component.resource;
import wasi.context;
import wasi.filesystem;
import wasi.fs_types;
import wasi.preview2;

fn check(ok: bool, label: const u8[:]) {
    if !ok { write_stderr(label); exit(1); }
}

fn main() {
    var s = wrt::Store {};
    var ctx = wwasi::Preview2 {};
    var l = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable { max_handles: 2, .. };
    var inst = wcomp::ComponentInstance { bindings: l, resources: table, .. };
    let ok = wcomp::ComponentErrorKind.None;
    let limit = wcomp::ComponentErrorKind.LimitExceeded;
    let registered = wwasi::add_preview2(l, ctx);
    check(registered.kind == ok, "register Preview 2");
    let unit: wcomp::ComponentVal[0] = [];
    fn call(id: u32, params: const wcomp::ComponentVal[:], want: wcomp::ComponentErrorKind) -> wcomp::ComponentVal {
        var result = wcomp::ComponentVal {};
        let e = wwasi::preview2_call(ctx, s, inst, wcomp::ComponentHostCall { id: id, .. }, params, result);
        check(e.kind == want, "unexpected host call status");
        if want != ok || id == wwasi::FS_DIRS { return result; }
        check(result.bits == 0, "unexpected filesystem error");
        if result.first < 0 { return wcomp::ComponentVal {}; }
        return inst.children[result.first];
    }
    fn drop(kind: u32, val: wcomp::ComponentVal) {
        let pending, err = wcomp::drop_handle(table, kind, val.bits as u32);
        check(err.kind == ok, "drop");
        var result = wcomp::ComponentVal {};
        let e = wwasi::preview2_call(ctx, s, inst, wcomp::ComponentHostCall { destructor: pending, .. }, unit, result);
        check(e.kind == ok, "destructor");
    }
    fn word(bits: u64) -> wcomp::ComponentVal {
        return wcomp::ComponentVal { ty: wcomp::U64, bits: bits, .. };
    }
    fn text(name: const u8[:]) -> wcomp::ComponentVal {
        let start = inst.bytes.len;
        inst.bytes.append(name);
        return wcomp::ComponentVal { ty: wcomp::STRING, bits: start as u64, length: name.len, .. };
    }
    let argv = args();
    var msg: u8[>..] = [];
    for _i in 3 { check(wwasi::mount_dir(ctx, argv[1], true, msg), "mount"); }
    let _ = call(wwasi::FS_DIRS, unit, limit);
    check(table.handles.count == 0 && ctx.descriptors.count == 0 && inst.children.len == 0, "partial preopens");
    wwasi::close_files(ctx);
    check(wwasi::mount_dir(ctx, argv[1], false, msg), "mount rw");
    let dirs = call(wwasi::FS_DIRS, unit, ok);
    let pre = inst.children[inst.children[dirs.first].first];
    fn open(name: const u8[:], mode: u64, flags: u64, want: wcomp::ComponentErrorKind) -> wcomp::ComponentVal {
        return call(wwasi::FS_OPEN, [pre, word(0), text(name), word(mode), word(flags)], want);
    }
    let first = open("a.txt", 0, 1, ok);
    for _i in 10 { let _ = open("a.txt", 0, 1, limit); }
    check(table.handles.count == 2 && ctx.descriptors.count == 2, "leaked handle");
    drop(ctx.descriptor, first);
    let file = open("a.txt", 0, 1, ok);
    table.max_handles = 4;
    let reader = call(wwasi::FS_READ, [file, word(0)], ok);
    drop(ctx.descriptor, file);
    let bytes = call(wwasi::P2_BLOCK_READ, [reader, word(512)], ok);
    check(wcomp::byte_contents(inst, bytes) == "Hello, refcounted stream!", "read after parent drop");
    drop(ctx.input, reader);
    let out = open("out.txt", 9, 3, ok);
    let writer = call(wwasi::FS_WRITE, [out, word(0)], ok);
    let append = call(wwasi::FS_APPEND, [out], ok);
    drop(ctx.descriptor, out);
    let _ = call(wwasi::P2_WRITE_FLUSH, [writer, text("first-")], ok);
    drop(ctx.output, writer);
    let _ = call(wwasi::P2_WRITE_FLUSH, [append, text("second")], ok);
    drop(ctx.output, append);
    let sub = open("sub", 2, 1, ok);
    let cursor = call(wwasi::FS_LIST, [sub], ok);
    drop(ctx.descriptor, sub);
    var one = false;
    var two = false;
    loop {
        let opt = call(wwasi::FS_NEXT, [cursor], ok);
        if opt.bits == 0 { break; }
        let entry = inst.children[opt.first];
        let name = wcomp::byte_contents(inst, inst.children[entry.first+1]);
        if name == "one.txt" { one = true; }
        else if name == "two.txt" { two = true; }
        else { check(false, "unknown entry"); }
    }
    check(one && two, "missing directory entries");
    drop(ctx.dir_stream, cursor);
    let zeros = open("zeroes.bin", 9, 3, ok);
    let stream = call(wwasi::FS_WRITE, [zeros, word(0)], ok);
    let _ = call(wwasi::P2_ZEROES_FLUSH, [stream, word(70000)], ok);
    let _ = call(wwasi::P2_ZEROES_FLUSH, [stream, word(0xffffffffffffffff)], limit);
    drop(ctx.output, stream);
    drop(ctx.descriptor, zeros);
    check(table.handles.count == 1, "live count");
    drop(ctx.descriptor, pre);
    check(ctx.directories.count == 0 && ctx.descriptors.count == 0 &&
          ctx.outputs.count == 0 && ctx.file_inputs.count == 0, "unreleased host resource");
    wwasi::close_files(ctx);
}
