namespace waot;

import types.types;
import aot.store_layout;
import decode.module;
import aot.x64_asm;
import aot.store_calls;
import aot.store_gc;

// RSI is the element count. Return the object in RDX and the first
// element address in RDI. The caller must initialize the entire payload.
fn array_alloc(a: X64Asm&, width: u8, slot: u32, count: u32, failed: i64, spectre: bool) {
    // align8(header + length * width), with a zero-extended i32 length.
    x64_mov_ri32(a,RCX,width);
    x64_imul_rr(a,true,RCX,RSI);
    x64_add_ri(a,true,RCX,15);
    x64_mov_ri64(a,R10,0xfffffffffffffff8);
    x64_and_rr(a,true,RCX,R10);
    gc_reserve(a,slot,count,failed,spectre);
    x64_mov_mr(a,false,RDX,4,RSI);
    x64_mov_rr(a,true,RDI,RDX);
    x64_add_ri(a,true,RDI,8);
}

fn array_fill(a: X64Asm&, width: u8) {
    if width == 1 { a.code.append("\xf3\xaa"); }
    else if width == 2 { a.code.append("\xf3\x66\xab"); }
    else if width == 4 { a.code.append("\xf3\xab"); }
    else if width == 16 {
        let done = x64_new_label(a);
        let repeat = x64_new_label(a);
        x64_test_rr(a,true,RCX,RCX);
        x64_jcc(a,CC_E,done);
        x64_bind(a,repeat);
        x64_vector_move(a,true,0,RDI,0);
        x64_add_ri(a,true,RDI,16);
        x64_sub_ri(a,true,RCX,1);
        x64_jcc(a,CC_NE,repeat);
        x64_bind(a,done);
    } else { a.code.append("\xf3\x48\xab"); }
}

// All three constructors consume the operand stack and leave the
// resulting reference in RAX. The same lowering runs in const expressions.
fn store_array_new(a: X64Asm&, m: const wdec::Module&, ins: wdec::Instruction,
    slot: u32, count: u32, failed: i64, spectre: bool) {
    let storage = m.fields[m.subtypes[ins.a].start1].storage;
    let width = gc_width(m,storage);
    if ins.opcode == 0xfb08 { x64_mov_ri32(a,RSI,ins.b); }
    else {
        x64_pop(a,RSI);
        x64_mov_rr(a,false,RSI,RSI);
    }
    array_alloc(a,width,slot,count,failed,spectre);
    if ins.opcode == 0xfb08 {
        // Fixed elements are popped last-to-first.
        if ins.b > 0 {
            let loop_lbl = x64_new_label(a);
            x64_mov_ri64(a,RCX,(ins.b as u64)*(width as u64));
            x64_bind(a,loop_lbl);
            gc_pop(a,width);
            if gc_compressed(m,storage) { gc_compress(a,RAX); }
            x64_sub_ri(a,true,RCX,width as i32);
            gc_write(a,width);
            x64_jcc(a,CC_NE,loop_lbl);
        }
    } else {
        if ins.opcode == 0xfb06 {
            gc_pop(a,width);
            if gc_compressed(m,storage) { gc_compress(a,RAX); }
        } else if width == 16 { a.code.append("\x66\x0f\xef\xc0"); } // pxor xmm0,xmm0
        else { x64_xor_rr(a,false,RAX,RAX); }
        x64_mov_rr(a,true,RCX,RSI);
        array_fill(a,width);
    }
    x64_mov_rr(a,true,RAX,RDX);
}

fn store_array_access(a: X64Asm&, m: const wdec::Module&, ins: wdec::Instruction,
    null_trap: i64, bounds: i64, spectre: bool) {
    let op = ins.opcode;
    if op == 0xfb0e { gc_pop(a,gc_width(m,m.fields[m.subtypes[ins.a].start1].storage)); }
    if op != 0xfb0f { x64_pop(a,RCX); }
    x64_pop(a,RDI);
    x64_test_rr(a,true,RDI,RDI);
    x64_jcc(a,CC_E,null_trap);
    if spectre { store_fence(a); }
    x64_mov_rm(a,false,RDX,RDI,4);
    if op == 0xfb0f { x64_push(a,RDX); return; }
    let storage = m.fields[m.subtypes[ins.a].start1].storage;
    let width = gc_width(m,storage);
    x64_mov_rr(a,false,RCX,RCX);
    x64_cmp_rr(a,false,RCX,RDX);
    x64_jcc(a,CC_AE,bounds);
    if spectre { store_fence(a); }
    if op == 0xfb0e && gc_compressed(m,storage) { gc_mark_card(a); }
    x64_add_ri(a,true,RDI,8);
    x64_mov_ri32(a,R10,width);
    x64_imul_rr(a,true,RCX,R10);
    if op == 0xfb0e {
        if gc_compressed(m,storage) { gc_compress(a,RAX); }
        gc_write(a,width);
        return;
    }
    gc_read(m,a,storage,op == 0xfb0c);
}

// Consume a reference and index. Check the full range in element units
// before turning it into a byte address. RCX holds the unsigned length.
fn array_range(a: X64Asm&, dst: u8, width: u8, null_trap: i64, bounds: i64, spectre: bool, mark: bool = false) {
    x64_pop(a,R8);
    x64_mov_rr(a,false,R8,R8);
    x64_pop(a,dst);
    x64_test_rr(a,true,dst,dst);
    x64_jcc(a,CC_E,null_trap);
    if spectre { store_fence(a); }
    x64_mov_rm(a,false,R9,dst,4);
    x64_mov_rr(a,true,R10,R8);
    x64_add_rr(a,true,R10,RCX);
    x64_cmp_rr(a,true,R10,R9);
    x64_jcc(a,CC_A,bounds);
    if mark { gc_mark_card(a); }
    x64_mov_ri32(a,R10,width);
    x64_imul_rr(a,true,R8,R10);
    x64_add_rr(a,true,dst,R8);
    x64_add_ri(a,true,dst,8);
}

fn store_array_bulk(a: X64Asm&, m: const wdec::Module&, ins: wdec::Instruction,
    null_trap: i64, bounds: i64, spectre: bool) {
    let storage = m.fields[m.subtypes[ins.a].start1].storage;
    let width = gc_width(m,storage);
    let fill = ins.opcode == 0xfb10;
    x64_pop(a,RCX);
    x64_mov_rr(a,false,RCX,RCX);
    if fill { gc_pop(a,width); }
    else {
        // Both null checks precede either bounds check.
        x64_mov_rm(a,true,RAX,RSP,24);
        x64_test_rr(a,true,RAX,RAX);
        x64_jcc(a,CC_E,null_trap);
        array_range(a,RSI,width,null_trap,bounds,spectre);
    }
    array_range(a,RDI,width,null_trap,bounds,spectre,gc_compressed(m,storage));
    if spectre { store_fence(a); }
    if fill {
        if gc_compressed(m,storage) { gc_compress(a,RAX); }
        array_fill(a,width);
    } else {
        x64_mov_ri32(a,R10,width);
        x64_imul_rr(a,true,RCX,R10);
        x64_memmove(a);
    }
}

fn store_i31(a: X64Asm&, op: u16, null_trap: i64) {
    x64_pop(a,RAX);
    if op == 0xfb1c {
        x64_add_rr(a,false,RAX,RAX);
        x64_add_ri(a,false,RAX,1);
    } else {
        x64_test_rr(a,false,RAX,RAX);
        x64_jcc(a,CC_E,null_trap);
        x64_shift_imm(a,false,if op == 0xfb1d { 7 } else { 5 },RAX,1);
    }
    x64_push(a,RAX);
}
