namespace wbind;

import std;
import component.wit;
import component.wit_path;
import bindgen.types;
import bindgen.world;
import bindgen.guest;

// Rust str::trim uses Unicode White_Space. Keep embedded bytes unchanged,
// including control characters outside that set.
fn trimmed_prefix(p: const u8[:]) -> const u8[:] {
    var start = p.len;
    var end = p.len;
    var i: i64 = 0;
    while i < p.len {
        let c = p[i];
        if c == 32 || (c >= 9 && c <= 13) { i += 1; continue; }
        if c == 0xc2 && i+1 < p.len && (p[i+1] == 0x85 || p[i+1] == 0xa0) {
            i += 2;
            continue;
        }
        if c >= 0xe1 && c <= 0xe3 && i+2 < p.len {
            let b = p[i+1];
            let d = p[i+2];
            if (c == 0xe1 && b == 0x9a && d == 0x80) ||
               (c == 0xe2 && b == 0x80 && ((d >= 0x80 && d <= 0x8a) || d == 0xa8 || d == 0xa9 || d == 0xaf)) ||
               (c == 0xe2 && b == 0x81 && d == 0x9f) ||
               (c == 0xe3 && b == 0x80 && d == 0x80) {
                i += 3;
                continue;
            }
        }
        if start == p.len { start = i; }
        i += 1;
        end = i;
    }
    return p[start..end];
}

// Callers may reuse the same parsed document for different worlds or targets.
fn generate_bindings_from_doc(doc: const wcomp::WitDoc&, options: Options, out: u8[>..]&, err: u8[>..]&) {
    out.clear();
    err.clear();
    var opts = options;
    if !opts.guest { opts.prefix = trimmed_prefix(options.prefix); }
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
    var doc = wcomp::WitDoc {};
    wcomp::wit_parse_path(path, doc, source_files, err);
    if err.len == 0 { generate_bindings_from_doc(doc, opts, code, err); }
    if err.len > 0 {
        source_files.bytes.clear();
        source_files.items.clear();
        source_files.sources.clear();
    }
}
