namespace wcomp;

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
    return 4;
}
