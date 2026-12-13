namespace wbind;

import std;
import component.wit;
import component.wit_path;
import bindgen.types;
import bindgen.world;
import bindgen.guest;

// Callers may reuse the same parsed document for different worlds or targets.
fn generate_bindings_from_doc(doc: const wcomp::WitDoc&, opts: Options, out: u8[>..]&, err: u8[>..]&) {
    out.clear();
    err.clear();
    var order: i64[>..] = [];
    select_worlds(doc, opts, order, err);
    if err.len > 0 { return; }
    if opts.guest { generate_guest(doc, opts, order, out, err); }
    else { generate_host(doc, opts, order, out, err); }
    if err.len > 0 { out.clear(); }
}

fn generate_bindings(src: const u8[:], opts: Options, out: u8[>..]&, err: u8[>..]&) {
    var doc = wcomp::WitDoc {};
    let ok, message = wcomp::wit_parse(src, doc);
    if !ok {
        out.clear();
        err.clear();
        format(err, "WIT parse error: WitParse: ", message);
        return;
    }
    generate_bindings_from_doc(doc, opts, out, err);
}

fn generate_bindings_from_path(path: const u8[:], opts: Options, code: u8[>..]&, source_files: wcomp::WitPaths&, err: u8[>..]&) {
    code.clear();
    source_files.bytes.clear();
    source_files.items.clear();
    err.clear();
    var src: u8[>..] = [];
    wcomp::wit_read_path(path, src, source_files, err);
    if err.len == 0 { generate_bindings(src, opts, code, err); }
    if err.len > 0 {
        source_files.bytes.clear();
        source_files.items.clear();
    }
}
