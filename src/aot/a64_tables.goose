namespace waot;

import std;
import types.types;
import decode.module;
import validate.subtype;
import aot.a64_asm;
import aot.a64_host;
import aot.a64_store_abi;
import aot.table_refs;

// X24 points to the table descriptors. Each stores the base, length
// and maximum. Entries cannot be used directly as branch targets.
fn a64_tables(a: A64Asm&, m: const wdec::Module&, trap: i64, library: bool) -> bool {
    if m.tables.len == 0 { return true; }
    if m.tables.len > 1365 { return false; }
    a64_map(a,(m.tables.len as u64)*24,trap);
    a64_mov_rr(a,true,24,0);
    if library { a64_str64_uoff(a,24,26,LIB_TABLES); }
    for table,i in m.tables {
        let n = table.ty.limits.min;
        let cap = native_table_capacity(m,i);
        if n > 1048576 { return false; }
        let base = (i as u32)*24;
        if cap > 0 { a64_map(a,cap*8,trap); }
        else { a64_mov_imm64(a,0,0); }
        a64_str64_uoff(a,0,24,base);
        a64_mov_imm64(a,1,n);
        a64_str64_uoff(a,1,24,base+8);
        a64_mov_imm64(a,2,cap);
        a64_str64_uoff(a,2,24,base+16);
        if !table.has_init || n == 0 { continue; }
        let value,ok = table_ref(m,table.init);
        if !ok { return false; }
        if value == 0 { continue; }
        a64_mov_imm64(a,2,value);
        let fill = a64_new_label(a);
        a64_bind(a,fill);
        a64_emit(a,0xF8008402); // str x2,[x0],#8
        a64_sub_imm(a,true,1,1,1);
        a64_cmp(a,1,31,1,fill);
    }
    for el in m.elements {
        if el.mode != wdec::SegmentModeKind.Active { continue; }
        let offset,ok = a64_constant(m,el.offset_expr);
        if !ok { return false; }
        let n = m.tables[el.table_idx].ty.limits.min;
        if offset > n || (el.items_len as u64) > n-offset { a64_b(a,a.traps[3]); continue; }
        a64_ldr64_uoff(a,0,24,el.table_idx*24);
        a64_mov_imm64(a,1,offset*8);
        a64_add_rr(a,true,0,0,1);
        for i in el.items_len {
            let v,valid = table_ref(m,m.elem_exprs[el.items_start+i]);
            if !valid { return false; }
            a64_mov_imm64(a,2,v);
            a64_emit(a,0xF8008402);
        }
    }
    return true;
}

// Standalone descriptors have 64-bit lengths. Store instances contain
// pointers to live descriptors with adjacent 32-bit length and capacity.
fn a64_table_field(a: A64Asm&, rd: u32, index: u32, length: bool) {
    if a.store_memory {
        arm_store_table_descriptor(a,index,rd);
        if length { a64_emit(a,0xb9400800|(rd<<5)|rd); }
        else { a64_ldr64_uoff(a,rd,rd,0); }
    } else {
        a64_ldr64_uoff(a,rd,24,index*24+(if length { 8 } else { 0 }));
    }
}

fn a64_table_access(a: A64Asm&, m: const wdec::Module&, index: u32, store: bool, trap: i64) {
    if store { a64_pop_x22(a,1); }
    a64_pop_x22(a,0);
    let ty,_ = wdec::mod_table_type(m,index);
    if ty.index_type == wtype::IndexType.I32 { a64_mov_rr(a,false,0,0); }
    a64_table_field(a,2,index,true);
    a64_cmp(a,0,2,2,trap);
    a64_checked_index(a,0,3); // lo
    a64_spec_barrier(a);
    a64_table_field(a,2,index,false);
    a64_emit(a,0xD37DF000); // lsl x0,x0,#3
    a64_add_rr(a,true,0,2,0);
    if store { a64_str64_uoff(a,1,0,0); }
    else { a64_ldr64_uoff(a,0,0,0); }
}

// A call and a tail transfer can use the same dispatcher. The final
// branch leaves the caller's link register intact.
fn a64_dispatch(a: A64Asm&, m: const wdec::Module&, funcs: const i64[:], labels: const i64[:], trap: i64) {
    for label,t in labels {
        if label < 0 { continue; }
        a64_bind(a,label);
        for target,i in funcs {
            if target < 0 || a.labels[target] < 0 { continue; }
            let ty,ok = wdec::mod_func_type_idx(m,i as u32);
            if !ok || !wval::defined_subtype(m,0,ty,0,t as u32) { continue; }
            let next = a64_new_label(a);
            a64_mov_imm64(a,1,(i+1) as u64);
            a64_cmp(a,0,1,1,next);
            a64_spec_barrier(a);
            a64_b(a,target);
            a64_bind(a,next);
        }
        a64_b(a,trap);
    }
}
