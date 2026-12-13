import std;
import os;
import component.wit;
import component.wit_path;
import bindgen.codegen;
import bindgen.world;
import bindgen.guest;

let USAGE = "Usage: wtime-bindgen <input.wit | wit-dir> [OPTIONS]\n\nOptions:\n  -o, --output <output.rs>       Write generated Rust code to <output.rs> (default: stdout)\n  --world <name>                 Target a specific WIT world\n  --guest                        Generate guest-side wasm32 Rust bindings instead of host bindings\n  --async-exports                Emit async wrapper methods for all exported functions\n  --async-imports                Emit AsyncHost traits and add_to_linker_async for all imports\n  --derive-serde                 Derive serde::Serialize and serde::Deserialize on eligible types\n  --module-prefix <path>         Override runtime crate path (default: wtime_component_host)\n  -h, --help                     Print this help message\n  -V, --version                  Print version information\n";

fn fail(message: const u8[:], usage: bool = false) {
    write_stderr("error: ");
    write_stderr(message);
    write_stderr("\n");
    if usage { write_stderr("\n"); write_stderr(USAGE); exit(2); }
    exit(1);
}

fn main() {
    let argv = args();
    var opts = wbind::Options {};
    var input: i64 = -1;
    var output: i64 = -1;
    var goose = false;
    var msg: u8[>..] = [];
    var i: i64 = 1;
    while i < argv.len {
        let a = argv[i];
        i += 1;
        if a == "--help" || a == "-h" { write_stdout(USAGE); exit(0); }
        else if a == "--version" || a == "-V" { write_stdout("wtime-bindgen 0.15.0\n"); exit(0); }
        else if a == "--async-exports" { opts.async_exports = true; }
        else if a == "--async-imports" { opts.async_imports = true; }
        else if a == "--derive-serde" { opts.serde = true; }
        else if a == "--guest" { opts.guest = true; }
        else if a == "--world" {
            if i == argv.len { fail("missing world name after '--world'", true); }
            opts.world = argv[i];
            opts.selected = true;
            i += 1;
        } else if a == "--module-prefix" {
            if i == argv.len { fail("missing path after '--module-prefix'", true); }
            let p = argv[i];
            var left: i64 = 0;
            var right = p.len;
            while left < right && p[left] <= 32 { left += 1; }
            while right > left && p[right - 1] <= 32 { right -= 1; }
            opts.prefix = p[left..right];
            i += 1;
        } else if a == "-o" || a == "--output" {
            if i == argv.len { format(msg, "missing path argument after '", a, "'"); fail(msg, true); }
            output = i;
            i += 1;
        } else if a == "--lang" && i < argv.len && (argv[i] == "goose" || argv[i] == "rust") {
            goose = argv[i] == "goose";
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
    var src: u8[>..] = [];
    if !wcomp::wit_read_path(path, src) {
        format(msg, "WIT parse error: WitParse: failed to read WIT path '", path, "': No such file or directory (os error 2)");
        fail(msg);
    }
    var doc = wcomp::WitDoc {};
    let ok, err = wcomp::wit_parse(src, doc);
    if !ok { format(msg, "WIT parse error: WitParse: ", err); fail(msg); }
    var out: u8[>..] = [];
    if goose { wbind::generate_goose_bindings(doc, out); }
    else {
        var order: i64[>..] = [];
        wbind::select_worlds(doc, opts, order, msg);
        if msg.len != 0 { fail(msg); }
        if opts.guest { wbind::generate_guest(doc, opts, order, out, msg); }
        else { wbind::generate_host(doc, opts, order, out, msg); }
    }
    if msg.len != 0 { fail(msg); }
    if output == -1 { write_stdout(out); }
    else if !write_file(argv[output], out) {
        format(msg, "failed to write '", argv[output], "': ");
        if is_dir(argv[output]) { msg.append("Is a directory (os error 21)"); }
        else { msg.append("No such file or directory (os error 2)"); }
        fail(msg);
    }
}
