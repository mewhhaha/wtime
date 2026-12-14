namespace waot;

import types.types;
import decode.module;
import aot.x64_asm;
import aot.store_calls;
import aot.store_layout;

// The low two bits distinguish aligned heap pointers from immediate
// values. The heap base is aligned to 8 GiB, so dropping bit zero
// leaves the remaining address offset in one u32.
fn gc_compress(a: X64Asm&, reg: u8) {
    let done = x64_new_label(a);
    x64_mov_ri32(a,R10,3);
    x64_test_rr(a,false,reg,R10);
    x64_jcc(a,CC_NE,done);
    x64_shift_imm(a,true,5,reg,1);
    x64_bind(a,done);
}

fn gc_expand(a: X64Asm&, external: bool) {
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

fn gc_write(a: X64Asm&, width: u8) {
    if width == 1 { x64_store_idx8(a,RDI,RCX,RAX); }
    else if width == 2 { x64_store_idx16(a,RDI,RCX,RAX); }
    else if width == 4 { x64_store_idx32(a,RDI,RCX,RAX); }
    else { x64_store_idx64(a,RDI,RCX,RAX); }
}

// Reserve RCX aligned bytes. Structs keep the upper header word
// zero while arrays overwrite it with their length.
fn gc_reserve(a: X64Asm&, slot: u32, count: u32, failed: i64, spectre: bool) {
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
    x64_mov_mr(a,true,RDX,0,RAX);
}

// RDI points to a payload and RCX is the byte offset into it.
fn gc_read(a: X64Asm&, storage: wtype::StorageType, signed: bool) {
    let width = gc_width(storage);
    if width == 1 {
        if signed { x64_load_idx8_sx(a,false,RAX,RDI,RCX); }
        else { x64_load_idx8_zx(a,RAX,RDI,RCX); }
    } else if width == 2 {
        if signed { x64_load_idx16_sx(a,false,RAX,RDI,RCX); }
        else { x64_load_idx16_zx(a,RAX,RDI,RCX); }
    } else if width == 4 {
        x64_load_idx32(a,RAX,RDI,RCX);
        if gc_compressed(storage) { gc_expand(a,storage.val_type.ref_type.heap.kind == wtype::HeapKind.Extern); }
    } else { x64_load_idx64(a,RAX,RDI,RCX); }
    x64_push(a,RAX);
}

// ABI 5 aligns each field to its own width in declaration order.
// All offsets are computed once when lowering the type section.
fn store_struct_new(a: X64Asm&, m: const wdec::Module&, ins: wdec::Instruction,
    offsets: const u32[:], slot: u32, count: u32, failed: i64, spectre: bool) {
    let ty = m.subtypes[ins.a];
    var bytes: u32 = 8;
    if ty.len1 > 0 {
        let last = ty.start1+ty.len1-1;
        bytes = (offsets[last]+gc_width(m.fields[last].storage)+7)&0xfffffff8;
    }
    x64_mov_ri32(a,RCX,bytes);
    gc_reserve(a,slot,count,failed,spectre);
    x64_mov_rr(a,true,RDI,RDX);
    if ins.opcode == 0xfb01 {
        if bytes > 8 {
            x64_add_ri(a,true,RDI,8);
            x64_mov_ri32(a,RCX,(bytes-8)>>3);
            x64_xor_rr(a,false,RAX,RAX);
            a.code.append("\xf3\x48\xab"); // rep stosq
        }
    } else {
        for j in ty.len1 {
            let at = ty.start1+ty.len1-1-j;
            let storage = m.fields[at].storage;
            x64_pop(a,RAX);
            if gc_compressed(storage) { gc_compress(a,RAX); }
            x64_mov_ri32(a,RCX,offsets[at]);
            gc_write(a,gc_width(storage));
        }
    }
    x64_mov_rr(a,true,RAX,RDX);
}

fn store_struct_access(a: X64Asm&, m: const wdec::Module&, ins: wdec::Instruction,
    offsets: const u32[:], null_trap: i64, spectre: bool) {
    let at = m.subtypes[ins.a].start1+ins.b;
    let storage = m.fields[at].storage;
    let write = ins.opcode == 0xfb05;
    if write { x64_pop(a,RAX); }
    x64_pop(a,RDI);
    x64_test_rr(a,true,RDI,RDI);
    x64_jcc(a,CC_E,null_trap);
    if spectre { store_fence(a); }
    x64_mov_ri32(a,RCX,offsets[at]);
    if write {
        if gc_compressed(storage) { gc_compress(a,RAX); }
        gc_write(a,gc_width(storage));
    } else { gc_read(a,storage,ins.opcode == 0xfb03); }
}
