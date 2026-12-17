import std;
import os;
import types.error;
import component.reader;
import component.sections;
import component.validation;
import component.binary;
import component.encode;

fn diagnostic(stage: const u8[:], e: const wtype::Error&) {
    var msg: u8[>..] = [];
    let kind = if e.kind == wtype::ErrorKind.ResourceLimit { "LimitExceeded" } else { wtype::error_kind_name(e.kind) };
    format(msg, stage, " ", kind, ": ", e.msg);
    if e.has_offset { format(msg, " at offset ", e.offset); }
    write_stdout(msg);
}

fn main() {
    let argv = args();
    var bytes: u8[>..] = [];
    if argv.len != 11 || !read_file(argv[1], bytes) { exit(2); }
    var limits = wcomp::ComponentLimits {};
    for i in 8 {
        let n, ok = parse_int(argv[i+2]);
        if !ok || n < 0 { exit(2); }
        if i == 0 { limits.max_nesting_depth = n; }
        if i == 1 { limits.max_sections = n; }
        if i == 2 { limits.max_items_per_section = n; }
        if i == 3 { limits.max_string_bytes = n; }
        if i == 4 { limits.max_list_elements = n; }
        if i == 5 { limits.max_component_bytes = n; }
        if i == 6 { limits.max_type_depth = n; }
        if i == 7 { limits.max_resource_handles = n; }
    }
    var c = wcomp::Component {};
    let d = wcomp::decode_component(bytes, c, limits);
    if !wtype::err_is_ok(d) { diagnostic("decode", d); return; }
    var encoded: u8[>..] = [];
    wcomp::encode_component(c, encoded);
    if !write_file(argv[10], encoded) { exit(3); }
    let v = wcomp::validate_component(c, limits);
    if !wtype::err_is_ok(v) { diagnostic("validate", v); return; }
    print("valid ", c.section_count);
}
