namespace waot;

import decode.module;

// Zero represents null, nonzero values are function indices plus one.
fn table_ref(m: const wdec::Module&, expr: wdec::ExprSpan) -> u64, bool {
    if expr.len != 2 { return 0, false; }
    let ins = m.insns[expr.start];
    if ins.opcode == 0xD0 { return 0, true; }
    if ins.opcode == 0xD2 { return (ins.a as u64) + 1, true; }
    return 0, false;
}

// Rust caps dynamically grown native tables at 131072 entries. A larger
// fixed table still needs enough space for every declared initial slot.
fn native_table_capacity(m: const wdec::Module&, index: i64) -> u64 {
    let limits = m.tables[index].ty.limits;
    var cap: u64 = 131072;
    if limits.has_max && limits.max < cap { cap = limits.max; }
    if cap < limits.min { cap = limits.min; }
    return cap;
}
