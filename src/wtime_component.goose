import std;
import os;
import types.error;
import types.features;
import decode.module;
import decode.decoder;
import validate.validator;
import component.wit;
import component.binary;

fn main() {
    let argv = args();
    let usage = "Usage: wtime-component check|inspect FILE.wasm|FILE.wit\n";
    if argv.len == 2 && (argv[1] == "--help" || argv[1] == "-h") {
        write_stdout(usage);
        return;
    }
    if argv.len != 3 || (argv[1] != "check" && argv[1] != "inspect") {
        write_stderr(usage);
        exit(2);
    }
    let cmd = argv[1];
    var raw: u8[>..] = [];
    if !read_file(argv[2], raw) {
        write_stderr("wtime-component: failed to read file\n");
        exit(1);
    }
    if ends_with(argv[2], ".wit") {
        var doc = wcomp::WitDoc {};
        let ok, err = wcomp::wit_parse(raw, doc);
        if !ok {
            var msg: u8[>..] = [];
            format(msg, "wtime-component: WIT parse error: ", err, "\n");
            write_stderr(msg);
            exit(2);
        }
        var out: u8[>..] = [];
        if cmd == "check" {
            out.append("valid wit\n");
        } else {
            if doc.has_package {
                format(out, "package ", wcomp::wit_str(doc, doc.package_name), "\n");
            }
            format(out, "interfaces=", doc.interfaces.len, " worlds=", doc.worlds.len, " types=", doc.typedefs.len, " funcs=", doc.funcs.len, "\n");
        }
        write_stdout(out);
        exit(0);
    }
    if wcomp::is_component_binary(raw) {
        var comp = wcomp::Component {};
        let e = wcomp::decode_and_validate(raw, comp);
        if !wtype::err_is_ok(e) {
            var msg: u8[>..] = [];
            msg.append("wtime-component: ");
            wtype::format_error(msg, e);
            msg.push('\n');
            write_stderr(msg);
            exit(2);
        }
        var out: u8[>..] = [];
        if cmd == "check" {
            out.append("valid component\n");
        } else {
            format(out, "component: sections=", comp.section_count, " core_modules=", comp.core_modules.len,
                " imports=", comp.import_count, " exports=", comp.export_count, "\n");
        }
        write_stdout(out);
        exit(0);
    }
    // Core Wasm module
    let f = wtype::features_all_phase3_core();
    let lim = wtype::limits_default();
    var m = wdec::Module {};
    let ed = wdec::decode_module(raw, f, lim, m);
    if !wtype::err_is_ok(ed) {
        var msg: u8[>..] = [];
        msg.append("wtime-component: ");
        wtype::format_error(msg, ed);
        msg.push('\n');
        write_stderr(msg);
        exit(2);
    }
    let ev = wval::validate_module(m, f, lim);
    if !wtype::err_is_ok(ev) {
        var msg: u8[>..] = [];
        msg.append("wtime-component: ");
        wtype::format_error(msg, ev);
        msg.push('\n');
        write_stderr(msg);
        exit(2);
    }
    var out: u8[>..] = [];
    if cmd == "check" { out.append("valid core module\n"); }
    else {
        format(out, "core module: funcs=", wdec::mod_total_funcs(m), " imports=", m.imports.len, " exports=", m.exports.len, "\n");
    }
    write_stdout(out);
}
