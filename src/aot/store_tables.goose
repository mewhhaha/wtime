namespace waot;

import types.types;
import aot.store_encode;
import aot.store_layout;
import decode.module;
import aot.x64_asm;
import aot.x64_tables;
import aot.store_segments;
import aot.store_calls;
import aot.store_arrays;
import aot.store_gc;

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

// Imported global slots point to the owner’s cell. Defined slots hold
// the value itself. Both initializers and function bodies use this ABI.
fn store_global_get(a: X64Asm&, m: const wdec::Module&, index: u32) {
    x64_mov_rm(a,true,RAX,R14,(8*index) as i32);
    if !a.native_gc && index < m.imported_globals { x64_mov_rm(a,true,RAX,RAX,0); }
}

// Evaluate each initializer exactly once. Nested constructors use the
// same stack representation and allocation rules as function bodies.
fn store_const_expr(a: X64Asm&, m: const wdec::Module&, expr: wdec::ExprSpan,
    plan: const StorePlan&, failed: i64, null_trap: i64, spectre: bool) -> bool {
    if expr.len < 2 { return false; }
    // Standalone GC also uses this emitter, outside store_init.
    if a.native_gc && expr.len > STORE_INIT_LIMIT/16 && store_expr_bytes(m,expr) > STORE_INIT_LIMIT { return false; }
    for j in expr.start..expr.start+expr.len-1 {
        let ins = m.insns[j];
        let op = ins.opcode;
        if op == 0xd0 { x64_xor_rr(a,false,RAX,RAX); }
        else if op == 0xd2 {
            if a.native_gc { x64_mov_ri32(a,RAX,ins.a+1); }
            else { store_ref(a,ins.a); }
        }
        else if op == 0xfd0c {
            x64_mov_ri64(a,RAX,ins.u64_val2);
            x64_push(a,RAX);
            x64_mov_ri64(a,RAX,ins.u64_val);
        } else if op == 0x23 && plan.vectors[ins.a] != 0 {
            store_vector_global(a,plan.vectors[ins.a],ins.a < m.imported_globals,false);
            x64_sub_ri(a,true,RSP,16);
            x64_vector_move(a,true,0,RSP,0);
            continue;
        } else if op == 0x23 { store_global_get(a,m,ins.a); }
        else if op == 0x41 || op == 0x43 { x64_mov_ri32(a,RAX,ins.a); }
        else if op == 0x42 || op == 0x44 { x64_mov_ri64(a,RAX,ins.u64_val); }
        else if (op >= 0x6a && op <= 0x6c) || (op >= 0x7c && op <= 0x7e) {
            // Extended constant expressions may read imported globals.
            // Keep the Wasm operand order and wrap at the declared width.
            let wide = op >= 0x7c;
            x64_pop(a,RCX);
            x64_pop(a,RAX);
            if op == 0x6a || op == 0x7c { x64_add_rr(a,wide,RAX,RCX); }
            else if op == 0x6b || op == 0x7d { x64_sub_rr(a,wide,RAX,RCX); }
            else { x64_imul_rr(a,wide,RAX,RCX); }
        } else if op == 0xfb00 || op == 0xfb01 || op == 0xfb20 || op == 0xfb21 {
            store_struct_new(a,m,ins,plan.fields,plan.slots[ins.a],plan.canon_count,failed,null_trap,spectre);
        } else if op >= 0xfb06 && op <= 0xfb08 {
            store_array_new(a,m,ins,plan.slots[ins.a],plan.canon_count,failed,spectre);
        } else if op == 0xfb1a || op == 0xfb1b {
            store_convert_ref(a,op == 0xfb1a,failed,spectre);
        } else if op == 0xfb1c {
            store_i31(a,op,failed);
            continue;
        } else { return false; }
        x64_push(a,RAX);
    }
    x64_pop(a,RAX);
    return true;
}

fn store_init_tables(a: X64Asm&, m: const wdec::Module&, trap: i64, spectre: bool,
    plan: const StorePlan&, failed: i64, null_trap: i64) -> bool {
    for table,i in m.tables {
        if !table.has_init { continue; }
        if !store_const_expr(a,m,table.init,plan,failed,null_trap,spectre) { return false; }
        if a.native_gc {
            x64_table_base(a,m,i);
            x64_mov_ri64(a,RCX,table.ty.limits.min);
        } else {
            store_table_desc(a,m.imported_tables+(i as u32),RDX);
            x64_mov_rm(a,true,RDI,RDX,0);
            x64_mov_rm(a,false,RCX,RDX,8);
        }
        a.code.append("\xf3\x48\xab"); // rep stosq
    }
    for el,i in m.elements {
        if el.mode == wdec::SegmentModeKind.Passive {
            let at = plan.elem_offsets[i];
            if at >= 0 {
                for j in el.items_len {
                    if !store_const_expr(a,m,m.elem_exprs[el.items_start+j],plan,failed,null_trap,spectre) { return false; }
                    x64_mov_rm(a,true,RDI,R15,a.gc_elements);
                    x64_mov_mr(a,true,RDI,(at+8*j) as i32,RAX);
                }
            }
            continue;
        }
        store_segment_drop(a,m,i as u32);
        if el.mode == wdec::SegmentModeKind.Declarative { continue; }
        if !store_const_expr(a,m,el.offset_expr,plan,failed,null_trap,spectre) { return false; }
        let table,_ = wdec::mod_table_type(m,el.table_idx);
        if table.index_type == wtype::IndexType.I32 { x64_mov_rr(a,false,RAX,RAX); }
        if a.native_gc { x64_mov_ri64(a,RCX,table.limits.min); }
        else {
            store_table_desc(a,el.table_idx,RDX);
            x64_mov_rm(a,false,RCX,RDX,8);
        }
        // Check the start even for an empty segment. Subtract it before
        // checking the length so a large table64 offset cannot wrap.
        x64_cmp_rr(a,true,RAX,RCX);
        x64_jcc(a,CC_A,trap);
        x64_sub_rr(a,true,RCX,RAX);
        x64_cmp_ri(a,true,RCX,el.items_len as i32);
        x64_jcc(a,CC_B,trap);
        if spectre { store_fence(a); }
        if a.native_gc { x64_table_base(a,m,el.table_idx); }
        else { x64_mov_rm(a,true,RDI,RDX,0); }
        x64_shift_imm(a,true,4,RAX,3);
        x64_add_rr(a,true,RDI,RAX);
        for j in el.items_len {
            x64_push(a,RDI);
            if !store_const_expr(a,m,m.elem_exprs[el.items_start+j],plan,failed,null_trap,spectre) { return false; }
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

fn store_check_ref(a: X64Asm&, m: const wdec::Module&, idx: u32, slot: u32, trap: i64, spectre: bool) {
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_E,trap);
    if spectre { store_fence(a); }
    x64_mov_rm(a,false,RDX,RAX,16);
    store_match_type(a,m,wtype::HeapType { wtype::HeapKind.Defined,idx },slot,trap,spectre);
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

fn store_table_bulk(a: X64Asm&, m: const wdec::Module&, dst: u32, src: u32, fill: bool, trap: i64, spectre: bool, native: bool = false) {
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
    if native {
        x64_table_range(a,m,dst,RDI,trap);
        if !fill { x64_table_range(a,m,src,RSI,trap); }
    } else {
        store_table_range(a,dst,RDI,dst64,trap);
        if !fill { store_table_range(a,src,RSI,src64,trap); }
    }
    if spectre { store_fence(a); }
    if fill { a.code.append("\xf3\x48\xab"); } // rep stosq
    else {
        x64_shift_imm(a,true,4,RCX,3);
        x64_memmove(a);
    }
}

fn store_table_init(a: X64Asm&, m: const wdec::Module&, seg: u32, dst: u32,
    offset: i64, trap: i64, spectre: bool, native: bool = false) {
    let dt,_ = wdec::mod_table_type(m,dst);
    x64_pop(a,RCX);
    x64_mov_rr(a,false,RCX,RCX);
    x64_pop(a,RSI);
    x64_mov_rr(a,false,RSI,RSI);
    x64_pop(a,RDI);
    if native { x64_table_range(a,m,dst,RDI,trap); }
    else { store_table_range(a,dst,RDI,dt.index_type == wtype::IndexType.I64,trap); }
    segment_range(a,m,seg,m.elements[seg].items_len as u32,1,trap,spectre);
    if native && offset >= 0 {
        if a.native_program { x64_mov_rodata_addr(a,RDX,offset); }
        else { x64_lea_rip(a,RDX,2,offset); }
        x64_shift_imm(a,true,4,RSI,3);
        x64_add_rr(a,true,RSI,RDX);
        a.code.append("\xf3\x48\xa5"); // rep movsq
    } else { store_elements(a,offset,false); }
}
