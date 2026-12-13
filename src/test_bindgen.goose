// Port of wtime-bindgen's Rust 2024 identifier and resource method cases.
import std;
import os;
import bindgen.ident;
import component.wit;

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
