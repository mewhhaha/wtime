namespace wbind;

import std;
import component.wit;
import component.wit_path;
import bindgen.codegen;

fn generate_bindings_from_doc(doc: const wcomp::WitDoc&, out: u8[>..]&) {
    out.clear();
    generate_goose_bindings(doc, out);
}

fn generate_bindings(src: const u8[:], out: u8[>..]&, err: u8[>..]&) {
    err.clear();
    var doc = wcomp::WitDoc {};
    let ok, message = wcomp::wit_parse(src, doc);
    if !ok {
        out.clear();
        format(err, "WIT parse error: WitParse: ", message);
        return;
    }
    generate_bindings_from_doc(doc, out);
}

fn generate_bindings_from_path(path: const u8[:], code: u8[>..]&, source_files: wcomp::WitPaths&, err: u8[>..]&) {
    code.clear();
    err.clear();
    var doc = wcomp::WitDoc {};
    wcomp::wit_parse_path(path, doc, source_files, err);
    if err.len == 0 { generate_bindings_from_doc(doc, code); }
    if err.len > 0 {
        source_files.bytes.clear();
        source_files.items.clear();
        source_files.sources.clear();
    }
}
