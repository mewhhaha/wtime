namespace waot;

import types.types;
import decode.module;

fn number_import(module_name: const u8[:], name: const u8[:]) -> bool {
    if module_name == "goose" {
        return name == "print_f64" || name == "print_f32" || name == "format_f64" || name == "format_f32";
    }
    return module_name == "env" && (name == "bench_input" || name == "bench_input_f64" || name == "gs_f64_digits" ||
        name == "frexp" || name == "ldexp");
}

fn scale_signature(m: const wdec::Module&, imp: wdec::ImportRec) -> bool {
    let ty = m.subtypes[imp.type_idx];
    if ty.len1 != 2 || ty.len2 != 1 || m.val_types[ty.start1].kind != wtype::ValKind.F64 ||
        m.val_types[ty.start2].kind != wtype::ValKind.F64 { return false; }
    let kind = m.val_types[ty.start1+1].kind;
    return kind == wtype::ValKind.I32 || kind == wtype::ValKind.I64;
}
