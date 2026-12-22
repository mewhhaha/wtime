import std;
import os;
import wasi.tool_files;
import component.wit_path;
import bindgen.api;

let USAGE = "Usage: wtime-bindgen <input.wit | wit-dir> [OPTIONS]\n\nOptions:\n  -o, --output <output.goose>    Write Goose declarations (default: stdout)\n  --lang goose                   Select Goose output\n  -h, --help                     Print this help message\n  -V, --version                  Print version information\n";

fn fail(message: const u8[:], usage: bool = false) {
    write_stderr("error: ");
    write_stderr(message);
    write_stderr("\n");
    if usage { write_stderr("\n"); write_stderr(USAGE); exit(2); }
    exit(1);
}

fn main() {
    let argv = args();
    var input: i64 = -1;
    var output: i64 = -1;
    var msg: u8[>..] = [];
    var i: i64 = 1;
    while i < argv.len {
        let a = argv[i];
        i += 1;
        if a == "--help" || a == "-h" { write_stdout(USAGE); exit(0); }
        else if a == "--version" || a == "-V" { write_stdout("wtime-bindgen 0.18.32\n"); exit(0); }
        else if a == "-o" || a == "--output" {
            if i == argv.len { format(msg, "missing path argument after '", a, "'"); fail(msg, true); }
            output = i;
            i += 1;
        } else if a == "--lang" {
            if i == argv.len || argv[i] != "goose" { fail("expected --lang goose", true); }
            i += 1;
        } else if a.len > 0 && a[0] == '-' {
            format(msg, "unknown option '", a, "'");
            fail(msg, true);
        } else if input != -1 {
            format(msg, "unexpected extra positional argument '", a, "'");
            fail(msg, true);
        } else { input = i - 1; }
    }
    if input < 0 { fail("missing required <input.wit> file path", true); }
    let path = argv[input];
    var code: u8[>..] = [];
    var source_files = wcomp::WitPaths {};
    wbind::generate_bindings_from_path(path, code, source_files, msg);
    if msg.len != 0 { fail(msg); }
    if output == -1 { write_stdout(code); }
    else if !write_file(argv[output], code) {
        var detail: u8[>..] = [];
        wpath::file_error(argv[output],detail);
        format(msg, "failed to write '", argv[output], "': ",detail);
        fail(msg);
    }
}
