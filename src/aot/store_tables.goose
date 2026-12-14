namespace waot;

import types.types;
import decode.module;
import aot.x64_asm;
import aot.x64_tables;
import aot.store_calls;

// Store ABI 5 tables are shared descriptors. Each slot contains either
// null or a StoreFuncRef pointer, including for imported host functions.
fn store_table_desc(a: X64Asm&, idx: u32, dst: u8) {
    x64_mov_rm(a,true,dst,R15,200);
    x64_mov_rm(a,true,dst,dst,(8*idx) as i32);
}

fn store_ref(a: X64Asm&, index: u32) {
    x64_mov_rm(a,true,RAX,R15,160);
    x64_mov_rm(a,true,RAX,RAX,(8*index) as i32);
}

fn store_ref_expr(a: X64Asm&, m: const wdec::Module&, expr: wdec::ExprSpan) -> bool {
    let v,ok = table_ref(m,expr);
    if !ok { return false; }
    if v == 0 { x64_xor_rr(a,false,RAX,RAX); }
    else { store_ref(a,(v-1) as u32); }
    return true;
}

fn store_init_tables(a: X64Asm&, m: const wdec::Module&, trap: i64, spectre: bool) -> bool {
    for table,i in m.tables {
        if !table.has_init { continue; }
        if !store_ref_expr(a,m,table.init) { return false; }
        store_table_desc(a,m.imported_tables+(i as u32),RDX);
        x64_mov_rm(a,true,RDI,RDX,0);
        x64_mov_rm(a,false,RCX,RDX,8);
        a.code.append("\xf3\x48\xab"); // rep stosq
    }
    for el in m.elements {
        if el.mode == wdec::SegmentModeKind.Declarative { continue; }
        if el.mode != wdec::SegmentModeKind.Active || el.offset_expr.len != 2 { return false; }
        let ins = m.insns[el.offset_expr.start];
        if ins.opcode != 0x41 && ins.opcode != 0x42 { return false; }
        let offset = if ins.opcode == 0x41 { ins.a as u64 } else { ins.u64_val };
        if offset > 0xffffffff { x64_jmp(a,trap); continue; }
        store_table_desc(a,el.table_idx,RDX);
        x64_mov_rm(a,false,RCX,RDX,8);
        x64_mov_ri64(a,RAX,offset+(el.items_len as u64));
        x64_cmp_rr(a,true,RAX,RCX);
        x64_jcc(a,CC_A,trap);
        if spectre { store_fence(a); }
        x64_mov_rm(a,true,RDI,RDX,0);
        x64_mov_ri64(a,RAX,8*offset);
        x64_add_rr(a,true,RDI,RAX);
        for j in el.items_len {
            if !store_ref_expr(a,m,m.elem_exprs[el.items_start+j]) { return false; }
            a.code.append("\x48\xab");
        }
    }
    return true;
}

fn store_table_access(a: X64Asm&, m: const wdec::Module&, idx: u32, write: bool, trap: i64, spectre: bool) {
    let table,_ = wdec::mod_table_type(m,idx);
    if write { x64_pop(a,RCX); }
    x64_pop(a,RAX);
    if table.index_type == wtype::IndexType.I32 { x64_mov_rr(a,false,RAX,RAX); }
    store_table_desc(a,idx,RDX);
    x64_mov_rm(a,false,R10,RDX,8);
    x64_cmp_rr(a,true,RAX,R10);
    x64_jcc(a,CC_AE,trap);
    if spectre { store_fence(a); }
    x64_mov_rm(a,true,RDX,RDX,0);
    x64_shift_imm(a,true,4,RAX,3);
    if write { x64_store_idx64(a,RDX,RAX,RCX); }
    else { x64_load_idx64(a,RAX,RDX,RAX); }
}

fn store_check_ref(a: X64Asm&, slot: u32, trap: i64, spectre: bool) {
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_E,trap);
    x64_mov_rm(a,true,RDX,R15,152);
    x64_mov_rm(a,false,RDX,RDX,(4*slot) as i32);
    x64_mov_rm(a,false,RCX,RAX,16);
    x64_cmp_rr(a,false,RCX,RDX);
    x64_jcc(a,CC_NE,trap);
    if spectre { store_fence(a); }
}

fn store_table_grow(a: X64Asm&, m: const wdec::Module&, idx: u32) {
    let table,_ = wdec::mod_table_type(m,idx);
    x64_pop(a,RCX);
    if table.index_type == wtype::IndexType.I32 { x64_mov_rr(a,false,RCX,RCX); }
    x64_pop(a,RDX);
    store_table_desc(a,idx,RSI);
    x64_mov_rm(a,true,RDI,R15,144);
    x64_push(a,RBP);
    x64_mov_rr(a,true,RBP,RSP);
    a.code.append("\x48\x83\xe4\xf0");
    x64_mov_rm(a,true,RAX,RDI,176);
    a.code.append("\xff\xd0");
    x64_mov_rr(a,true,RSP,RBP);
    x64_pop(a,RBP);
    x64_push(a,RAX);
}
