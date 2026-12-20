namespace waot;

import std;
import binary;
import types.error;
import types.types;
import decode.module;
import validate.subtype;
import aot.x64_asm;
import aot.table_refs;

// Tables use a single mapping independent of linear memory. Null is zero,
// and function references hold a module index plus one, never a code address.
let TABLE_BASE: i32 = 120;

// A length array precedes the reserved slot ranges. No pointer in this
// mapping depends on its address, so worker snapshots can relocate it.
fn table_offset(m: const wdec::Module&, index: i64) -> u64 {
    var offset = (m.tables.len as u64)*8;
    for i in index { offset += native_table_capacity(m,i)*8; }
    return offset;
}

fn x64_table_base(a: X64Asm&, m: const wdec::Module&, index: i64) {
    x64_mov_rm(a,true,RDI,R15,TABLE_BASE);
    x64_mov_ri64(a,RDX,table_offset(m,index));
    x64_add_rr(a,true,RDI,RDX);
}

fn x64_init_tables(a: X64Asm&, m: const wdec::Module&, trap: i64) -> wtype::Error {
    if m.tables.len == 0 { return wtype::err_ok(); }
    for table in m.tables {
        if table.ty.limits.min > 1048576 {
            return wtype::err_new(wtype::ErrorKind.ResourceLimit, "x64 table allocation too large");
        }
    }
    let size = table_offset(m,m.tables.len);
    x64_mov_ri32(a, RAX, 9);
    x64_xor_rr(a, false, RDI, RDI);
    x64_mov_ri64(a, RSI, if size == 0 { 1 } else { size });
    x64_mov_ri32(a, RDX, 3);
    x64_mov_ri32(a, R10, 0x4022);
    x64_mov_ri64(a, R8, 0xffffffffffffffff);
    x64_xor_rr(a, false, R9, R9);
    x64_syscall(a);
    x64_cmp_ri(a, true, RAX, -4095);
    x64_jcc(a, CC_AE, trap);
    x64_mov_mr(a, true, R15, TABLE_BASE, RAX);
    x64_mov_rr(a, true, RDX, RAX);
    for table, i in m.tables {
        x64_mov_ri64(a,RAX,table.ty.limits.min);
        x64_mov_mr(a,true,RDX,(i*8) as i32,RAX);
        if a.native_gc || !table.has_init { continue; }
        let value, ok = table_ref(m, table.init);
        if !ok { return wtype::err_new(wtype::ErrorKind.DisabledFeature, "unsupported x64 table initializer"); }
        if value == 0 { continue; }
        x64_mov_ri64(a, RDI, table_offset(m, i));
        x64_add_rr(a, true, RDI, RDX);
        x64_mov_ri64(a, RAX, value);
        x64_mov_ri64(a, RCX, table.ty.limits.min);
        a.code.push(0xf3); a.code.push(0x48); a.code.push(0xab); // rep stosq
    }
    if a.native_gc { return wtype::err_ok(); }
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
        var i: i64 = 0;
        while i < el.items_len {
            let value, ok = table_ref(m,m.elem_exprs[el.items_start+i]);
            if !ok { return wtype::err_new(wtype::ErrorKind.DisabledFeature, "unsupported x64 element expression"); }
            var end = i+1;
            while end < el.items_len {
                let v,valid = table_ref(m,m.elem_exprs[el.items_start+end]);
                if !valid || v != value { break; }
                end += 1;
            }
            x64_mov_ri64(a,RAX,value);
            // Four stores cost as much as loading a count and using rep stosq.
            if end-i >= 4 {
                x64_mov_ri32(a,RCX,(end-i) as u32);
                a.code.append([0xf3,0x48,0xab]);
            } else {
                for j in end-i { a.code.append([0x48,0xab]); }
            }
            i = end;
        }
    }
    return wtype::err_ok();
}

fn x64_table_access(a: X64Asm&, m: const wdec::Module&, idx: u32, store: bool, trap: i64) {
    let table = m.tables[idx].ty;
    if store { x64_pop(a, RCX); }
    x64_pop(a, RAX);
    if table.index_type == wtype::IndexType.I32 { x64_mov_rr(a, false, RAX, RAX); }
    x64_table_len(a,idx,RDX);
    x64_cmp_rr(a, true, RAX, RDX);
    x64_jcc(a, CC_AE, trap);
    x64_shift_imm(a, true, 4, RAX, 3);
    x64_mov_ri64(a, RDX, table_offset(m, idx));
    x64_add_rr(a, true, RAX, RDX);
    x64_mov_rm(a, true, RDX, R15, TABLE_BASE);
    if store { x64_store_idx64(a, RDX, RAX, RCX); }
    else { x64_load_idx64(a, RAX, RDX, RAX); }
}

fn x64_table_len(a: X64Asm&, idx: u32, dst: u8) {
    x64_mov_rm(a,true,dst,R15,TABLE_BASE);
    x64_mov_rm(a,true,dst,dst,(idx*8) as i32);
}

// RCX is the count, RDI or RSI the slot index. Prove the whole span
// before either table is modified, including overflow and empty spans.
fn x64_table_range(a: X64Asm&, m: const wdec::Module&, idx: u32, reg: u8, trap: i64) {
    if m.tables[idx].ty.index_type == wtype::IndexType.I32 { x64_mov_rr(a,false,reg,reg); }
    x64_mov_rm(a,true,R8,R15,TABLE_BASE);
    x64_mov_rm(a,true,R9,R8,(idx*8) as i32);
    x64_sub_rr(a,true,R9,reg);
    x64_jcc(a,CC_B,trap);
    x64_cmp_rr(a,true,RCX,R9);
    x64_jcc(a,CC_A,trap);
    x64_mov_ri64(a,R9,table_offset(m,idx));
    x64_add_rr(a,true,R8,R9);
    x64_shift_imm(a,true,4,reg,3);
    x64_add_rr(a,true,reg,R8);
}

fn x64_table_grow(a: X64Asm&, m: const wdec::Module&, idx: u32) {
    let wide = m.tables[idx].ty.index_type == wtype::IndexType.I64;
    let failed = x64_new_label(a);
    let done = x64_new_label(a);
    x64_pop(a,RCX);
    if !wide { x64_mov_rr(a,false,RCX,RCX); }
    x64_pop(a,RAX);
    x64_mov_rm(a,true,RDX,R15,TABLE_BASE);
    x64_mov_rm(a,true,R8,RDX,(idx*8) as i32);
    x64_mov_ri64(a,R9,native_table_capacity(m,idx));
    x64_sub_rr(a,true,R9,R8);
    x64_cmp_rr(a,true,RCX,R9);
    x64_jcc(a,CC_A,failed);
    x64_push(a,R8);
    x64_mov_ri64(a,RDI,table_offset(m,idx));
    x64_add_rr(a,true,RDI,RDX);
    x64_mov_rr(a,true,R9,R8);
    x64_shift_imm(a,true,4,R9,3);
    x64_add_rr(a,true,RDI,R9);
    x64_add_rr(a,true,R8,RCX);
    a.code.append("\xf3\x48\xab"); // rep stosq
    x64_mov_mr(a,true,RDX,(idx*8) as i32,R8);
    x64_jmp(a,done);
    x64_bind(a,failed);
    x64_mov_ri64(a,RAX,if wide { 0xffffffffffffffff } else { 0xffffffff });
    x64_push(a,RAX);
    x64_bind(a,done);
}

fn x64_segments(a: X64Asm&, m: const wdec::Module&, offsets: i64[>..]&, elements: const i64[:]) -> bool {
    for el,i in m.elements {
        if a.native_gc && elements[i] >= 0 { offsets.push(-1-elements[i]); continue; }
        offsets.push(a.rodata.len);
        if el.mode != wdec::SegmentModeKind.Passive { continue; }
        for j in el.items_len {
            let v,ok = table_ref(m,m.elem_exprs[el.items_start+j]);
            if !ok { return false; }
            binary::write_u64le(a.rodata,v);
        }
    }
    for d in m.data {
        offsets.push(a.rodata.len);
        if d.mode == wdec::SegmentModeKind.Passive { a.rodata.append(wdec::mod_slice(m,d.bytes)); }
    }
    return true;
}

// A call to a shared signature dispatcher has exactly the callee's stack
// layout. Jump only to compatible functions and let them return to the caller.
fn x64_dispatch(a: X64Asm&, m: const wdec::Module&, ty: u32, labels: const i64[:], trap: i64, spectre: bool) {
    var matches: i64[>..] = [];
    for _, i in labels {
        let tid, ok = wdec::mod_func_type_idx(m, i as u32);
        if ok && wval::defined_subtype(m, 0, tid, 0, ty) { matches.push(i); }
    }
    // Function references are one-based. Subtract the smallest matching
    // reference before the unsigned bounds check, so null and smaller
    // references trap too. Cap the space spent on holes in sparse groups.
    if !spectre && matches.len >= 24 {
        let first = matches[0];
        let span = matches[matches.len-1] - first + 1;
        if span <= matches.len * 16 {
            var targets: i64[>..] = [];
            targets.resize(span, trap);
            for i in matches { targets[i-first] = labels[i]; }
            x64_sub_ri(a, true, RAX, (first+1) as i32);
            x64_emit_br_table_pic(a, targets, trap, false, false, true);
            return;
        }
    }
    for i in matches {
        x64_cmp_ri(a, true, RAX, (i + 1) as i32);
        x64_jcc(a, CC_E, labels[i]);
    }
    x64_jmp(a, trap);
}
