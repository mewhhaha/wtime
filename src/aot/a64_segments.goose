namespace waot;

import binary;
import types.types;
import decode.module;
import aot.a64_asm;
import aot.a64_host;
import aot.a64_tables;
import aot.a64_store_abi;
import aot.native_exceptions;
import aot.table_refs;

// Per-instance drop flags follow the global slots. Active and declarative
// segments are always empty after initialization.
fn a64_segment(a: A64Asm&, m: const wdec::Module&, index: u32, elem: bool, drop: bool) {
    let pos = if elem { index as u64 } else { (m.elements.len as u64)+(index as u64) };
    let base: u32 = if a.store_memory { 28 } else { 21 };
    let offset = if a.store_memory { a.store_drop_base as u64 } else { native_drop_offset(m) };
    a64_mov_imm64(a,0,offset+pos);
    if drop {
        a64_mov_imm64(a,1,1);
        a64_emit(a,0x38206801|(base<<5)); // strb w1,[base,x0]
    } else { a64_emit(a,0x38606800|(base<<5)); } // ldrb w0,[base,x0]
}

fn a64_span_check(a: A64Asm&, offset: u32, count: u32, limit: u32, trap: i64) {
    a64_range(a,offset,count,trap,limit);
}

// X4 is the live source extent in bytes for data or slots for elements.
// Dropped, declarative and active segments all have extent zero.
fn a64_segment_extent(a: A64Asm&, m: const wdec::Module&, seg: u32, elem: bool) {
    let passive = if elem { m.elements[seg].mode == wdec::SegmentModeKind.Passive }
        else { m.data[seg].mode == wdec::SegmentModeKind.Passive };
    a64_mov_imm64(a,4,0);
    if !passive { return; }
    let empty = a64_new_label(a);
    a64_segment(a,m,seg,elem,false);
    a64_cmp(a,0,31,1,empty);
    let count = if elem { m.elements[seg].items_len } else { wdec::mod_slice(m,m.data[seg].bytes).len };
    a64_mov_imm64(a,4,count as u64);
    a64_bind(a,empty);
}

// Load X5 only after any collecting allocation. Passive reference values
// are roots in the instance and may have moved during collection.
fn a64_segment_base(a: A64Asm&, m: const wdec::Module&, seg: u32, elem: bool) -> bool {
    if elem && a.store_memory && a.store_elements[seg] >= 0 {
        a64_ldr64_uoff(a,5,28,184);
        a64_mov_imm64(a,6,a.store_elements[seg] as u64);
        a64_add_rr(a,true,5,5,6);
        return true;
    }
    let key = if elem { seg as i64 } else { m.elements.len+seg };
    if a.segment_offsets.len == 0 { a.segment_offsets.resize(m.elements.len+m.data.len,-1); }
    if a.segment_offsets[key] < 0 {
        if elem {
            let el = m.elements[seg];
            if el.mode != wdec::SegmentModeKind.Passive || el.items_len == 0 { a64_mov_imm64(a,5,0); return true; }
            a.segment_offsets[key] = a.rodata.len;
            for i in el.items_len {
                let v,ok = table_ref(m,m.elem_exprs[el.items_start+i]);
                if !ok { return false; }
                binary::write_u64le(a.rodata,v);
            }
        } else {
            let d = m.data[seg];
            if d.mode != wdec::SegmentModeKind.Passive || d.bytes.start == d.bytes.end { a64_mov_imm64(a,5,0); return true; }
            a.segment_offsets[key] = a.rodata.len;
            a.rodata.append(wdec::mod_slice(m,d.bytes));
        }
    }
    a64_rodata_at(a,5,a.segment_offsets[key]);
    return true;
}

// X0 points at the destination, X1 is the byte offset into X5 and X2
// the number of elements. Both table.init and array operations resolve
// static function entries through the current instance at offset 160.
fn a64_copy_elements(a: A64Asm&, managed: bool, packed: bool) {
    let done = a64_new_label(a);
    let next = a64_new_label(a);
    a64_cmp(a,2,31,0,done);
    a64_add_rr(a,true,1,1,5);
    if !managed { a64_ldr64_uoff(a,5,28,160); }
    a64_bind(a,next);
    a64_emit(a,0xf840842b); // ldr x11,[x1],#8
    if !managed {
        let put = a64_new_label(a);
        a64_cmp(a,11,31,0,put);
        a64_sub_imm(a,true,11,11,1);
        a64_spec_barrier(a);
        a64_emit(a,0xf86b78ab); // ldr x11,[x5,x11,lsl #3]
        a64_bind(a,put);
    }
    if packed {
        arm_compress(a);
        a64_emit(a,0xb800440b); // str w11,[x0],#4
    } else { a64_emit(a,0xf800840b); } // str x11,[x0],#8
    a64_sub_imm(a,true,2,2,1);
    a64_cmp(a,2,31,1,next);
    a64_bind(a,done);
}

fn a64_init_segment(a: A64Asm&, m: const wdec::Module&, seg: u32, table: u32, elem: bool, trap: i64) -> bool {
    let managed = elem && a.store_memory && a.store_elements[seg] >= 0;
    a64_segment_extent(a,m,seg,elem);
    if !a64_segment_base(a,m,seg,elem) { return false; }
    a64_pop_x22(a,2);
    a64_pop_x22(a,1);
    a64_pop_x22(a,0);
    a64_mov_rr(a,false,2,2);
    a64_mov_rr(a,false,1,1);
    a64_span_check(a,1,2,4,trap);
    if elem {
        let tt,_ = wdec::mod_table_type(m,table);
        if tt.index_type == wtype::IndexType.I32 { a64_mov_rr(a,false,0,0); }
        a64_table_field(a,3,table,true);
        a64_span_check(a,0,2,3,trap);
        a64_table_field(a,3,table,false);
        a64_emit(a,0xD37DF000); // lsl x0,x0,#3
        a64_emit(a,0xD37DF021);
        a64_add_rr(a,true,0,0,3);
        if a.store_memory && !managed {
            a64_copy_elements(a,false,false);
            return true;
        }
        a64_emit(a,0xD37DF042);
    } else {
        let mt,_ = wdec::mod_memory_type(m,table);
        if mt.index_type == wtype::IndexType.I32 { a64_mov_rr(a,false,0,0); }
        a64_address(a,table,0,2,trap);
    }
    a64_add_rr(a,true,1,1,5);
    a64_copy(a,false,false);
    return true;
}

fn a64_table_bulk(a: A64Asm&, m: const wdec::Module&, op: u16, dst: u32, src: u32, trap: i64) {
    let tt,_ = wdec::mod_table_type(m,dst);
    let wide = tt.index_type == wtype::IndexType.I64;
    let copy = op == 0xFC0E;
    let grow = op == 0xFC0F;
    if grow && a.store_memory {
        a64_pop_x22(a,3);
        if !wide { a64_mov_rr(a,false,3,3); }
        a64_pop_x22(a,2);
        arm_store_table_descriptor(a,dst,1);
        arm_store_service(a,176,wide);
        a64_push_x22(a,0);
        return;
    }
    let off = dst*24;
    a64_table_field(a,4,dst,true);
    if op == 0xFC10 { a64_push_x22(a,4); return; }
    a64_pop_x22(a,2);
    a64_pop_x22(a,1);
    let source,_ = wdec::mod_table_type(m,if copy { src } else { dst });
    if !wide || (copy && source.index_type == wtype::IndexType.I32) { a64_mov_rr(a,false,2,2); }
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
        a64_spec_barrier(a);
        a64_push_x22(a,4);
        a64_mov_rr(a,true,0,4);
        a64_add_rr(a,true,3,4,2);
        a64_str64_uoff(a,3,24,off+8);
    } else {
        a64_pop_x22(a,0);
        if !wide { a64_mov_rr(a,false,0,0); }
        a64_span_check(a,0,2,4,trap);
    }
    a64_table_field(a,3,dst,false);
    a64_emit(a,0xD37DF000);
    a64_add_rr(a,true,0,0,3);
    if copy {
        if source.index_type == wtype::IndexType.I32 { a64_mov_rr(a,false,1,1); }
        a64_table_field(a,3,src,true);
        a64_span_check(a,1,2,3,trap);
        a64_table_field(a,3,src,false);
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
