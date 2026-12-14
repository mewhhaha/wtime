namespace waot;

import binary;
import types.types;
import aot.store_encode;
import decode.module;
import aot.x64_asm;
import aot.x64_tables;
import aot.store_calls;
import aot.store_arrays;

// Store ABI 5 tables are shared descriptors. Each slot contains either
// null, a StoreFuncRef pointer or a full-width managed reference.
fn store_table_desc(a: X64Asm&, idx: u32, dst: u8) {
    x64_mov_rm(a,true,dst,R15,200);
    x64_mov_rm(a,true,dst,dst,(8*idx) as i32);
}

fn store_ref(a: X64Asm&, index: u32) {
    x64_mov_rm(a,true,RAX,R15,160);
    x64_mov_rm(a,true,RAX,RAX,(8*index) as i32);
}

// Evaluate each initializer exactly once. Nested constructors use the
// same stack representation and allocation rules as function bodies.
fn store_ref_expr(a: X64Asm&, m: const wdec::Module&, expr: wdec::ExprSpan,
    plan: const StorePlan&, failed: i64, spectre: bool) -> bool {
    if expr.len < 2 || expr.len > 4096 { return false; }
    for j in expr.start..expr.start+expr.len-1 {
        let ins = m.insns[j];
        let op = ins.opcode;
        if op == 0xd0 { x64_xor_rr(a,false,RAX,RAX); }
        else if op == 0xd2 { store_ref(a,ins.a); }
        else if op == 0x41 || op == 0x43 { x64_mov_ri32(a,RAX,ins.a); }
        else if op == 0x42 || op == 0x44 { x64_mov_ri64(a,RAX,ins.u64_val); }
        else if op >= 0xfb06 && op <= 0xfb08 {
            store_array_new(a,m,ins,plan.slots[ins.a],plan.canon_count,failed,spectre);
        } else { return false; }
        x64_push(a,RAX);
    }
    x64_pop(a,RAX);
    return true;
}

fn store_init_tables(a: X64Asm&, m: const wdec::Module&, trap: i64, spectre: bool,
    plan: const StorePlan&, failed: i64) -> bool {
    for table,i in m.tables {
        if !table.has_init { continue; }
        if !store_ref_expr(a,m,table.init,plan,failed,spectre) { return false; }
        store_table_desc(a,m.imported_tables+(i as u32),RDX);
        x64_mov_rm(a,true,RDI,RDX,0);
        x64_mov_rm(a,false,RCX,RDX,8);
        a.code.append("\xf3\x48\xab"); // rep stosq
    }
    for el,i in m.elements {
        if el.mode == wdec::SegmentModeKind.Passive {
            let at = plan.elem_offsets[i];
            if at >= 0 {
                for j in el.items_len {
                    if !store_ref_expr(a,m,m.elem_exprs[el.items_start+j],plan,failed,spectre) { return false; }
                    x64_mov_rm(a,true,RDI,R15,184);
                    x64_mov_mr(a,true,RDI,(at+8*j) as i32,RAX);
                }
            }
            continue;
        }
        store_elem_drop(a,m,i as u32);
        if el.mode == wdec::SegmentModeKind.Declarative { continue; }
        if el.offset_expr.len != 2 { return false; }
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
            x64_push(a,RDI);
            if !store_ref_expr(a,m,m.elem_exprs[el.items_start+j],plan,failed,spectre) { return false; }
            x64_pop(a,RDI);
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

// A passive function segment is immutable, apart from the per-instance
// dropped flag. Store indices plus one in the image (zero denotes null)
// and resolve against the instance's function references on table.init.
// Negative offsets encode the complement of an instance-buffer offset.
fn store_segments(a: X64Asm&, m: const wdec::Module&, offsets: i64[>..]&, plan: const StorePlan&) -> bool {
    for el,i in m.elements {
        if plan.elem_offsets[i] >= 0 {
            offsets.push(-1-plan.elem_offsets[i]);
            continue;
        }
        offsets.push(a.rodata.len);
        if el.mode != wdec::SegmentModeKind.Passive { continue; }
        for j in el.items_len {
            let v,ok = table_ref(m,m.elem_exprs[el.items_start+j]);
            if !ok { return false; }
            binary::write_u32le(a.rodata,v as u32);
        }
    }
    return true;
}

fn store_elem_drop(a: X64Asm&, m: const wdec::Module&, seg: u32) {
    x64_mov_ri32(a,RDX,store_drop_base(m)+seg);
    x64_mov_ri32(a,RAX,1);
    x64_store_idx8(a,R15,RDX,RAX);
}

// Check [index,index+RCX) before replacing the index with a slot pointer.
// Only the index and scratch registers R8..R10 are modified.
fn store_table_range(a: X64Asm&, table: u32, index: u8, wide: bool, trap: i64) {
    if !wide { x64_mov_rr(a,false,index,index); }
    store_table_desc(a,table,R8);
    x64_mov_rm(a,false,R9,R8,8);
    x64_mov_rr(a,true,R10,index);
    x64_add_rr(a,true,R10,RCX);
    x64_jcc(a,CC_B,trap);
    x64_cmp_rr(a,true,R10,R9);
    x64_jcc(a,CC_A,trap);
    x64_mov_rm(a,true,R8,R8,0);
    x64_shift_imm(a,true,4,index,3);
    x64_add_rr(a,true,index,R8);
}

fn store_table_bulk(a: X64Asm&, m: const wdec::Module&, dst: u32, src: u32, fill: bool, trap: i64, spectre: bool) {
    let dt,_ = wdec::mod_table_type(m,dst);
    let dst64 = dt.index_type == wtype::IndexType.I64;
    var src64 = true;
    if !fill {
        let st,_ = wdec::mod_table_type(m,src);
        src64 = st.index_type == wtype::IndexType.I64;
    }
    x64_pop(a,RCX);
    if !dst64 || !src64 { x64_mov_rr(a,false,RCX,RCX); }
    x64_pop(a,if fill { RAX } else { RSI });
    x64_pop(a,RDI);
    store_table_range(a,dst,RDI,dst64,trap);
    if !fill { store_table_range(a,src,RSI,src64,trap); }
    if spectre { store_fence(a); }
    if fill { a.code.append("\xf3\x48\xab"); } // rep stosq
    else {
        x64_shift_imm(a,true,4,RCX,3);
        x64_memmove(a);
    }
}

fn store_table_init(a: X64Asm&, m: const wdec::Module&, seg: u32, dst: u32,
    offset: i64, trap: i64, spectre: bool) {
    let dt,_ = wdec::mod_table_type(m,dst);
    let done = x64_new_label(a);
    let ready = x64_new_label(a);
    x64_pop(a,RCX);
    x64_mov_rr(a,false,RCX,RCX);
    x64_pop(a,RSI);
    x64_mov_rr(a,false,RSI,RSI);
    x64_pop(a,RDI);
    store_table_range(a,dst,RDI,dt.index_type == wtype::IndexType.I64,trap);
    // Source and length are always i32. A dropped segment behaves as
    // an empty segment, including for a zero-length copy at offset zero.
    x64_mov_ri32(a,RDX,store_drop_base(m)+seg);
    x64_load_idx8_zx(a,RAX,R15,RDX);
    x64_xor_rr(a,false,RDX,RDX);
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_NE,ready);
    x64_mov_ri32(a,RDX,m.elements[seg].items_len as u32);
    x64_bind(a,ready);
    x64_mov_rr(a,true,R8,RSI);
    x64_add_rr(a,true,R8,RCX);
    x64_cmp_rr(a,true,R8,RDX);
    x64_jcc(a,CC_A,trap);
    x64_test_rr(a,true,RCX,RCX);
    x64_jcc(a,CC_E,done);
    if spectre { store_fence(a); }
    if offset < 0 {
        x64_mov_rm(a,true,RDX,R15,184);
        x64_add_ri(a,true,RDX,(-1-offset) as i32);
        x64_shift_imm(a,true,4,RSI,3);
        x64_add_rr(a,true,RSI,RDX);
        a.code.append("\xf3\x48\xa5"); // rep movsq
        x64_bind(a,done);
        return;
    }
    let loop_lbl = x64_new_label(a);
    let write = x64_new_label(a);
    x64_lea_rip(a,RDX,2,offset);
    x64_shift_imm(a,true,4,RSI,2);
    x64_add_rr(a,true,RSI,RDX);
    x64_mov_rm(a,true,RDX,R15,160);
    x64_bind(a,loop_lbl);
    x64_mov_rm(a,false,RAX,RSI,0);
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_E,write);
    x64_sub_ri(a,true,RAX,1);
    x64_shift_imm(a,true,4,RAX,3);
    x64_load_idx64(a,RAX,RDX,RAX);
    x64_bind(a,write);
    a.code.append("\x48\xab"); // stosq
    x64_add_ri(a,true,RSI,4);
    x64_sub_ri(a,true,RCX,1);
    x64_jcc(a,CC_NE,loop_lbl);
    x64_bind(a,done);
}
