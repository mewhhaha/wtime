namespace wcomp;

import std;
import types.error;
import types.features;
import types.types;
import decode.reader;
import decode.module;
import decode.decoder;
import validate.validator;

// WebAssembly Component Model binary decoder & Canonical ABI helpers
// Header: 0x00 0x61 0x73 0x6d  0x0d 0x00 0x01 0x00

struct CompSection {
    id: u8 = 0,
    span: wtype::Span = wtype::Span {},
}

root struct Component {
    bytes: u8[>..] = [],
    sections: CompSection[>..] = [],
    core_modules: wtype::Span[>..] = [],
    import_count: i64 = 0,
    export_count: i64 = 0,
    canon_count: i64 = 0,
    alias_count: i64 = 0,
    type_count: i64 = 0,
    instance_count: i64 = 0,
    core_instance_count: i64 = 0,
}

fn is_component_binary(bytes: const u8[:]) -> bool {
    bytes.len >= 8
        && bytes[0] == 0x00 && bytes[1] == 0x61 && bytes[2] == 0x73 && bytes[3] == 0x6D
        && bytes[4] == 0x0D && bytes[5] == 0x00 && bytes[6] == 0x01 && bytes[7] == 0x00
}

fn decode_component(bytes: const u8[:], comp: Component&) -> wtype::Error {
    if !is_component_binary(bytes) {
        return wtype::err_at(wtype::ErrorKind.Decode, "not a WebAssembly Component Model binary (expected version 0x0001000d)", 0);
    }
    comp.bytes.append(bytes);
    var r = wdec::reader_new(bytes, wtype::features_all_phase3_core());
    let _, _ = wdec::r_take(r, 8);
    let feats = wtype::features_all_phase3_core();
    let lims = wtype::limits_default();

    while wdec::r_remaining(r) > 0 {
        let id, eid = wdec::r_byte(r);
        if !wtype::err_is_ok(eid) { return eid; }
        let len_u32, elen = wdec::r_u32(r);
        if !wtype::err_is_ok(elen) { return elen; }
        let start = wdec::r_offset(r);
        let payload, ep = wdec::r_take(r, len_u32);
        if !wtype::err_is_ok(ep) { return ep; }
        let sp = wtype::Span { start: start, end: start + len_u32 };
        comp.sections.push(CompSection { id: id, span: sp });

        if id == 1 {
            // Core module section: decode and validate embedded core Wasm module!
            var cm = wdec::Module {};
            let ed = wdec::decode_module(payload, feats, lims, cm);
            if !wtype::err_is_ok(ed) { return ed; }
            let ev = wval::validate_module(cm, feats, lims);
            if !wtype::err_is_ok(ev) { return ev; }
            comp.core_modules.push(sp);
        } else if id == 2 { comp.core_instance_count += 1; }
        else if id == 5 { comp.instance_count += 1; }
        else if id == 6 { comp.alias_count += 1; }
        else if id == 7 { comp.type_count += 1; }
        else if id == 8 { comp.canon_count += 1; }
        else if id == 10 { comp.import_count += 1; }
        else if id == 11 { comp.export_count += 1; }
        else if id > 11 {
            return wtype::err_at(wtype::ErrorKind.Decode, "unknown component section id", start);
        }
    }
    return wtype::err_ok();
}

// Canonical ABI alignment & size calculation for WIT primitive types
fn canon_prim_align(ty: const u8[:]) -> u32 {
    if ty == "bool" || ty == "u8" || ty == "s8" { return 1; }
    if ty == "u16" || ty == "s16" { return 2; }
    if ty == "u32" || ty == "s32" || ty == "f32" || ty == "char" || ty == "string" { return 4; }
    if ty == "u64" || ty == "s64" || ty == "f64" { return 8; }
    return 4;
}

fn canon_prim_size(ty: const u8[:]) -> u32 {
    if ty == "bool" || ty == "u8" || ty == "s8" { return 1; }
    if ty == "u16" || ty == "s16" { return 2; }
    if ty == "u32" || ty == "s32" || ty == "f32" || ty == "char" { return 4; }
    if ty == "u64" || ty == "s64" || ty == "f64" || ty == "string" { return 8; }
    return 8;
}
