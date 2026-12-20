// Canonical ABI scenarios from the Rust v0.15.0 component host tests.
// Resolve the core runtime before the WASI Store and component linker.
// Starting at wasi.store_machine makes goosew revisit their dependencies.
import runtime.exec;
import runtime.store;
import wasi.store_machine;
import std;
import types.error;
import types.types;
import dictionary;
import component.reader;
import os;
import types.features;
import binary;
import decode.module;
import component.linker;
import component.resource;
import component.canonical;
import component.indirect;
import component.strings;
import component.validation_canon;
import component.instance;
import component.error;
import component.binary;
import component.native;
import wasi.store_component;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print("canonical ABI: ", label); exit(1); }
}

fn success(e: wcomp::ComponentError) {
    if e.kind != wcomp::ComponentErrorKind.None { print(e.kind, " ", e.message); exit(1); }
}

fn scalar(ty: i64, n: u64) -> wcomp::ComponentVal {
    return wcomp::ComponentVal { ty: ty, bits: n, .. };
}

fn text(inst: wcomp::ComponentInstance&, value: const u8[:]) -> wcomp::ComponentVal {
    let pos = inst.bytes.len;
    inst.bytes.append(value);
    return wcomp::ComponentVal { ty: wcomp::STRING, bits: pos as u64, length: value.len, .. };
}

fn group(inst: wcomp::ComponentInstance&, ty: i64, fields: const wcomp::ComponentVal[:]) -> wcomp::ComponentVal {
    let pos = inst.children.len;
    inst.children.append(fields);
    return wcomp::ComponentVal { ty: ty, length: fields.len, first: pos, .. };
}

fn field(inst: const wcomp::ComponentInstance&, ty: i64, i: i64) -> i64 {
    return inst.bindings.fields[inst.bindings.types[ty-128].first+i].ty;
}

recursive fn equal(inst: const wcomp::ComponentInstance&, a: wcomp::ComponentVal, b: wcomp::ComponentVal) -> bool {
    if a.ty != b.ty || a.length != b.length { return false; }
    if a.ty == wcomp::STRING { return wcomp::byte_contents(inst, a) == wcomp::byte_contents(inst, b); }
    if a.bits != b.bits || (a.first < 0) != (b.first < 0) { return false; }
    if a.first < 0 { return true; }
    let count = if wcomp::discriminants(inst.bindings, a.ty) > 0 { 1 } else { a.length };
    for i in count {
        if !equal(inst, inst.children[a.first+i], inst.children[b.first+i]) { return false; }
    }
    return true;
}

fn transform_type(l: wcomp::ComponentLinker&) -> i64 {
    fn define(tag: u8, names: const u8[:][:], types: const i64[:]) -> i64 {
        let start = l.fields.len;
        for i in types.len {
            let name = wcomp::save_name(l, names[i]);
            l.fields.push(wcomp::TypeField { name: name, ty: types[i] });
        }
        return wcomp::intern_type(l, wcomp::RuntimeType { tag: tag, first: start, end: l.fields.len, .. });
    }
    let list = define(0x70, [""], [wcomp::U32]);
    let cases = define(0x71, ["none-err","code","ratio"], [0,wcomp::U32,wcomp::F64]);
    let status = define(0x6a, ["",""], [wcomp::STRING,cases]);
    let flags = define(0x6e, ["a","b","c"], [0,0,0]);
    let colors = define(0x6d, ["alpha","beta","gamma"], [0,0,0]);
    let opt = define(0x6b, [""], [wcomp::U64]);
    let pair = define(0x6f, ["",""], [wcomp::U16,colors]);
    return define(0x72, ["sum","tags","status","flags","opt","pair"], [wcomp::U64,list,status,flags,opt,pair]);
}

fn transform(inst: wcomp::ComponentInstance&, rec: i64, inputs: const wcomp::ComponentVal[:]) -> wcomp::ComponentVal {
    var sum: u64 = 0;
    var tags: wcomp::ComponentVal[..20] = [];
    for v in inputs {
        check(v.ty == wcomp::U32, "transform argument type");
        sum += v.bits;
        if v.bits % 5 == 0 { tags.push(v); }
    }
    let list = group(inst, field(inst, rec, 1), tags);
    let status_ty = field(inst, rec, 2);
    var status = wcomp::ComponentVal {};
    if sum % 2 == 0 {
        var label: u8[..32] = "";
        format(label, "even:", sum);
        status = wcomp::variant_value(inst, status_ty, 0, text(inst, label));
    } else {
        let ratio = wcomp::variant_value(inst, field(inst, status_ty, 1), 2, scalar(wcomp::F64, binary::bits_of_f64((sum as f64)/2.0)));
        status = wcomp::variant_value(inst, status_ty, 1, ratio);
    }
    let option = wcomp::variant_value(inst, field(inst, rec, 4), 1, scalar(wcomp::U64, 999));
    let pair_ty = field(inst, rec, 5);
    let pair = group(inst, pair_ty, [scalar(wcomp::U16, 7), scalar(field(inst, pair_ty, 1), 2)]);
    return group(inst, rec, [scalar(wcomp::U64, sum), list, status, scalar(field(inst, rec, 3), 5), option, pair]);
}

fn nested(inst: wcomp::ComponentInstance&) -> wcomp::ComponentVal {
    let id, e = wcomp::get_func(inst, "echo-nested");
    success(e);
    let rec = field(inst, inst.bindings.funcs[id].signature, 0);
    let list = field(inst, rec, 2);
    let entry = field(inst, list, 0);
    let number = wcomp::variant_value(inst, entry, 1, scalar(wcomp::U64, 0xdeadbeefcafe1234));
    let label = wcomp::variant_value(inst, entry, 2, text(inst, "nested 🚀"));
    let items = group(inst, list, [scalar(entry, 0), number, label]);
    let opt = field(inst, rec, 3);
    let meta = group(inst, field(inst, opt, 0), [scalar(wcomp::U32, 200), text(inst, "ok-meta")]);
    let some = wcomp::variant_value(inst, opt, 1, meta);
    return group(inst, rec, [text(inst, "python-js-go"), scalar(field(inst, rec, 1), 5), items, some,
        text(inst, "one"), text(inst, "two"), text(inst, "three"), text(inst, "four")]);
}

// Share the no-import adapter across calls so the bootstrap compiler
// only needs one specialization of the component dispatch machinery.
fn unexpected(event: wcomp::ComponentHostCall, params: const wcomp::ComponentVal[:],
    out: wcomp::ComponentVal&) -> wcomp::ComponentError {
    return wcomp::link_error("unexpected import");
}

fn exercise(eng: wrt::Engine&, l: wcomp::ComponentLinker&, raw: const u8[:], test: const u8[:], rec: i64, native: bool) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var bindings = wcomp::ComponentLinker {};
    var resources = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: resources, .. };
    var limits = wcomp::ComponentLimits {};
    if starts_with(test, "rollback-") { limits.max_string_bytes = 4; }
    var e = wcomp::ComponentError {};
    var c = wcomp::Component {};
    var imports = wcomp::ComponentLinker {};
    var plan = wcomp::ComponentPre { component: c, host: imports, limits: limits, .. };
    if native {
        var msg: u8[>..] = [];
        check(wwasi::load_trusted_component(eng,raw,wrt::ExecutionLimits {},false,plan,msg),msg);
        e = wcomp::prelink_component(eng,l,plan);
        if e.kind == wcomp::ComponentErrorKind.None {
            e = wcomp::instantiate_prepared(eng,s,plan,inst, unexpected);
        }
    } else {
        e = wcomp::instantiate_component(eng, s, l, raw, inst, limits, unexpected);
    }
    if starts_with(test, "bad-") {
        check(e.kind == wcomp::ComponentErrorKind.Validation, test);
        if native { wcomp::release_native(inst); }
        return;
    }
    success(e);
    if native { check(inst.native_modules.len > 0, "missing native instance"); }
    var calls: i64 = 0;
    var leave_traps: i64 = 0;
    let none: wcomp::ComponentVal[0] = [];
    fn call(name: const u8[:], inputs: const wcomp::ComponentVal[:], blocked: bool = false, iface: const u8[:] = "") -> wcomp::ComponentVal {
        var result = wcomp::ComponentVal {};
        let err = wcomp::call_interface(eng, s, inst, iface, name, inputs, result) { event, params, out =>
            calls += 1;
            if event.id == 1 { out = transform(inst, rec, params); }
            else if event.id == 4 {
                let rid = bindings.types[rec-128].resource;
                let handle, made = wcomp::new_host_own(resources, rid, rid, 55);
                success(made);
                out = scalar(rec, handle.table_id);
            } else { out = scalar(wcomp::U32, 100); }
            wcomp::ComponentError {}
        };
        if blocked && starts_with(test, "rollback-") {
            check(err.kind == wcomp::ComponentErrorKind.LimitExceeded, "oversized string");
        } else if blocked {
            check(err.kind == wcomp::ComponentErrorKind.CanonicalAbi, name);
            if test == "leave" {
                let message = "cannot leave component instance";
                if native {
                    let frame = if leave_traps == 0 { "func[1] `cabi_realloc`+" } else { "func[2] `post_ret`+" };
                    check(wcomp::component_display_text(err.message) == message &&
                        find(err.message,"\nwasm backtrace:\n    0: module[1]+") >= 0 &&
                        find(err.message,frame) >= 0, err.message);
                } else { check(err.message == message, name); }
                leave_traps += 1;
            }
        }
        else { success(err); }
        return result;
    }
    fn echo(name: const u8[:], val: wcomp::ComponentVal) {
        let v = call(name, [val]);
        check(equal(inst, val, v), name);
    }
    fn param(name: const u8[:]) -> i64 {
        let id, err = wcomp::get_func(inst, name);
        success(err);
        return field(inst, bindings.funcs[id].signature, 0);
    }
    fn u32val(n: u64) -> wcomp::ComponentVal { return scalar(wcomp::U32, n); }
    fn check_encoded(name: const u8[:], message: const u8[:], length: u32, bytes: const u8[:]) {
        echo(name, text(inst, message));
        // Core echo writes the pointer and encoded count to a fixed result area.
        let ptr, _ = wrt::mem_load_u32(s, 0, 512);
        let count, _ = wrt::mem_load_u32(s, 0, 516);
        check(count == length, "string length and compact tag");
        for i in bytes.len { check(wrt::mem_read_u8(s, 0, (ptr as u64)+(i as u64)) == bytes[i], "string wire encoding"); }
    }
    if test == "rollback-lift" {
        let own = call("mk", [u32val(77)]);
        let _ = call("go", [own, text(inst, "exceeds-4-bytes")], true);
        let id = bindings.types[own.ty-128].resource;
        let entry, lookup = wcomp::get_checked(resources, id, own.bits as u32);
        success(lookup);
        check(resources.handles.count == 1, "rollback to caller");
        let dropped = wcomp::drop_resource(eng, s, inst, entry.handle) { event, params, out =>
            let _ = event; let _ = params; let _ = out;
            wcomp::ComponentError {}
        };
        success(dropped);
        check(resources.handles.count == 0, "drop restored owner");
    } else if test == "rollback-lower" {
        let _ = call("tr", none, true);
        check(calls == 1, "host sink ran");
        let saved = call("gt", none);
        check(resources.handles.count == 1 && resources.handles.contains(saved.bits as u32), "rollback to guest");
        let _ = call("dr", none);
        check(resources.handles.count == 0, "guest drop after rollback");
    } else if test == "strings" {
        for msg in ["", "hello native AOT!", "🦀 日本語 café 🚀"] {
            for name in ["echo-utf8", "echo-utf16", "echo-latin1"] { echo(name, text(inst, msg)); }
        }
        check(call("pr-count", none).bits == 6, "post-return");
        check_encoded("echo-latin1", "café", 4, [99,97,102,233]);
        check_encoded("echo-latin1", "🚀", 0x80000002, [61,216,128,222]);
        check_encoded("echo-utf16", "é🚀", 3, [233,0,61,216,128,222]);
        let compact = wcomp::CanonOptions { encoding: 2, memory: 0, .. };
        let _, misaligned = wcomp::lift_text(inst, s, compact, 513, 3);
        if native { check(misaligned.kind == wcomp::ComponentErrorKind.CanonicalAbi, "misaligned compact string"); }
        else { success(misaligned); }
        let _, odd = wcomp::lift_text(inst, s, compact, 513, 0x80000001);
        check(odd.kind == wcomp::ComponentErrorKind.CanonicalAbi, "misaligned compact UTF-16");
        let _ = wrt::mem_store_u16(s, 0, 512, 0xd800);
        let _, bad = wcomp::lift_text(inst, s, compact, 512, 0x80000001);
        check(bad.kind == wcomp::ComponentErrorKind.CanonicalAbi, "truncated surrogate");
    } else if test == "primitive" {
        check(call("nan32", [scalar(wcomp::F32, 0x3f800000)]).bits == 0x7fc00000, "canonical NaN");
        let result = call("mix", [scalar(wcomp::BOOL, 1), scalar(wcomp::S8, 251), scalar(wcomp::U8, 10),
            scalar(wcomp::S16, 65516), scalar(wcomp::U16, 30), scalar(wcomp::S32, 0xffffffd8), u32val(50),
            scalar(wcomp::S64, 1000000), scalar(wcomp::U64, 2000000), scalar(wcomp::F64, binary::bits_of_f64(42.9)),
            scalar(wcomp::CHAR, 65)]);
        check(result.ty == wcomp::S64 && result.bits == 3000133, "primitive mix");
        let _ = call("bad-char", none, true);
    } else if test == "typed" {
        fn lookup(name: const u8[:], types: const i64[:], result: i64, valid: bool, interface: const u8[:] = "") {
            let id, error = wcomp::get_typed_func(inst, name, types, result, interface);
            check((id >= 0) == valid && (error.kind == wcomp::ComponentErrorKind.None) == valid, name);
        }
        let unit: i64[0] = [];
        lookup("noop", unit, 0, true);
        lookup("noop", [wcomp::U32], 0, false);
        lookup("noop", unit, wcomp::U32, false);
        lookup("div-res", [wcomp::U32,wcomp::S64], wcomp::U32, false);
        lookup("echo-str", [wcomp::STRING], wcomp::STRING, true);
        lookup("echo-str", [wcomp::U32], wcomp::STRING, false);
        lookup("echo-str", [wcomp::STRING], wcomp::U32, false);
        lookup("mix8", [wcomp::BOOL,wcomp::U8,wcomp::S8,wcomp::U16,wcomp::S16,wcomp::U32,wcomp::S64,wcomp::F64],
            wcomp::F64, true, "demo:typed/ops@0.1.0");
        let _ = call("noop", none);
        let sum = call("mix8", [scalar(wcomp::BOOL, 1), scalar(wcomp::U8, 10), scalar(wcomp::S8, 253),
            scalar(wcomp::U16, 300), scalar(wcomp::S16, 65436), u32val(42), scalar(wcomp::S64, 1000),
            scalar(wcomp::F64, binary::bits_of_f64(0.5))]);
        check(sum.ty == wcomp::F64 && sum.bits == binary::bits_of_f64(1250.5), "mix8");
        let other = call("mix8", [scalar(wcomp::BOOL, 0), scalar(wcomp::U8, 1), scalar(wcomp::S8, 2),
            scalar(wcomp::U16, 3), scalar(wcomp::S16, 4), u32val(5), scalar(wcomp::S64, 6),
            scalar(wcomp::F64, binary::bits_of_f64(7.0))], false, "demo:typed/ops@0.1.0");
        check(other.bits == binary::bits_of_f64(28.0), "interface mix8");
        echo("echo-char", scalar(wcomp::CHAR, 0x1f980));
        let _ = call("bad-char", none, true);
        echo("echo-str", text(inst, "hello zero-copy component"));
        echo("echo-str", text(inst, "second borrowed string 🚀"));
        check(call("pr-count", none).bits == 2, "string post-return");
        echo("echo-str", text(inst, "owned"));
        let src = "wtime-v0.4.0";
        var data = text(inst, src);
        data.ty = param("xor-bytes");
        let output = call("xor-bytes", [data]);
        check(output.length == src.len, "byte count");
        for i in src.len { check(wcomp::byte_contents(inst, output)[i] == (src[i] ^ 90), "byte xor"); }
        let opt = param("inc-opt");
        let some = call("inc-opt", [wcomp::variant_value(inst, opt, 1, u32val(32))]);
        check(some.bits == 1 && inst.children[some.first].bits == 42, "increment some");
        echo("inc-opt", scalar(opt, 0));
        let quotient = call("div-res", [u32val(84),u32val(2)]);
        check(quotient.bits == 0 && inst.children[quotient.first].bits == 42, "division");
        let failure = call("div-res", [u32val(10),u32val(0)]);
        check(failure.bits == 1 && wcomp::byte_contents(inst, inst.children[failure.first]) == "div0", "division by zero");
        let fields = [u32val(7), scalar(wcomp::S64, 0xffffffffffffff9d), text(inst, "tuple-ok")];
        let tuple = call("make-tuple", fields);
        check(equal(inst, tuple, group(inst, tuple.ty, fields)), "tuple result");
        for i in 2 { echo("unit-result", scalar(param("unit-result"), i as u64)); }
    } else if test == "second" {
        check(call("pr-count", none).bits == 0, "fresh store");
    } else if test == "compact" {
        let alignment: u64 = if native { 2 } else { 1 };
        check(call("take", [text(inst, "café")]).bits == alignment, "Latin-1 alignment");
        let _ = wrt::mem_write_slice(s, 0, 101, "abc");
        let _ = wrt::mem_write_slice(s, 0, 102, "abc");
        let opts = wcomp::CanonOptions { memory: 0, encoding: 2, .. };
        for j in 2 {
            let at = (16*j) as u64;
            let _ = wrt::mem_store_u32(s, 0, at, (101+j) as u32);
            let _ = wrt::mem_store_u32(s, 0, at+4, 3);
            let v, err = wcomp::lift_memory(inst, s, opts, wcomp::STRING, at, inst.limits.max_type_depth);
            if j == 0 && native {
                check(err.kind == wcomp::ComponentErrorKind.CanonicalAbi, "odd native compact pointer");
            } else {
                success(err);
                check(wcomp::byte_contents(inst, v) == (if j == 0 { "aab" } else { "abc" }), "compact pointer");
            }
        }
    } else if test == "nested" {
        echo("echo-utf16", text(inst, "Hello, café 🚀 日本語!"));
        echo("echo-latin1-utf16", text(inst, "café-naïve-résumé"));
        echo("echo-latin1-utf16", text(inst, "Hello, café 🚀 日本語!"));
        echo("echo-nested", nested(inst));
        check(call("realloc-count", none).bits >= 10, "nested realloc");
        check(call("post-count", none).bits == 4, "nested post-return");
    } else if test == "spilled" {
        var inputs: wcomp::ComponentVal[20] = [wcomp::ComponentVal {}; 20];
        for i in 20 { inputs[i] = scalar(wcomp::U32, (i+1) as u64); }
        for i in 2 {
            if i == 1 { inputs[0].bits = 22; }
            let actual = call("run-spilled", inputs);
            let want = transform(inst, rec, inputs);
            check(calls == i+1 && equal(inst, actual, want), "spilled result");
        }
    } else if test == "leave" {
        let zero = scalar(wcomp::U32, 0);
        let one = scalar(wcomp::U32, 1);
        check(call("echo-len", [text(inst, "hello")]).bits == 105, "initial ping");
        for i in 2 {
            let _ = call("set-modes", [if i == 0 { one } else { zero }, if i == 1 { one } else { zero }]);
            let _ = call("echo-len", [text(inst, "abc")], true);
            let _ = call("set-modes", [zero,zero]);
            check(call("echo-len", [text(inst, "ok")]).bits == 102, "ping after trap");
        }
        check(leave_traps == 2 && calls == 4, "forbidden callback ran");
    } else { exit(2); }
    if native {
        check(!inst.native_poll.waiting && inst.native_depth == 0, "retained native call");
        wcomp::release_native(inst);
    }
}

// Replay component_model.rs with the core allocator emitted by the original test.
// Its snapshot contains 2048 guest bytes followed by (kind, little-endian bits).
fn check_model(allocator: const u8[:], snapshot: const u8[:]) {
    var wasm: u8[>..] = [];
    var expected: u8[>..] = [];
    check(read_file(allocator, wasm) && read_file(snapshot, expected), "model inputs");
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_default());
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let module_id, ec = wrt::engine_compile_single(eng, wasm);
    check(wtype::err_is_ok(ec), "compile allocator");
    let id, ei = wrt::instantiate_module(eng, s, module_id);
    check(wtype::err_is_ok(ei), "instantiate allocator");
    let mem, m = wrt::store_instance_export(s, id, "memory");
    let alloc, a = wrt::store_instance_export(s, id, "cabi_realloc");
    check(m && a, "allocator exports");
    var opts = wcomp::CanonOptions { memory: mem.addr, realloc: alloc.addr, encoding: 0, .. };
    var l = wcomp::ComponentLinker {};
    var resources = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: l, resources: resources, .. };
    let depth = inst.limits.max_type_depth;

    fn define(tag: u8, types: const i64[:]) -> i64 {
        let start = l.fields.len;
        for ty in types { l.fields.push(wcomp::TypeField { ty: ty, .. }); }
        return wcomp::intern_type(l, wcomp::RuntimeType { tag: tag, first: start, end: l.fields.len, .. });
    }
    fn flags(n: i64) -> i64 {
        let types: i64[40] = [0; 40];
        return define(0x6e, types[..n]);
    }
    fn layout(ty: i64, size: i64, alignment: i64, kinds: const wtype::ValKind[:]) {
        let abi = wcomp::abi_layout(l, ty);
        check(abi.size == size && abi.alignment == alignment && abi.flat == kinds.len, "layout");
        var flat: wtype::ValType[>..] = [];
        check(wcomp::flat_params(l, ty, flat, depth) && flat.len == kinds.len, "flat width");
        for i in kinds.len { check(flat[i].kind == kinds[i], "flat kind"); }
    }
    let i = wtype::ValKind.I32;
    let j = wtype::ValKind.I64;
    layout(define(0x72, [wcomp::U8,wcomp::U64,wcomp::U16]), 24, 8, [i,j,i]);
    layout(define(0x71, [wcomp::F32,wcomp::U64,0]), 16, 8, [i,j]);
    layout(flags(3), 1, 1, [i]);
    layout(flags(12), 2, 2, [i]);
    layout(flags(25), 4, 4, [i]);
    let wide = flags(40);
    layout(wide, 8, 4, [i,i]);

    fn roundtrip(value: wcomp::ComponentVal) {
        let ty = value.ty;
        var flat: wtype::Value[>..] = [];
        flat.resize(wcomp::abi_layout(l, ty).flat, wtype::Value {});
        if ty == wcomp::STRING {
            for k in flat.len { flat[k] = wtype::val_u32(0); }
        } else {
            // Operate on the fields directly, before the 16-slot call boundary.
            success(wcomp::init_flat(l, l.types[ty-128], flat, depth));
        }
        success(wcomp::lower_flat(eng, s, inst, opts, ty, value, flat, depth, unexpected));
        let copy, e = wcomp::lift_flat(inst, s, opts, ty, flat, 0, depth);
        success(e);
        check(equal(inst, value, copy), "flat round trip");
        if ty == wcomp::STRING { return; }
        check(flat.len == 30 && expected.len == 2048+9*flat.len, "snapshot length");
        for k in flat.len {
            let at = 2048+9*k;
            let tag: u8 = if flat[k].kind == i { 0 } else if flat[k].kind == j { 1 }
                else if flat[k].kind == wtype::ValKind.F32 { 2 } else { 3 };
            if expected[at] != tag || binary::u64le(expected, at+1) != flat[k].lo {
                print("slot ", k, " kind ", tag, " bits ", flat[k].lo);
                exit(1);
            }
        }
    }
    for encoding in 3 {
        opts.encoding = encoding;
        for sample in ["", "hello world", "café naïve", "rust 🦀 wasm 🚀"] {
            roundtrip(text(inst, sample));
        }
    }
    opts.encoding = 0;
    let nums = define(0x70, [wcomp::U32]);
    let pair = define(0x6f, [wcomp::U8,wcomp::STRING]);
    let color = define(0x6d, [0,0,0]);
    let opt = define(0x6b, [wcomp::U64]);
    let res = define(0x6a, [wcomp::STRING,wcomp::U32]);
    let cases = define(0x71, [0,wcomp::F32,wcomp::STRING,wcomp::U64]);
    let rec = define(0x72, [wcomp::BOOL,wcomp::S8,wcomp::U8,wcomp::S16,wcomp::U16,wcomp::S32,wcomp::U32,
        wcomp::S64,wcomp::U64,wcomp::F32,wcomp::F64,wcomp::CHAR,wcomp::STRING,nums,pair,color,wide,opt,res,cases]);
    fn word(bits: u64) -> wcomp::ComponentVal { return scalar(wcomp::U32, bits); }
    let fields = [
        scalar(wcomp::BOOL,1),scalar(wcomp::S8,214),scalar(wcomp::U8,200),scalar(wcomp::S16,64302),
        scalar(wcomp::U16,60000),scalar(wcomp::S32,4294867296),word(3000000000),
        scalar(wcomp::S64,0xfffffffde78ee600),scalar(wcomp::U64,18000000000),
        scalar(wcomp::F32,binary::bits_of_f32(3.5)),scalar(wcomp::F64,binary::bits_of_f64(-123.75)),
        scalar(wcomp::CHAR,0x3bb),text(inst,"component-model"),
        group(inst,nums,[word(10),word(20),word(30)]),
        group(inst,pair,[scalar(wcomp::U8,7),text(inst,"ok")]),scalar(color,2),
        group(inst,wide,[word(0xdeadbeef),word(0xa5)]),
        wcomp::variant_value(inst,opt,1,scalar(wcomp::U64,999)),
        wcomp::variant_value(inst,res,0,text(inst,"yay")),
        wcomp::variant_value(inst,cases,2,text(inst,"inside"))
    ];
    let record = group(inst, rec, fields);
    success(wcomp::store_value(eng, s, inst, opts, 64, record, depth, unexpected));
    let loaded, err = wcomp::lift_memory(inst, s, opts, rec, 64, depth);
    success(err);
    check(equal(inst, loaded, record), "record in guest memory");
    roundtrip(record);
    for k in 2048 {
        if wrt::mem_read_u8(s, mem.addr, k as u64) != expected[k] { print("guest byte ", k); exit(1); }
    }
    // Invalid inputs from the two component_model.rs rejection tests.
    fn reject(ty: i64, lo: u32, hi: u32 = 0, encoding: i64 = 0) {
        var option = opts;
        option.encoding = encoding;
        let values = [wtype::val_u32(lo), wtype::val_u32(hi)];
        let _, e = wcomp::lift_flat(inst, s, option, ty, values, 0, depth);
        check(e.kind == wcomp::ComponentErrorKind.CanonicalAbi, "invalid flat input accepted");
    }
    fn reject_memory(ty: i64, ptr: u64) {
        let _, e = wcomp::lift_memory(inst, s, opts, ty, ptr, depth);
        check(e.kind == wcomp::ComponentErrorKind.CanonicalAbi, "invalid memory input accepted");
    }
    let _ = wrt::mem_write_slice(s, mem.addr, 16, "\xff\xfe\xfd");
    let _ = wrt::mem_store_u16(s, mem.addr, 32, 0xd800);
    reject(wcomp::STRING, 16, 3);
    reject(wcomp::STRING, 32, 1, 1);
    reject(wcomp::STRING, 33, 1, 1);
    reject(wcomp::CHAR, 0xd800);
    reject(wcomp::CHAR, 0x110000);
    reject(define(0x6b, [wcomp::U32]), 2);
    reject(define(0x6d, [0,0]), 3);
    reject_memory(wcomp::U64, 3);
    let _ = wrt::mem_store_u32(s, mem.addr, 0, 0xefbeadde);
    reject(nums, 0xfffffffc, 2);
    inst.limits.max_list_elements = 4294967295;
    reject(nums, 0, 0x40000001);
    reject(wcomp::STRING, 0xfffffffc, 8);
    reject(wcomp::STRING, 0xfffffffe, 4, 1);
    reject_memory(define(0x72, [wcomp::U32,wcomp::U32]), 0xfffffffc);
    reject_memory(wide, 0xfffffffc);

    // Make the bump allocator return the same near-end pointer as the
    // original host stub. A rejected write must preserve the marker at 0.
    s.globals[wrt::store_inst_global(s, id, 0)].val = wtype::val_u32(0xfffffffc);
    let list = group(inst, nums, [word(1),word(2)]);
    var slots = [wtype::val_u32(0), wtype::val_u32(0)];
    let bad = wcomp::lower_flat(eng, s, inst, opts, nums, list, slots, depth, unexpected);
    let marker, _ = wrt::mem_load_u32(s, mem.addr, 0);
    check(bad.kind == wcomp::ComponentErrorKind.CanonicalAbi && marker == 0xefbeadde, "allocator wraparound");
    print("matched recorded memory, 30 typed slots and 15 rejected inputs");
}

fn main() {
    let argv = args();
    if argv.len == 4 && argv[1] == "--model" { check_model(argv[2], argv[3]); return; }
    let native = argv.len > 2 && argv[1] == "--allow-precompiled";
    let at = if native { 2 } else { 1 };
    for test in ["spilled","strings","compact","nested","leave","primitive","typed","bad-lift","bad-post","bad-alloc","bad-lower","rollback-lift","rollback-lower"] {
        if argv.len == at+2 && argv[at+1] != test { continue; }
        var pool = wdec::Module {};
        var eng = wrt::Engine { pool: pool, .. };
        let _ = wrt::engine_init(eng, wtype::config_all_phase3());
        var l = wcomp::ComponentLinker {};
        var path: u8[>..] = [];
        format(path, argv[at], "/", test, if native { ".cwasm" } else { ".wasm" });
        var raw: u8[>..] = [];
        check(read_file(path, raw), test);
        var rec: i64 = 0;
        if test == "spilled" {
            rec = transform_type(l);
            let params: i64[20] = [wcomp::U32; 20];
            success(wcomp::linker_func(l, 0, "host-transform", params, rec, 1));
        } else if test == "rollback-lower" {
            let resource = wcomp::fresh_resource_type_id();
            success(wcomp::linker_resource(l, 0, "r", resource));
            rec = wcomp::handle_type(l, resource, true);
            let unit: i64[0] = [];
            success(wcomp::linker_func(l, 0, "mk", unit, rec, 4));
            success(wcomp::linker_func(l, 0, "sink", [rec,wcomp::STRING], 0, 5));
        } else if test == "bad-lower" {
            let params: i64[0] = [];
            success(wcomp::linker_func(l, 0, "get-str", params, wcomp::STRING, 3));
        } else if test == "leave" {
            let params: i64[0] = [];
            success(wcomp::linker_func(l, 0, "ping", params, wcomp::U32, 2));
        }
        exercise(eng, l, raw, test, rec, native);
        if test == "strings" { exercise(eng, l, raw, "second", 0, native); }
        print("passed ", test);
    }
}
