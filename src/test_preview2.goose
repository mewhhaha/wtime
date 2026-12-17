// Port the stream permit and zero-fill boundary checks from native_component.rs.
// Capture stdout in the test driver so a successful short write cannot pass.
import std;
import os;
import runtime.store;
import component.linker;
import component.error;
import component.resource;
import wasi.preview2;

fn check(ok: bool, label: const u8[:]) {
    if !ok { write_stderr(label); exit(1); }
}

fn main() {
    var s = wrt::Store {};
    var ctx = wwasi::Preview2 {};
    var l = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: l, resources: table, .. };
    let linked = wwasi::add_preview2(l, ctx);
    check(linked.kind == wcomp::ComponentErrorKind.None, "register Preview 2");
    let streams = wcomp::linker_instance(l, 0, "wasi:io/streams@0.2.0");
    let stdout = wcomp::linker_instance(l, 0, "wasi:cli/stdout@0.2.0");
    var result = wcomp::ComponentVal {};
    fn call(name: const u8[:], args: const wcomp::ComponentVal[:], want: wcomp::ComponentErrorKind) {
        let group = if name == "get-stdout" { stdout } else { streams };
        let idx = wcomp::binding_index(l, group, name, 1);
        check(idx >= 0, name);
        let id = l.funcs[l.members[idx].index].address;
        result = wcomp::ComponentVal {};
        let e = wwasi::preview2_call(ctx, s, inst, wcomp::ComponentHostCall { id: id, .. }, args, result);
        check(e.kind == want, name);
    }
    let ok = wcomp::ComponentErrorKind.None;
    let trap = wcomp::ComponentErrorKind.CanonicalAbi;
    let unit: wcomp::ComponentVal[0] = [];
    call("get-stdout", unit, ok);
    let stream = result;
    inst.bytes.append("permit-ok");
    let data = wcomp::ComponentVal { length: 9, .. };
    let excess = wcomp::ComponentVal { ty: wcomp::U64, bits: 65537, .. };
    let write = "[method]output-stream.write";
    let zeroes = "[method]output-stream.write-zeroes";
    let blocking = "[method]output-stream.blocking-write-zeroes-and-flush";
    call(write, [stream, data], trap);
    call("[method]output-stream.check-write", [stream], ok);
    let permit = inst.children[result.first].bits;
    check(permit >= 9 && permit <= 65536, "check-write permit");
    call(zeroes, [stream, excess], trap);
    call(write, [stream, data], ok);
    call(zeroes, [stream, wcomp::ComponentVal { ty: wcomp::U64, bits: permit-8, .. }], trap);
    call(blocking, [stream, wcomp::ComponentVal { ty: wcomp::U64, bits: 70000, .. }], ok);
    call(blocking, [stream, wcomp::ComponentVal { ty: wcomp::U64, bits: 0xffffffffffffffff, .. }], wcomp::ComponentErrorKind.LimitExceeded);
    call(write, [stream, data], trap);
}
