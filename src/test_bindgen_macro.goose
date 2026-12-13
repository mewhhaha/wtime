// Test protocol for the original Rust proc_macro consumer. Keep arbitrary
// inline WIT separate from file input and send paths before the source.
import std;
import os;
import bindgen.api;
import component.wit_path;

fn main() {
    let a = args();
    if a.len != 10 { exit(2); }
    let opts = wbind::Options {
        prefix: a[3], world: a[5], selected: a[4] == "true",
        async_exports: a[6] == "true", async_imports: a[7] == "true",
        guest: a[8] == "true", serde: a[9] == "true",
    };
    var files = wcomp::WitPaths {};
    var code: u8[>..] = [];
    var err: u8[>..] = [];
    if a[1] == "inline" { wbind::generate_bindings(a[2], opts, code, err); }
    else { wbind::generate_bindings_from_path(a[2], opts, code, files, err); }
    if err.len > 0 { write_stderr(err); exit(1); }
    for i in files.items.len {
        write_stdout(wcomp::wit_path_at(files, i));
        write_stdout("\x00");
    }
    write_stdout(code);
}
