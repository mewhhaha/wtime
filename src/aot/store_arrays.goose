namespace waot;

import types.types;
import decode.module;
import aot.x64_asm;
import aot.store_calls;

// Store ABI 5 arrays have a four-byte canonical header, a u32 length,
// then packed elements. Slots in a table still use full reference words.
fn array_width(s: wtype::StorageType) -> u8 {
    if s.kind == wtype::StorageKind.I8 { return 1; }
    if s.kind == wtype::StorageKind.I16 { return 2; }
    let v = s.val_type;
    if v.kind == wtype::ValKind.I64 || v.kind == wtype::ValKind.F64 ||
        (v.kind == wtype::ValKind.Ref && v.ref_type.heap.kind == wtype::HeapKind.Func) { return 8; }
    return 4;
}

fn array_compressed(s: wtype::StorageType) -> bool {
    return s.kind == wtype::StorageKind.Val && s.val_type.kind == wtype::ValKind.Ref && array_width(s) == 4;
}

// The low two bits distinguish aligned heap pointers from immediate
// values. The heap base is aligned to 8 GiB, so dropping bit zero
// leaves the remaining address offset in one u32.
fn array_compress(a: X64Asm&, reg: u8) {
    let done = x64_new_label(a);
    x64_mov_ri32(a,R10,3);
    x64_test_rr(a,false,reg,R10);
    x64_jcc(a,CC_NE,done);
    x64_shift_imm(a,true,5,reg,1);
    x64_bind(a,done);
}

fn array_expand(a: X64Asm&, external: bool) {
    let done = x64_new_label(a);
    let heap = x64_new_label(a);
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_E,done);
    x64_mov_ri32(a,R10,3);
    x64_test_rr(a,false,RAX,R10);
    x64_jcc(a,CC_E,heap);
    if external {
        let tagged = x64_new_label(a);
        x64_mov_ri64(a,RCX,0x5754493300000000);
        x64_mov_ri32(a,R10,1);
        x64_test_rr(a,false,RAX,R10);
        x64_jcc(a,CC_NE,tagged);
        x64_mov_ri64(a,RCX,0x5754455800000000);
        x64_bind(a,tagged);
        x64_or_rr(a,true,RAX,RCX);
    }
    x64_jmp(a,done);
    x64_bind(a,heap);
    x64_mov_rm(a,true,R10,R15,144);
    x64_mov_rm(a,true,R10,R10,16);
    x64_add_rr(a,true,RAX,RAX);
    x64_add_rr(a,true,RAX,R10);
    x64_bind(a,done);
}

fn array_write(a: X64Asm&, width: u8) {
    if width == 1 { x64_store_idx8(a,RDI,RCX,RAX); }
    else if width == 2 { x64_store_idx16(a,RDI,RCX,RAX); }
    else if width == 4 { x64_store_idx32(a,RDI,RCX,RAX); }
    else { x64_store_idx64(a,RDI,RCX,RAX); }
}

// RSI is the element count. Return the object in RDX and the first
// element address in RDI. The caller must initialize the entire payload.
fn array_alloc(a: X64Asm&, width: u8, slot: u32, count: u32, failed: i64, spectre: bool) {
    // align8(header + length * width), with a zero-extended i32 length.
    x64_mov_ri32(a,RCX,width);
    x64_imul_rr(a,true,RCX,RSI);
    x64_add_ri(a,true,RCX,15);
    x64_mov_ri64(a,R10,0xfffffffffffffff8);
    x64_and_rr(a,true,RCX,R10);
    x64_mov_rm(a,true,R11,R15,144);
    x64_mov_rm(a,true,RDX,R11,0);
    x64_add_rr(a,true,RCX,RDX);
    x64_jcc(a,CC_B,failed);
    x64_mov_rm(a,true,R10,R11,8);
    x64_cmp_rr(a,true,RCX,R10);
    x64_jcc(a,CC_A,failed);
    if spectre { store_fence(a); }
    x64_mov_mr(a,true,R11,0,RCX);
    x64_mov_rm(a,true,R10,R15,152);
    x64_mov_rm(a,false,RAX,R10,(4*(count+slot)) as i32);
    x64_mov_mr(a,false,RDX,0,RAX);
    x64_mov_mr(a,false,RDX,4,RSI);
    x64_mov_rr(a,true,RDI,RDX);
    x64_add_ri(a,true,RDI,8);
}

fn array_fill(a: X64Asm&, width: u8) {
    if width == 1 { a.code.append("\xf3\xaa"); }
    else if width == 2 { a.code.append("\xf3\x66\xab"); }
    else if width == 4 { a.code.append("\xf3\xab"); }
    else { a.code.append("\xf3\x48\xab"); }
}

// All three constructors consume the operand stack and leave the
// resulting reference in RAX. The same lowering runs in const expressions.
fn store_array_new(a: X64Asm&, m: const wdec::Module&, ins: wdec::Instruction,
    slot: u32, count: u32, failed: i64, spectre: bool) {
    let storage = m.fields[m.subtypes[ins.a].start1].storage;
    let width = array_width(storage);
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
            x64_pop(a,RAX);
            if array_compressed(storage) { array_compress(a,RAX); }
            x64_sub_ri(a,true,RCX,width as i32);
            array_write(a,width);
            x64_jcc(a,CC_NE,loop_lbl);
        }
    } else {
        if ins.opcode == 0xfb06 {
            x64_pop(a,RAX);
            if array_compressed(storage) { array_compress(a,RAX); }
        } else { x64_xor_rr(a,false,RAX,RAX); }
        x64_mov_rr(a,true,RCX,RSI);
        array_fill(a,width);
    }
    x64_mov_rr(a,true,RAX,RDX);
}

fn store_array_access(a: X64Asm&, m: const wdec::Module&, ins: wdec::Instruction,
    null_trap: i64, bounds: i64, spectre: bool) {
    let op = ins.opcode;
    if op == 0xfb0e { x64_pop(a,RAX); }
    if op != 0xfb0f { x64_pop(a,RCX); }
    x64_pop(a,RDI);
    x64_test_rr(a,true,RDI,RDI);
    x64_jcc(a,CC_E,null_trap);
    if spectre { store_fence(a); }
    x64_mov_rm(a,false,RDX,RDI,4);
    if op == 0xfb0f { x64_push(a,RDX); return; }
    let storage = m.fields[m.subtypes[ins.a].start1].storage;
    let width = array_width(storage);
    x64_mov_rr(a,false,RCX,RCX);
    x64_cmp_rr(a,false,RCX,RDX);
    x64_jcc(a,CC_AE,bounds);
    if spectre { store_fence(a); }
    x64_add_ri(a,true,RDI,8);
    x64_mov_ri32(a,R10,width);
    x64_imul_rr(a,true,RCX,R10);
    if op == 0xfb0e {
        if array_compressed(storage) { array_compress(a,RAX); }
        array_write(a,width);
        return;
    }
    if width == 1 {
        if op == 0xfb0c { x64_load_idx8_sx(a,false,RAX,RDI,RCX); }
        else { x64_load_idx8_zx(a,RAX,RDI,RCX); }
    } else if width == 2 {
        if op == 0xfb0c { x64_load_idx16_sx(a,false,RAX,RDI,RCX); }
        else { x64_load_idx16_zx(a,RAX,RDI,RCX); }
    } else if width == 4 {
        x64_load_idx32(a,RAX,RDI,RCX);
        if array_compressed(storage) { array_expand(a,storage.val_type.ref_type.heap.kind == wtype::HeapKind.Extern); }
    } else { x64_load_idx64(a,RAX,RDI,RCX); }
    x64_push(a,RAX);
}

// Consume a reference and index. Check the full range in element units
// before turning it into a byte address. RCX holds the unsigned length.
fn array_range(a: X64Asm&, dst: u8, width: u8, null_trap: i64, bounds: i64, spectre: bool) {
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
    x64_mov_ri32(a,R10,width);
    x64_imul_rr(a,true,R8,R10);
    x64_add_rr(a,true,dst,R8);
    x64_add_ri(a,true,dst,8);
}

fn store_array_bulk(a: X64Asm&, m: const wdec::Module&, ins: wdec::Instruction,
    null_trap: i64, bounds: i64, spectre: bool) {
    let storage = m.fields[m.subtypes[ins.a].start1].storage;
    let width = array_width(storage);
    let fill = ins.opcode == 0xfb10;
    x64_pop(a,RCX);
    x64_mov_rr(a,false,RCX,RCX);
    if fill { x64_pop(a,RAX); }
    else {
        // Both null checks precede either bounds check.
        x64_mov_rm(a,true,RAX,RSP,24);
        x64_test_rr(a,true,RAX,RAX);
        x64_jcc(a,CC_E,null_trap);
        array_range(a,RSI,width,null_trap,bounds,spectre);
    }
    array_range(a,RDI,width,null_trap,bounds,spectre);
    if spectre { store_fence(a); }
    if fill {
        if array_compressed(storage) { array_compress(a,RAX); }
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
