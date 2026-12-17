namespace waot;

import std;
import types.types;
import decode.module;

// Guard info for a defined function that is a no-op (void) or returns param 0
// unchanged when global[g] == 0.
struct GuardFuncInfo {
    global_idx: i32 = -1,
    is64: bool = true,
    is_void: bool = false,
}

// Scan defined functions once per module for 2-param -> 0/1-result functions whose entry
// exits immediately (or to `local.get 0; end`) when `global.get G == 0` with zero side effects.
fn native_check_guard_body(m: const wdec::Module&, bi: i64, vector_globals: const u32[:], out: GuardFuncInfo[>..]&) {
    let fidx = (m.imported_funcs as i64) + bi;
    let ty = m.subtypes[m.functions[bi]];
    if ty.len1 != 2 || (ty.len2 != 1 && ty.len2 != 0) { return; }
    let is_void = ty.len2 == 0;
    if m.val_types[ty.start1].kind == wtype::ValKind.V128
        || m.val_types[ty.start1 + 1].kind == wtype::ValKind.V128 { return; }
    if !is_void && m.val_types[ty.start2].kind == wtype::ValKind.V128 { return; }
    let body = m.bodies[bi];
    if body.insns_len < 11 { return; }
    let s = body.insns_start;
    let e = s + body.insns_len;
    // Pattern: block(void); loop(void); global.get G; local.set L; loop(void);
    //          local.get L; i64.eqz|i32.eqz; br_if 2; ...; end(outer); [local.get 0;] end(fn)
    let i0 = m.insns[s];
    let i1 = m.insns[s + 1];
    let i2 = m.insns[s + 2];
    let i3 = m.insns[s + 3];
    let i4 = m.insns[s + 4];
    let i5 = m.insns[s + 5];
    let i6 = m.insns[s + 6];
    let i7 = m.insns[s + 7];
    if i0.opcode != 0x02 || (i0.u64_val as! i64) != -64 { return; }
    if i1.opcode != 0x03 || (i1.u64_val as! i64) != -64 { return; }
    if i2.opcode != 0x23 { return; }
    let gidx = i2.a;
    if gidx < vector_globals.len && vector_globals[gidx] != 0 { return; }
    // Assigning the global to param 0 destroys the proposed identity.
    if i3.opcode != 0x21 || (!is_void && i3.a == 0) || i4.opcode != 0x03 || (i4.u64_val as! i64) != -64 { return; }
    if i5.opcode != 0x20 || i5.a != i3.a { return; }
    if i6.opcode != 0x50 && i6.opcode != 0x45 { return; }
    if i7.opcode != 0x0D || i7.a != 2 { return; }
    var expected_close: i64 = 0;
    if is_void {
        if m.insns[e - 1].opcode != 0x0B || m.insns[e - 2].opcode != 0x0B { return; }
        expected_close = e - 2;
    } else {
        if body.insns_len < 12 { return; }
        if m.insns[e - 1].opcode != 0x0B || m.insns[e - 2].opcode != 0x20
            || m.insns[e - 2].a != 0 || m.insns[e - 3].opcode != 0x0B { return; }
        expected_close = e - 3;
    }
    var depth: i64 = 0;
    var close_pos: i64 = -1;
    for ip in s..e - 1 {
        let op = m.insns[ip].opcode;
        if op == 0x02 || op == 0x03 || op == 0x04 || op == 0x1F { depth += 1; }
        else if op == 0x0B {
            depth -= 1;
            if depth == 0 { close_pos = ip; break; }
        }
    }
    if close_pos != expected_close { return; }
    out[fidx] = GuardFuncInfo { global_idx: gidx as! i32, is64: i6.opcode == 0x50, is_void: is_void };
}

fn native_detect_guard_funcs(m: const wdec::Module&, vector_globals: const u32[:], out: GuardFuncInfo[>..]&) {
    out.clear();
    let total = wdec::mod_total_funcs(m);
    out.resize(total, GuardFuncInfo {});
    for bi in 0..m.bodies.len {
        native_check_guard_body(m, bi, vector_globals, out);
    }
}
