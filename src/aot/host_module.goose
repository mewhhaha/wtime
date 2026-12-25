namespace waot;

import std;
import types.types;
import types.error;
import decode.module;

// The module given with --host, linked beside the program. Its
// function exports are offered to the program. HOST_NAMES has one per line.
var HOST_MODULE: u8[>..] = [];
var HOST_NAMES: u8[>..] = [];

fn host_import(name: const u8[:]) -> bool {
    var start: i64 = 0;
    for b, i in HOST_NAMES {
        if b != '\n' { continue; }
        if HOST_NAMES[start..i] == name { return true; }
        start = i + 1;
    }
    return false;
}

// Argument count of each import wtime-aot offers a --host module, or -1.
fn host_params(name: const u8[:], macos: bool) -> i64 {
    if name == (if macos { "host_call" } else { "host_syscall" }) { return 7; }
    if name == "host_symbol" { return if macos { 1 } else { -1 }; }
    if name == "host_copy" || name == "host_cas32" { return 3; }
    if name == "host_address" || name == "guest_check" || name == "host_store32" || name == "host_store64" ||
        name == "host_swap32" || name == "host_add32" { return 2; }
    if name == "guest_address" || name == "host_load32" || name == "host_load64" { return 1; }
    return -1;
}

// What both backends can link: one memory, no tables and only the imports above.
fn check_host_module(lib: const wdec::Module&, macos: bool = false) -> wtype::Error {
    if lib.memories.len > 1 {
        return wtype::err_new(wtype::ErrorKind.Link,"the --host module has several memories; compile it with --wasm-fixed-regions");
    }
    var plain = lib.elements.len == 0 && !lib.has_start && lib.globals.len <= 384 &&
        lib.imported_memories == 0 && lib.imported_funcs as! i64 == lib.imports.len;
    for mem in lib.memories {
        if mem.shared || mem.page_size_log2 != 16 || mem.index_type != wtype::IndexType.I64 { plain = false; }
    }
    // goosew declares an empty table for programs that use none.
    for table in lib.tables { if table.ty.limits.min != 0 { plain = false; } }
    for d in lib.data { if d.mode != wdec::SegmentModeKind.Active { plain = false; } }
    if !plain {
        return wtype::err_new(wtype::ErrorKind.Link,"the --host module needs one 64-bit memory at most and no tables or start function");
    }
    for imp in lib.imports {
        if wdec::mod_slice(lib,imp.module_span) == "goose" { continue; }
        let ty = lib.subtypes[imp.type_idx];
        let name = wdec::mod_slice(lib,imp.name_span);
        let results = if name == "guest_check" || name == "host_copy" || starts_with(name,"host_store") { 0 } else { 1 };
        if wdec::mod_slice(lib,imp.module_span) != "env" || host_params(name,macos) != ty.len1 || ty.len2 != results {
            return wtype::err_new(wtype::ErrorKind.Link,"unknown import in the --host module");
        }
        for i in ty.len1 + ty.len2 {
            let v = if i < ty.len1 { lib.val_types[ty.start1+i] } else { lib.val_types[ty.start2] };
            if v.kind != wtype::ValKind.I64 { return wtype::err_new(wtype::ErrorKind.Link,"unknown import in the --host module"); }
        }
    }
    return wtype::err_ok();
}

// The function index of the host's _start, or -1. It runs once, before the
// program, and the program can't import it.
fn host_start(lib: const wdec::Module&) -> i64 {
    for ex in lib.exports {
        if ex.kind != wtype::ExternalKind.Func || wdec::mod_slice(lib,ex.name) != "_start" { continue; }
        let idx, _ = wdec::mod_func_type_idx(lib,ex.index);
        if lib.subtypes[idx].len1 == 0 && lib.subtypes[idx].len2 == 0 { return ex.index; }
    }
    return -1;
}

// Whether the program declares an import as the host exports it. A program on
// wasm32 packs each leading slice into one i64, which the call expands.
fn host_types_match(m: const wdec::Module&, imp: wdec::ImportRec, lib: const wdec::Module&, index: u32) -> bool {
    let idx, _ = wdec::mod_func_type_idx(lib,index);
    let target = lib.subtypes[idx];
    let ty = m.subtypes[imp.type_idx];
    let slices = target.len1 - ty.len1;
    let narrow = m.memories.len > 0 && m.memories[0].index_type == wtype::IndexType.I32;
    if ty.len1 > 9 || slices < 0 || (slices > 0 && !narrow) || slices > ty.len1 || ty.len2 != target.len2 { return false; }
    for i in ty.len1 {
        let k = m.val_types[ty.start1+i].kind;
        if k != wtype::ValKind.I64 && (i < slices || k != wtype::ValKind.I32) { return false; }
    }
    if ty.len2 == 0 { return true; }
    let k = m.val_types[ty.start2].kind;
    return ty.len2 == 1 && (k == wtype::ValKind.I64 || k == wtype::ValKind.I32);
}

// A public compiler may see arbitrary import names. Only the private
// host linker includes this export in its embedded support library.
fn supports_memory_workers(bytes: const u8[:]) -> bool {
    var lib = wdec::Module {};
    let features = wtype::features_all_phase3_core();
    let limits = wtype::limits_default();
    let ed = wdec::decode_module_opt(bytes,features,limits,lib,true);
    if !wtype::err_is_ok(ed) { return false; }
    for ex in lib.exports {
        if ex.kind == wtype::ExternalKind.Func && bytes[ex.name.start..ex.name.end] == "wt_view_spawn" { return true; }
    }
    return false;
}
