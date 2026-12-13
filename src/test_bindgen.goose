// Port of wtime-bindgen's Rust 2024 identifier and resource method cases.
import std;
import os;
import bindgen.ident;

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
