namespace waot;

import std;
import types.types;
import decode.module;
import aot.x64_asm;
import aot.x64_host;

// Store ABI 5 uses R15 for the callee context, R11d for trap status,
// RAX for a scalar result, six argument registers and a Store spill
// pointer. Inside the module we use the normal stack emitter. RBX holds
// the stack address to restore on a trap, including across nested calls.
let STORE_ARGS: u8[6] = [RDI,RSI,RDX,RCX,R8,R9];

fn store_save(a: X64Asm&) {
    x64_push(a,RBX);
    x64_push(a,RBP);
    x64_push(a,R12);
    x64_push(a,R13);
    x64_push(a,R14);
    x64_push(a,R15);
}

fn store_restore(a: X64Asm&) {
    x64_pop(a,R15);
    x64_pop(a,R14);
    x64_pop(a,R13);
    x64_pop(a,R12);
    x64_pop(a,RBP);
    x64_pop(a,RBX);
    x64_ret(a);
}

fn store_mem_regs(a: X64Asm&) {
    x64_mov_rm(a,true,R12,R15,0);
    x64_mov_rm(a,true,R10,R15,24);
    x64_mov_rm(a,true,R13,R10,8);
}

fn store_definition(a: X64Asm&, ty: wtype::SubTypeRec, body: i64, done: i64) {
    store_save(a);
    x64_mov_rr(a,true,RBX,RSP);
    store_mem_regs(a);
    x64_mov_rr(a,true,R14,R15);
    x64_add_ri(a,true,R14,256);
    if ty.len1 > 6 {
        x64_mov_rm(a,true,R10,R15,144);
        x64_mov_rm(a,true,R10,R10,208);
    }
    for i in ty.len1 {
        if i < 6 { x64_push(a,STORE_ARGS[i]); }
        else {
            x64_mov_rm(a,true,RAX,R10,((i-6)*8) as i32);
            x64_push(a,RAX);
        }
    }
    x64_call(a,body);
    if ty.len2 > 0 { x64_pop(a,RAX); }
    x64_xor_rr(a,false,R11,R11);
    x64_jmp(a,done);
}

// Translate the flat export buffers into a call to a Store function.
fn store_export(a: X64Asm&, ty: wtype::SubTypeRec) {
    store_save(a);
    x64_mov_rr(a,true,R15,RDI);
    x64_mov_rr(a,true,R12,RSI);
    x64_mov_rr(a,true,R10,RDX);
    x64_mov_rr(a,true,RBX,RCX);
    x64_mov_rm(a,true,R14,R15,0);
    x64_mov_rm(a,true,RAX,R15,24);
    x64_mov_rm(a,true,R13,RAX,8);
    if ty.len1 > 6 {
        x64_mov_rm(a,true,RBP,R15,144);
        x64_mov_rm(a,true,RAX,RBP,208);
        x64_push(a,RAX);
        x64_mov_rr(a,true,RAX,R10);
        x64_add_ri(a,true,RAX,48);
        x64_mov_mr(a,true,RBP,208,RAX);
    } else { x64_sub_ri(a,true,RSP,8); }
    for i in ty.len1 {
        if i < 6 { x64_mov_rm(a,true,STORE_ARGS[i],R10,(8*i) as i32); }
    }
    a.code.append("\x41\xff\xd4"); // call r12
    if ty.len1 > 6 {
        x64_pop(a,R10);
        x64_mov_mr(a,true,RBP,208,R10);
    } else { x64_add_ri(a,true,RSP,8); }
    if ty.len2 > 0 {
        let skip = x64_new_label(a);
        x64_test_rr(a,false,R11,R11);
        x64_jcc(a,CC_NE,skip);
        x64_mov_mr(a,true,RBX,0,RAX);
        x64_bind(a,skip);
    }
    x64_mov_rr(a,false,RAX,R11);
    store_restore(a);
}

// HostFuncCtx starts with the synthetic memory base and host function
// index. The host callback takes (StoreState*, id, args, results).
fn store_host_tramp(a: X64Asm&, ty: wtype::SubTypeRec) {
    store_save(a);
    let bytes = ((ty.len1*8+15)& -16) as i32;
    x64_sub_ri(a,true,RSP,bytes+8);
    x64_mov_rm(a,true,RBX,R15,16);
    if ty.len1 > 6 { x64_mov_rm(a,true,R10,RBX,208); }
    for i in ty.len1 {
        if i < 6 { x64_mov_mr(a,true,RSP,(i*8) as i32,STORE_ARGS[i]); }
        else {
            x64_mov_rm(a,true,RAX,R10,((i-6)*8) as i32);
            x64_mov_mr(a,true,RSP,(i*8) as i32,RAX);
        }
    }
    x64_mov_rr(a,true,RDI,RBX);
    x64_mov_rm(a,false,RSI,R15,8);
    x64_mov_rr(a,true,RDX,RSP);
    x64_mov_rr(a,true,RCX,RSP);
    x64_add_ri(a,true,RCX,bytes);
    x64_mov_rm(a,true,RAX,RBX,184);
    a.code.append("\xff\xd0"); // call rax
    x64_mov_rr(a,false,R11,RAX);
    if ty.len2 > 0 { x64_mov_rm(a,true,RAX,RSP,bytes); }
    x64_add_ri(a,true,RSP,bytes+8);
    store_restore(a);
}

fn store_import(a: X64Asm&, ty: wtype::SubTypeRec, index: i64, trap: i64) {
    x64_push(a,RBP);
    x64_mov_rr(a,true,RBP,RSP);
    a.code.append("\x48\x83\xe4\xf0"); // and rsp,-16
    x64_push(a,R15);
    x64_push(a,R14);
    // Publish the paused Wasm call site for the host. RBP+8 is the
    // return slot in the caller, RBX is this Store invocation's upper
    // stack bound. Keep the chain node aligned across the host call.
    x64_mov_rm(a,true,R10,R15,144);
    x64_sub_ri(a,true,RSP,32);
    // Indirect calls supply the checked StoreFuncRef in RAX. Keep it
    // in the alignment padding while setting up the argument registers.
    if index < 0 { x64_mov_mr(a,true,RSP,24,RAX); }
    x64_mov_rm(a,true,RAX,R10,72);
    x64_mov_mr(a,true,RSP,0,RAX);
    x64_mov_mr(a,true,RSP,8,RBX);
    x64_mov_rr(a,true,RAX,RBP);
    x64_add_ri(a,true,RAX,8);
    x64_mov_mr(a,true,RSP,16,RAX);
    x64_mov_mr(a,true,R10,72,RSP);
    if ty.len1 > 6 {
        x64_mov_rm(a,true,RAX,R10,208);
        x64_push(a,RAX);
        x64_sub_ri(a,true,RSP,8+(((ty.len1-6)*8+15)& -16) as i32);
        x64_mov_mr(a,true,R10,208,RSP);
    }
    for i in ty.len1 {
        let off = (16+8*(ty.len1-i-1)) as i32;
        if i < 6 { x64_mov_rm(a,true,STORE_ARGS[i],RBP,off); }
        else {
            x64_mov_rm(a,true,RAX,RBP,off);
            x64_mov_mr(a,true,RSP,((i-6)*8) as i32,RAX);
        }
    }
    if index < 0 {
        let extra: i32 = if ty.len1 > 6 { 16+(((ty.len1-6)*8+15)& -16) as i32 } else { 0 };
        x64_mov_rm(a,true,R10,RSP,24+extra);
    } else {
        x64_mov_rm(a,true,R10,R15,160);
        x64_mov_rm(a,true,R10,R10,(8*index) as i32);
    }
    x64_mov_rm(a,true,R15,R10,8);
    x64_mov_rm(a,true,R14,R15,0);
    x64_mov_rm(a,true,RAX,R15,24);
    x64_mov_rm(a,true,R13,RAX,8);
    x64_mov_rm(a,true,RAX,R10,0);
    a.code.append("\xff\xd0");
    if ty.len1 > 6 {
        x64_add_ri(a,true,RSP,8+(((ty.len1-6)*8+15)& -16) as i32);
        x64_pop(a,R10);
    }
    x64_mov_rm(a,true,RDX,RSP,0);
    x64_add_ri(a,true,RSP,32);
    x64_pop(a,R14);
    x64_pop(a,R15);
    x64_mov_rm(a,true,RCX,R15,144);
    x64_mov_mr(a,true,RCX,72,RDX);
    if ty.len1 > 6 {
        x64_mov_mr(a,true,RCX,208,R10);
    }
    x64_test_rr(a,false,R11,R11);
    x64_jcc(a,CC_NE,trap);
    store_mem_regs(a);
    x64_mov_rr(a,true,RSP,RBP);
    x64_pop(a,RBP);
    host_return(a,ty.len1 as i32,ty.len2 > 0);
}

fn store_grow(a: X64Asm&, wide: bool) {
    x64_pop(a,RDX);
    if !wide { x64_mov_rr(a,false,RDX,RDX); }
    x64_push(a,RBP);
    x64_mov_rr(a,true,RBP,RSP);
    a.code.append("\x48\x83\xe4\xf0");
    x64_mov_rm(a,true,RDI,R15,144);
    x64_mov_rm(a,true,RSI,R15,24);
    x64_mov_rm(a,true,RAX,RDI,144);
    a.code.append("\xff\xd0");
    x64_mov_rr(a,true,RSP,RBP);
    x64_pop(a,RBP);
    store_mem_regs(a);
    x64_push(a,RAX);
}

fn store_debit(a: X64Asm&, cost: u64, trap: i64) {
    if cost == 0 { return; }
    x64_mov_rm(a,true,R10,R15,144);
    x64_mov_rm(a,true,RAX,R10,232);
    x64_sub_ri(a,true,RAX,cost as i32);
    x64_jcc(a,CC_B,trap);
    x64_mov_mr(a,true,R10,232,RAX);
}

// Only for Store modules compiled with the Spectre profile. Emit the
// barrier after the unsigned range check and before any data access.
fn store_fence(a: X64Asm&) {
    a.code.append("\x0f\xae\xe8"); // lfence
}

// The host installs a pointer to a 32-bit trap word for every Store.
// Generated modules may move between engines with different epoch settings.
fn store_poll_interrupt(a: X64Asm&, done: i64) {
    if done < 0 { return; }
    x64_mov_rm(a,true,R11,R15,216);
    x64_mov_rm(a,false,R11,R11,0);
    x64_test_rr(a,false,R11,R11);
    x64_jcc(a,CC_NE,done);
}
