namespace waot;

import types.types;
import decode.module;
import aot.a64_asm;
import aot.a64_host;
import aot.a64_store_abi;

// Store atomics use the live memory descriptor, including for aliases
// imported by another module. X1 holds the checked address, X2 the value
// or expected value and X3 the replacement or signed timeout.
fn arm_store_atomic(a: A64Asm&, m: const wdec::Module&, ins: wdec::Instruction) {
    let sub = ins.opcode-0xfe00;
    if sub == 3 { a64_emit(a,0xd5033bbf); return; } // dmb ish
    let mt,_ = wdec::mod_memory_type(m,ins.b);
    if (sub == 1 || sub == 2) && !mt.shared { a64_b(a,a.traps[1]); return; }

    let sizes: u32[7] = [2,3,0,1,0,1,2];
    let size: u32 = if sub >= 16 { sizes[(sub-16)%7] } else if sub == 2 { 3 } else { 2 };
    let kind: u16 = if sub >= 16 { (sub-16)/7 } else { 0 };
    if kind == 8 || sub == 1 || sub == 2 { a64_pop_x22(a,3); }
    if kind != 0 || sub < 3 { a64_pop_x22(a,2); }
    a64_pop_x22(a,1);
    if mt.index_type == wtype::IndexType.I32 { a64_mov_rr(a,false,1,1); }
    if ins.u64_val != 0 {
        a64_mov_imm64(a,4,ins.u64_val);
        a64_emit(a,0xab040021); // adds x1,x1,x4
        a64_bcond(a,2,a.traps[2]);
    }
    let bytes = (1 as u64)<<size;
    if size != 0 {
        a64_mov_imm64(a,4,bytes-1);
        a64_and(a,true,5,1,4);
        a64_cmp(a,5,31,1,a.traps[13]);
    }
    a64_mov_imm64(a,4,bytes);
    a64_address(a,ins.b,1,4,a.traps[2]);
    if sub < 3 {
        if mt.shared {
            if sub != 2 { a64_mov_rr(a,false,2,2); }
            a64_mov_imm64(a,4,if sub == 2 { 1 } else { 0 });
            arm_store_service(a,if sub == 0 { 160 } else { 152 },false);
        } else { a64_mov_imm64(a,0,0); } // notify on private memory
        a64_push_x22(a,0);
        return;
    }
    let width = size<<30;
    if kind == 0 { a64_emit(a,width|0x08dffc25); } // ldar w5/x5,[x1]
    else if kind == 1 { a64_emit(a,width|0x089ffc22); return; } // stlr w2/x2,[x1]
    else {
        let retry = a64_new_label(a);
        let done = a64_new_label(a);
        if kind == 8 && size < 3 {
            a64_mov_imm64(a,4,((1 as u64)<<(8*bytes))-1);
            a64_and(a,true,2,2,4);
        }
        a64_bind(a,retry);
        a64_emit(a,width|0x085ffc25); // ldaxr w5/x5,[x1]
        if kind == 2 { a64_add_rr(a,true,7,5,2); }
        else if kind == 3 { a64_sub_rr(a,true,7,5,2); }
        else if kind == 4 { a64_and(a,true,7,5,2); }
        else if kind == 5 { a64_orr(a,true,7,5,2); }
        else if kind == 6 { a64_eor(a,true,7,5,2); }
        else if kind == 7 { a64_mov_rr(a,true,7,2); }
        else {
            let equal = a64_new_label(a);
            a64_cmp(a,5,2,0,equal);
            a64_emit(a,0xd5033f5f); // clrex on mismatch
            a64_b(a,done);
            a64_bind(a,equal);
            a64_mov_rr(a,true,7,3);
        }
        a64_emit(a,width|0x0806fc27); // stlxr w6,w7/x7,[x1]
        a64_cmp(a,6,31,1,retry);
        a64_bind(a,done);
    }
    a64_push_x22(a,5);
}
