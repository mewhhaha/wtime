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
