import std;
import os;
import component.wit;
import bindgen.codegen;

fn main() {
    let argv = args();
    if argv.len < 2 {
        write_stdout("usage: wtime-bindgen INPUT.wit [--lang goose|rust] [-o OUTPUT]\n");
        exit(0);
    }
    var in_path: u8[>..] = [];
    var out_path: u8[>..] = [];
    var lang: u8[>..] = [];
    lang.append("goose");

    var i: i64 = 1;
    while i < argv.len {
        let a = argv[i];
        if a == "--lang" && i + 1 < argv.len {
            lang.clear();
            lang.append(argv[i + 1]);
            i += 2;
        } else if a == "-o" && i + 1 < argv.len {
            out_path.clear();
            out_path.append(argv[i + 1]);
            i += 2;
        } else {
            if in_path.len == 0 { in_path.append(a); }
            i += 1;
        }
    }
    if in_path.len == 0 {
        write_stderr("wtime-bindgen: missing input .wit file\n");
        exit(1);
    }
    var src: u8[>..] = [];
    if !read_file(in_path, src) {
        write_stderr("wtime-bindgen: failed to read input file\n");
        exit(1);
    }
    var doc = wcomp::WitDoc {};
    let ok, err = wcomp::wit_parse(src, doc);
    if !ok {
        var msg: u8[>..] = [];
        format(msg, "wtime-bindgen: ", err, "\n");
        write_stderr(msg);
        exit(2);
    }
    var out: u8[>..] = [];
    if lang == "rust" {
        wbind::generate_rust_bindings(doc, out);
    } else {
        wbind::generate_goose_bindings(doc, out);
    }
    if out_path.len > 0 {
        if !write_file(out_path, out) {
            write_stderr("wtime-bindgen: failed to write output\n");
            exit(1);
        }
    } else {
        write_stdout(out);
    }
    exit(0);
}
