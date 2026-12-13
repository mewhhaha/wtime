// Port of wtime-bindgen's Rust 2024 identifier and resource method cases.
import std;
import os;
import bindgen.ident;
import bindgen.api;
import component.wit;
import component.wit_path;

fn check(name: const u8[:], expected: const u8[:], style: wbind::IdentCase = wbind::IdentCase.Snake) {
    var actual: u8[>..] = [];
    wbind::rust_ident(actual, name, style);
    if actual != expected { print(name, " produced ", actual); exit(1); }
}

fn method(name: const u8[:], expected: const u8[:]) {
    var actual: u8[>..] = [];
    wbind::method_ident(actual, name);
    if actual != expected { print(name, " produced ", actual); exit(1); }
}

fn main() {
    check_wit();
    check_api();
    check("type", "r#type");
    check("match", "r#match");
    check("async", "r#async");
    check("gen", "r#gen");
    check("self", "self_");
    check("super", "super_");
    check("crate", "crate_");
    check("self", "Self_", wbind::IdentCase.Camel);
    check("http-response", "HttpResponse", wbind::IdentCase.Camel);
    check("read-write", "READ_WRITE", wbind::IdentCase.Flag);
    var actual: u8[>..] = [];
    wbind::module_ident(actual, "wasi:io/streams@0.2.0");
    if actual != "streams" { exit(1); }
    method("[constructor]pipe", "pipe_new");
    method("[method]pipe.read-next", "pipe_read_next");
    method("[static]pipe.open", "pipe_open");
}

fn check_api() {
    let src = "package acme:app; world app { export run: func() -> u32; }";
    var code: u8[>..] = [];
    var err: u8[>..] = [];
    var opts = wbind::Options {};
    wbind::generate_bindings(src, opts, code, err);
    if code.len == 0 || err.len > 0 { print(err); exit(1); }
    var doc = wcomp::WitDoc {};
    let ok, message = wcomp::wit_parse(src, doc);
    if !ok { print(message); exit(1); }
    var other: u8[>..] = [];
    wbind::generate_bindings_from_doc(doc, opts, other, err);
    if code != other || err.len > 0 { exit(1); }
    opts.guest = true;
    wbind::generate_bindings_from_doc(doc, opts, other, err);
    if other.len == 0 || other == code || err.len > 0 { exit(1); }
    opts.selected = true;
    opts.world = "missing";
    wbind::generate_bindings_from_doc(doc, opts, other, err);
    if other.len != 0 || err != "unknown WIT world 'missing' (available: app)" { exit(1); }

    let argv = args();
    if argv.len < 3 { exit(1); }
    var paths = wcomp::WitPaths {};
    wbind::generate_bindings_from_path(argv[1], wbind::Options {}, code, paths, err);
    if code.len == 0 || err.len > 0 || paths.items.len != argv.len-2 { print(err); exit(1); }
    for i in paths.items.len {
        let path = wcomp::wit_path_at(paths, i);
        if path != argv[i+2] { print("unexpected WIT input ", path); exit(1); }
    }
    wbind::generate_bindings_from_path(argv[2], opts, code, paths, err);
    if err.len == 0 || code.len != 0 || paths.items.len != 0 { exit(1); }
    wbind::generate_bindings_from_path(argv[2], wbind::Options {}, code, paths, err);
    if err.len > 0 || paths.items.len != 1 || wcomp::wit_path_at(paths, 0) != argv[2] { exit(1); }
}

fn check_wit() {
    var src: u8[>..] = [];
    src.append("package dep:common@0.2.0; interface shared { record id { value: u64 } }\n");
    src.append("package app:demo; world demo { use api.{key as token}; import api; ");
    src.append("import hook: interface { ping: func(); } export hook: interface { pong: func(); } export run: func(t: token); }\n");
    src.append("interface api { use dep:common/shared@0.2.0.{id as key}; resource channel { constructor(n: u32); read: func() -> u32; open: static async func(); } }");
    var d = wcomp::WitDoc {};
    let ok, err = wcomp::wit_parse(src, d);
    if !ok { print(err); exit(1); }
    let w = d.worlds[0];
    if w.imports_len != 2 || w.exports_len != 2 || d.world_uses[0].definition != 0 || d.uses[0].definition != 0 { exit(1); }
    if d.world_items[0].iface != 3 || d.world_items[1].iface != 1 || d.world_items[2].iface != 2 { exit(1); }
    let first = d.interfaces[3].funcs_start;
    let ctor = d.funcs[first];
    let read = d.funcs[first+1];
    let open = d.funcs[first+2];
    if wcomp::wit_str(d, ctor.name) != "[constructor]channel" || wcomp::wit_str(d, ctor.result_ty) != "channel" { exit(1); }
    if wcomp::wit_str(d, read.name) != "[method]channel.read" || read.params_len != 1 { exit(1); }
    if wcomp::wit_str(d, d.params[read.params_start].ty) != "borrow<channel>" { exit(1); }
    if wcomp::wit_str(d, open.name) != "[static]channel.open" || !open.asynchronous || open.params_len != 0 { exit(1); }
}
