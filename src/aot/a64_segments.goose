namespace waot;

import binary;
import types.types;
import decode.module;
import aot.a64_asm;
import aot.a64_host;
import aot.native_exceptions;
import aot.table_refs;

// Per-instance drop flags follow the global slots. Active and declarative
// segments are always empty after initialization.
fn a64_segment(a: A64Asm&, m: const wdec::Module&, index: u32, elem: bool, drop: bool) {
    let pos = if elem { index as u64 } else { (m.elements.len as u64)+(index as u64) };
    a64_mov_imm64(a,0,native_drop_offset(m)+pos);
    if drop {
        a64_mov_imm64(a,1,1);
        a64_emit(a,0x38206AA1); // strb w1,[x21,x0]
    } else { a64_emit(a,0x38606AA0); } // ldrb w0,[x21,x0]
}

fn a64_span_check(a: A64Asm&, offset: u32, count: u32, limit: u32, trap: i64) {
    a64_cmp(a,offset,limit,8,trap);
    a64_sub_rr(a,true,17,limit,offset);
    a64_cmp(a,count,17,8,trap);
}

fn a64_init_segment(a: A64Asm&, m: const wdec::Module&, seg: u32, table: u32, elem: bool, trap: i64) -> bool {
    let passive = if elem { m.elements[seg].mode == wdec::SegmentModeKind.Passive }
        else { m.data[seg].mode == wdec::SegmentModeKind.Passive };
    a64_mov_imm64(a,4,0);
    if passive {
        let empty = a64_new_label(a);
        a64_segment(a,m,seg,elem,false);
        a64_cmp(a,0,31,1,empty);
        if elem {
            let el = m.elements[seg];
            var bytes: u8[>..] = [];
            for i in el.items_len {
                let v,ok = table_ref(m,m.elem_exprs[el.items_start+i]);
                if !ok { return false; }
                binary::write_u64le(bytes,v);
            }
            if bytes.len > 0 { a64_rodata(a,5,bytes); }
            a64_mov_imm64(a,4,el.items_len as u64);
        } else {
            let data = wdec::mod_slice(m,m.data[seg].bytes);
            if data.len > 0 { a64_rodata(a,5,data); }
            a64_mov_imm64(a,4,data.len as u64);
        }
        a64_bind(a,empty);
    }
    a64_pop_x22(a,2);
    a64_pop_x22(a,1);
    a64_pop_x22(a,0);
    a64_mov_rr(a,false,2,2);
    a64_mov_rr(a,false,1,1);
    a64_span_check(a,1,2,4,trap);
    if elem {
        if m.tables[table].ty.index_type == wtype::IndexType.I32 { a64_mov_rr(a,false,0,0); }
        a64_ldr64_uoff(a,3,24,table*24+8);
        a64_span_check(a,0,2,3,trap);
        a64_ldr64_uoff(a,3,24,table*24);
        a64_emit(a,0xD37DF000); // lsl x0,x0,#3
        a64_emit(a,0xD37DF021);
        a64_emit(a,0xD37DF042);
        a64_add_rr(a,true,0,0,3);
    } else {
        if m.memories[table].index_type == wtype::IndexType.I32 { a64_mov_rr(a,false,0,0); }
        a64_address(a,table,0,2,trap);
    }
    a64_add_rr(a,true,1,1,5);
    a64_copy(a,false,false);
    return true;
}

fn a64_table_bulk(a: A64Asm&, m: const wdec::Module&, op: u16, dst: u32, src: u32, trap: i64) {
    let wide = m.tables[dst].ty.index_type == wtype::IndexType.I64;
    let copy = op == 0xFC0E;
    let grow = op == 0xFC0F;
    let off = dst*24;
    a64_ldr64_uoff(a,4,24,off+8);
    if op == 0xFC10 { a64_push_x22(a,4); return; }
    a64_pop_x22(a,2);
    a64_pop_x22(a,1);
    if !wide || (copy && m.tables[src].ty.index_type == wtype::IndexType.I32) { a64_mov_rr(a,false,2,2); }
    let done = a64_new_label(a);
    if grow {
        let accepted = a64_new_label(a);
        a64_ldr64_uoff(a,3,24,off+16);
        a64_sub_rr(a,true,3,3,4);
        a64_cmp(a,2,3,9,accepted);
        a64_mov_imm64(a,0,if wide { 0xffffffffffffffff } else { 0xffffffff });
        a64_push_x22(a,0);
        a64_b(a,done);
        a64_bind(a,accepted);
        a64_push_x22(a,4);
        a64_mov_rr(a,true,0,4);
        a64_add_rr(a,true,3,4,2);
        a64_str64_uoff(a,3,24,off+8);
    } else {
        a64_pop_x22(a,0);
        if !wide { a64_mov_rr(a,false,0,0); }
        a64_span_check(a,0,2,4,trap);
    }
    a64_ldr64_uoff(a,3,24,off);
    a64_emit(a,0xD37DF000);
    a64_add_rr(a,true,0,0,3);
    if copy {
        if m.tables[src].ty.index_type == wtype::IndexType.I32 { a64_mov_rr(a,false,1,1); }
        a64_ldr64_uoff(a,3,24,src*24+8);
        a64_span_check(a,1,2,3,trap);
        a64_ldr64_uoff(a,3,24,src*24);
        a64_emit(a,0xD37DF021);
        a64_emit(a,0xD37DF042);
        a64_add_rr(a,true,1,1,3);
        a64_copy(a,false,true);
    } else {
        let fill = a64_new_label(a);
        a64_cmp(a,2,31,0,done);
        a64_bind(a,fill);
        a64_emit(a,0xF8008401); // str x1,[x0],#8
        a64_sub_imm(a,true,2,2,1);
        a64_cmp(a,2,31,1,fill);
    }
    a64_bind(a,done);
}
