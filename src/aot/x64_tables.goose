namespace waot;

import std;
import types.error;
import types.types;
import decode.module;
import validate.subtype;
import aot.x64_asm;

// Tables use a single mapping independent of linear memory. Null is zero,
// and function references hold a module index plus one, never a code address.
let TABLE_BASE: i32 = 120;

fn table_offset(m: const wdec::Module&, index: i64) -> u64 {
    var offset: u64 = 0;
    for i in index { offset += m.tables[i].ty.limits.min * 8; }
    return offset;
}

fn table_ref(m: const wdec::Module&, expr: wdec::ExprSpan) -> u64, bool {
    if expr.len != 2 { return 0, false; }
    let ins = m.insns[expr.start];
    if ins.opcode == 0xD0 { return 0, true; }
    if ins.opcode == 0xD2 { return (ins.a as u64) + 1, true; }
    return 0, false;
}

fn x64_init_tables(a: X64Asm&, m: const wdec::Module&, trap: i64) -> wtype::Error {
    if m.tables.len == 0 { return wtype::err_ok(); }
    var size: u64 = 0;
    for table in m.tables {
        if table.ty.limits.min > (0x7fffffffffffffff - size) / 8 {
            return wtype::err_new(wtype::ErrorKind.ResourceLimit, "x64 table allocation too large");
        }
        size += table.ty.limits.min * 8;
    }
    x64_mov_ri32(a, RAX, 9);
    x64_xor_rr(a, false, RDI, RDI);
    x64_mov_ri64(a, RSI, if size == 0 { 1 } else { size });
    x64_mov_ri32(a, RDX, 3);
    x64_mov_ri32(a, R10, 0x22);
    x64_mov_ri64(a, R8, 0xffffffffffffffff);
    x64_xor_rr(a, false, R9, R9);
    x64_syscall(a);
    x64_cmp_ri(a, true, RAX, -4095);
    x64_jcc(a, CC_AE, trap);
    x64_mov_mr(a, true, R15, TABLE_BASE, RAX);
    x64_mov_rr(a, true, RDX, RAX);
    for table, i in m.tables {
        if !table.has_init { continue; }
        let value, ok = table_ref(m, table.init);
        if !ok { return wtype::err_new(wtype::ErrorKind.DisabledFeature, "unsupported x64 table initializer"); }
        if value == 0 { continue; }
        x64_mov_ri64(a, RDI, table_offset(m, i));
        x64_add_rr(a, true, RDI, RDX);
        x64_mov_ri64(a, RAX, value);
        x64_mov_ri64(a, RCX, table.ty.limits.min);
        a.code.push(0xf3); a.code.push(0x48); a.code.push(0xab); // rep stosq
    }
    for el in m.elements {
        if el.mode != wdec::SegmentModeKind.Active { continue; }
        let ins = m.insns[el.offset_expr.start];
        if el.offset_expr.len != 2 || (ins.opcode != 0x41 && ins.opcode != 0x42) {
            return wtype::err_new(wtype::ErrorKind.DisabledFeature, "unsupported x64 element offset");
        }
        let offset = if ins.opcode == 0x41 { ins.a as u64 } else { ins.u64_val };
        let limit = m.tables[el.table_idx].ty.limits.min;
        if offset > limit || (el.items_len as u64) > limit - offset {
            x64_jmp(a, trap);
            continue;
        }
        x64_mov_ri64(a, RDI, table_offset(m, el.table_idx) + offset * 8);
        x64_add_rr(a, true, RDI, RDX);
        for i in el.items_len {
            let value, ok = table_ref(m, m.elem_exprs[el.items_start + i]);
            if !ok { return wtype::err_new(wtype::ErrorKind.DisabledFeature, "unsupported x64 element expression"); }
            x64_mov_ri64(a, RAX, value);
            a.code.push(0x48); a.code.push(0xab); // stosq
        }
    }
    return wtype::err_ok();
}

fn x64_table_access(a: X64Asm&, m: const wdec::Module&, idx: u32, store: bool, trap: i64) {
    let table = m.tables[idx].ty;
    if store { x64_pop(a, RCX); }
    x64_pop(a, RAX);
    if table.index_type == wtype::IndexType.I32 { x64_mov_rr(a, false, RAX, RAX); }
    x64_mov_ri64(a, RDX, table.limits.min);
    x64_cmp_rr(a, true, RAX, RDX);
    x64_jcc(a, CC_AE, trap);
    x64_shift_imm(a, true, 4, RAX, 3);
    x64_mov_ri64(a, RDX, table_offset(m, idx));
    x64_add_rr(a, true, RAX, RDX);
    x64_mov_rm(a, true, RDX, R15, TABLE_BASE);
    if store { x64_store_idx64(a, RDX, RAX, RCX); }
    else { x64_load_idx64(a, RAX, RDX, RAX); }
}

// A call to a shared signature dispatcher has exactly the callee's stack
// layout. Jump only to compatible functions and let them return to the caller.
fn x64_dispatch(a: X64Asm&, m: const wdec::Module&, ty: u32, labels: const i64[:], trap: i64) {
    for label, i in labels {
        let tid, ok = wdec::mod_func_type_idx(m, i as u32);
        if ok && wval::defined_subtype(m, 0, tid, 0, ty) {
            x64_cmp_ri(a, true, RAX, (i + 1) as i32);
            x64_jcc(a, CC_E, label);
        }
    }
    x64_jmp(a, trap);
}
