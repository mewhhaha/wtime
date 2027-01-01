namespace waot;

import std;
import types.types;
import decode.module;
import aot.x64_asm;
import aot.store_layout;
import aot.store_calls;

fn store_throw(a: X64Asm&, m: const wdec::Module&, ins: wdec::Instruction,
    null_trap: i64, alloc_fail: i64, handler: i64) {
    if ins.opcode == 10 {
        x64_pop(a,RAX);
        x64_test_rr(a,true,RAX,RAX);
        x64_jcc(a,CC_E,null_trap);
    } else {
        let tag,_ = wdec::mod_tag_type(m,ins.a);
        let ty = m.subtypes[tag.function];
        var offsets: i32[>..] = [];
        let size = store_payload(m,ty,offsets);
        // The allocator owns the record and writes its global tag ID.
        // Payload values stay on the guest stack during the SysV call.
        x64_mov_rm(a,true,RDI,R15,144);
        x64_mov_rm(a,true,RSI,R15,176);
        x64_mov_rm(a,false,RSI,RSI,(4*ins.a) as i32);
        x64_mov_ri32(a,RDX,size as u32);
        x64_mov_rm(a,true,RAX,RDI,168);
        x64_mov_rr(a,true,R12,RSP);
        a.code.append("\x48\x83\xe4\xf0"); // and rsp,-16
        x64_sub_ri(a,true,RSP,96);
        store_host_xmm(a,0,true);
        a.code.append("\xff\xd0"); // call rax
        store_host_xmm(a,0,false);
        x64_mov_rr(a,true,RSP,R12);
        x64_mov_rm(a,true,R12,R15,0);
        x64_test_rr(a,true,RAX,RAX);
        x64_jcc(a,CC_E,alloc_fail);
        for j in ty.len1 {
            let i = ty.len1-1-j;
            let v = m.val_types[ty.start1+i];
            // Values pop in reverse order, but the low word of a vector
            // is at RSP on the guest stack and first in the ABI record.
            x64_pop(a,RCX);
            x64_mov_mr(a,v.kind != wtype::ValKind.I32 && v.kind != wtype::ValKind.F32,RAX,offsets[i],RCX);
            if v.kind == wtype::ValKind.V128 {
                x64_pop(a,RCX);
                x64_mov_mr(a,true,RAX,offsets[i]+8,RCX);
            }
        }
    }
    x64_mov_rm(a,true,RDX,R15,144);
    x64_mov_mr(a,true,RDX,128,RAX);
    x64_jmp(a,handler);
}

// The second word of a record holds its size, and in the low bits whether a
// reference to it exists (1) or nothing needs it any more (2). The allocator
// uses the space of its last record again in the second case. The host sets
// the first bit for the records that it keeps.
fn store_caught(a: X64Asm&, captured: bool) {
    if captured { a.code.append([0x80,0x48,0x04,0x01]); return; } // or byte [rax+4],1
    a.code.append([0xf6,0x40,0x04,0x01]); // test byte [rax+4],1
    a.code.append([0x75,0x04]);           // jne +4
    a.code.append([0x80,0x48,0x04,0x02]); // or byte [rax+4],2
}

// Each matching arm transfers to an enclosing label. Restore the
// protected stack height before pushing the payload, so no operands
// from the failed call or earlier instructions in the try escape.
fn store_catch(a: X64Asm&, m: const wdec::Module&, c: wdec::CatchRec,
    slot: i32, target: i64, spectre: bool) {
    let next = x64_new_label(a);
    x64_mov_rm(a,true,RDX,R15,144);
    x64_mov_rm(a,true,RAX,RDX,128);
    if c.has_tag {
        x64_mov_rm(a,true,RCX,R15,176);
        x64_mov_rm(a,false,RCX,RCX,(4*c.tag) as i32);
        x64_mov_rm(a,false,RSI,RAX,0);
        x64_cmp_rr(a,false,RCX,RSI);
        x64_jcc(a,CC_NE,next);
        if spectre { store_fence(a); }
    }
    x64_xor_rr(a,false,RCX,RCX);
    x64_mov_mr(a,true,RDX,128,RCX);
    store_caught(a,(c.kind&1) != 0);
    x64_mov_rm(a,true,RSP,RBP,slot);
    if c.has_tag {
        let tag,_ = wdec::mod_tag_type(m,c.tag);
        let ty = m.subtypes[tag.function];
        var offsets: i32[>..] = [];
        let _ = store_payload(m,ty,offsets);
        for off,i in offsets {
            let k = m.val_types[ty.start1+i].kind;
            if k == wtype::ValKind.V128 {
                x64_mov_rm(a,true,RCX,RAX,off+8);
                x64_push(a,RCX);
            }
            x64_mov_rm(a,k != wtype::ValKind.I32 && k != wtype::ValKind.F32,RCX,RAX,off);
            x64_push(a,RCX);
        }
    }
    if (c.kind&1) != 0 { x64_push(a,RAX); }
    x64_jmp(a,target);
    x64_bind(a,next);
}
