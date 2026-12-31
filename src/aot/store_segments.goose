namespace waot;

import binary;
import types.types;
import aot.store_layout;
import decode.module;
import aot.x64_asm;
import aot.x64_tables;
import aot.store_encode;
import aot.store_calls;
import aot.store_arrays;
import aot.store_gc;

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
    // Append byte segments after element segments in the same index
    // space as the drop flags. Active segments are dropped at init.
    for d in m.data {
        offsets.push(a.rodata.len);
        if d.mode == wdec::SegmentModeKind.Passive {
            a.rodata.append(wdec::mod_slice(m,d.bytes));
        }
    }
    return true;
}

fn segment_base(a: const X64Asm&, m: const wdec::Module&) -> u32 {
    return store_drop_base(m)+(if a.native_program { 768 } else { 0 });
}

fn store_segment_drop(a: X64Asm&, m: const wdec::Module&, seg: u32) {
    x64_mov_ri32(a,RDX,segment_base(a,m)+seg);
    x64_mov_ri32(a,RAX,1);
    x64_store_idx8(a,R15,RDX,RAX);
}

// RSI is a source offset and RCX an element count. A dropped segment
// behaves as an empty segment, including for zero-length copies.
fn segment_range(a: X64Asm&, m: const wdec::Module&, seg: u32, size: u32, stride: u8,
    trap: i64, spectre: bool) {
    let ready = x64_new_label(a);
    x64_mov_ri32(a,RDX,segment_base(a,m)+seg);
    x64_load_idx8_zx(a,RAX,R15,RDX);
    x64_xor_rr(a,false,RDX,RDX);
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_NE,ready);
    x64_mov_ri32(a,RDX,size);
    x64_bind(a,ready);
    x64_mov_ri32(a,R8,stride);
    x64_imul_rr(a,true,R8,RCX);
    x64_add_rr(a,true,R8,RSI);
    x64_cmp_rr(a,true,R8,RDX);
    x64_jcc(a,CC_A,trap);
    if spectre { store_fence(a); }
}

fn store_elements(a: X64Asm&, offset: i64, compress: bool) {
    let done = x64_new_label(a);
    x64_test_rr(a,true,RCX,RCX);
    x64_jcc(a,CC_E,done);
    if offset < 0 {
        x64_mov_rm(a,true,RDX,R15,a.gc_elements);
        x64_add_ri(a,true,RDX,(-1-offset) as i32);
        x64_shift_imm(a,true,4,RSI,3);
        x64_add_rr(a,true,RSI,RDX);
        if compress {
            let again = x64_new_label(a);
            x64_bind(a,again);
            x64_mov_rm(a,true,RAX,RSI,0);
            gc_compress(a);
            a.code.push(0xab); // stosd
            x64_add_ri(a,true,RSI,8);
            x64_sub_ri(a,true,RCX,1);
            x64_jcc(a,CC_NE,again);
        } else { a.code.append("\xf3\x48\xa5"); } // rep movsq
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
    // Static externref segments can contain nulls. Their destination
    // inside an array is a compressed word, unlike a table slot.
    if compress { a.code.push(0xab); } // stosd
    else { a.code.append("\x48\xab"); } // stosq
    x64_add_ri(a,true,RSI,4);
    x64_sub_ri(a,true,RCX,1);
    x64_jcc(a,CC_NE,loop_lbl);
    x64_bind(a,done);
}

fn store_array_segment(a: X64Asm&, m: const wdec::Module&, ins: wdec::Instruction,
    offsets: const i64[:], slot: u32, count: u32, failed: i64, null_trap: i64, bounds: i64, spectre: bool) {
    let storage = m.fields[m.subtypes[ins.a].start1].storage;
    let width = gc_width(m,storage);
    let data = ins.opcode == 0xfb09 || ins.opcode == 0xfb12;
    let init = ins.opcode == 0xfb12 || ins.opcode == 0xfb13;
    let seg = if data { (m.elements.len as u32)+ins.b } else { ins.b };
    let size = if data { wtype::span_len(m.data[ins.b].bytes) } else { m.elements[ins.b].items_len };
    x64_pop(a,RCX);
    x64_mov_rr(a,false,RCX,RCX);
    x64_pop(a,RSI);
    x64_mov_rr(a,false,RSI,RSI);
    if init { array_range(a,RDI,width,null_trap,bounds,spectre,gc_compressed(m,storage)); }
    // Check the entire source before allocating or modifying the destination.
    segment_range(a,m,seg,size as u32,if data { width } else { 1 },bounds,spectre);
    if !init {
        x64_push(a,RSI);
        x64_mov_rr(a,true,RSI,RCX);
        array_alloc(a,width,slot,count,failed,spectre);
        x64_mov_rr(a,true,RCX,RSI);
        x64_pop(a,RSI);
        x64_push(a,RDX);
    }
    if data {
        store_data_bytes(a,offsets[seg],width);
    } else { store_elements(a,offsets[seg],gc_compressed(m,storage)); }
}

fn store_data_bytes(a: X64Asm&, offset: i64, width: u8) {
    if a.native_program { x64_mov_rodata_addr(a,RDX,offset); }
    else { x64_lea_rip(a,RDX,2,offset); }
    x64_add_rr(a,true,RSI,RDX);
    if width > 1 {
        x64_mov_ri32(a,R10,width);
        x64_imul_rr(a,true,RCX,R10);
    }
    a.code.append("\xf3\xa4"); // rep movsb
}

fn store_memory_init(a: X64Asm&, m: const wdec::Module&, data: u32, offsets: const i64[:],
    wide: bool, bounds: i64, spectre: bool) {
    let seg = (m.elements.len as u32)+data;
    x64_pop(a,RCX);
    x64_mov_rr(a,false,RCX,RCX);
    x64_pop(a,RSI);
    x64_mov_rr(a,false,RSI,RSI);
    x64_pop(a,RDI);
    if !wide { x64_mov_rr(a,false,RDI,RDI); }
    x64_mov_rr(a,true,R8,RDI);
    x64_add_rr(a,true,R8,RCX);
    x64_jcc(a,CC_B,bounds);
    if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a,true,0x3B,R8,R15,a.mem0_len_slot); }
    else { x64_cmp_rr(a,true,R8,R13); }
    x64_jcc(a,CC_A,bounds);
    segment_range(a,m,seg,wtype::span_len(m.data[data].bytes) as u32,1,bounds,spectre);
    x64_add_rr(a,true,RDI,R12);
    store_data_bytes(a,offsets[seg],1);
}
