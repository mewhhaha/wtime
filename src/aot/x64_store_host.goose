namespace waot;

import aot.x64_asm;
import aot.x64_host;

// Native Store ABI 5 bridge. These primitives are linked only into the
// private process support module of the Linux runner.
fn store_cpu(a: X64Asm&) {
    x64_push(a,RBX);
    x64_xor_rr(a,false,R8,R8);
    let done = x64_new_label(a);
    let features = x64_new_label(a);
    let bmi2 = x64_new_label(a);
    let vectors = x64_new_label(a);
    // The Rust host requires both ABM/LZCNT and BMI1 for mask bit zero.
    x64_mov_ri32(a,RAX,0x80000000);
    a.code.append([0x0f,0xa2]); // cpuid
    x64_cmp_ri(a,false,RAX,0x80000001 as! i32);
    x64_jcc(a,CC_B,features);
    x64_mov_ri32(a,RAX,0x80000001);
    a.code.append([0x0f,0xa2]);
    x64_mov_rr(a,false,R8,RCX);
    x64_shift_imm(a,false,5,R8,5);
    x64_mov_ri32(a,RAX,1);
    x64_and_rr(a,false,R8,RAX);
    x64_bind(a,features);
    x64_xor_rr(a,false,RAX,RAX);
    a.code.append([0x0f,0xa2]);
    x64_cmp_ri(a,false,RAX,7);
    let leaf7 = x64_new_label(a);
    x64_jcc(a,CC_AE,leaf7);
    x64_xor_rr(a,false,R8,R8);
    x64_jmp(a,done);
    x64_bind(a,leaf7);
    x64_mov_ri32(a,RAX,7);
    x64_xor_rr(a,false,RCX,RCX);
    a.code.append([0x0f,0xa2]);
    x64_mov_rr(a,false,R9,RBX);
    x64_mov_ri32(a,RAX,8);
    x64_test_rr(a,false,R9,RAX);
    x64_jcc(a,CC_NE,bmi2);
    x64_xor_rr(a,false,R8,R8);
    x64_bind(a,bmi2);
    x64_mov_ri32(a,RAX,256);
    x64_test_rr(a,false,R9,RAX);
    x64_jcc(a,CC_E,vectors);
    x64_add_ri(a,false,R8,2);
    x64_bind(a,vectors);
    x64_mov_ri32(a,RAX,32);
    x64_test_rr(a,false,R9,RAX);
    x64_jcc(a,CC_E,done);
    x64_mov_ri32(a,RAX,1);
    a.code.append([0x0f,0xa2]);
    x64_mov_ri32(a,RAX,0x1c000000); // AVX, OSXSAVE, XSAVE
    x64_and_rr(a,false,RCX,RAX);
    x64_cmp_rr(a,false,RCX,RAX);
    x64_jcc(a,CC_NE,done);
    x64_xor_rr(a,false,RCX,RCX);
    a.code.append([0x0f,0x01,0xd0]); // xgetbv(XCR0)
    x64_mov_ri32(a,RCX,0xe6);
    x64_and_rr(a,false,RAX,RCX);
    x64_mov_ri32(a,RDX,6);
    x64_and_rr(a,false,RDX,RAX);
    x64_cmp_ri(a,false,RDX,6);
    x64_jcc(a,CC_NE,done);
    x64_add_ri(a,false,R8,4);
    x64_cmp_rr(a,false,RAX,RCX);
    x64_jcc(a,CC_NE,done);
    x64_mov_ri32(a,RAX,0xc0030000); // AVX512F, DQ, BW and VL
    x64_and_rr(a,false,R9,RAX);
    x64_cmp_rr(a,false,R9,RAX);
    x64_jcc(a,CC_NE,done);
    x64_add_ri(a,false,R8,8);
    x64_bind(a,done);
    x64_mov_rr(a,false,RAX,R8);
    x64_pop(a,RBX);
    host_return(a,0,true);
}

// The first 248 bytes are StoreState. The private continuation slots
// immediately following it keep the two SysV stacks disjoint. A native
// host trampoline parks its frame while Goose processes a WASI call.
// No pointer into a transient support page survives a return to Goose.
fn store_enter(a: X64Asm&) {
    let save: u8[6] = [RBX,RBP,R12,R13,R14,R15];
    let enter = x64_new_label(a);
    let unwind = x64_new_label(a);
    let callback = x64_new_label(a);
    let grow = x64_new_label(a);
    let park = x64_new_label(a);

    x64_mov_rm(a,true,RDI,RSP,16); // address of StoreState
    x64_mov_rm(a,true,RAX,RSP,8);  // resume
    for reg in save { x64_push(a,reg); }
    x64_mov_mr(a,true,RDI,248,RSP);
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_E,enter);
    x64_mov_rm(a,true,RSP,RDI,256);
    x64_mov_rm(a,true,RAX,RDI,336);
    for i in 6 { x64_pop(a,save[5-i]); }
    x64_ret(a);

    x64_bind(a,enter);
    x64_mov_rr(a,true,RBX,RDI);
    x64_lea_rip(a,RAX,0,callback);
    x64_mov_mr(a,true,RBX,184,RAX);
    x64_lea_rip(a,RAX,0,grow);
    x64_mov_mr(a,true,RBX,144,RAX);
    x64_mov_rm(a,true,RSP,RBX,288);
    x64_mov_rm(a,true,RAX,RBX,296);
    x64_mov_rm(a,true,RDI,RBX,304);
    x64_mov_rm(a,true,RSI,RBX,312);
    x64_mov_rm(a,true,RDX,RBX,320);
    x64_mov_rm(a,true,RCX,RBX,328);
    a.code.append([0xff,0xd0]); // SysV init(ctx) or export(ctx, code, args, results)
    x64_mov_rr(a,false,RAX,RAX);
    x64_mov_rr(a,true,RDI,RBX);
    x64_jmp(a,unwind);

    x64_bind(a,callback);
    x64_mov_ri64(a,RAX,0xffffffffffffffff);
    x64_jmp(a,park);
    x64_bind(a,grow);
    x64_mov_ri64(a,RAX,0xfffffffffffffffe);
    x64_bind(a,park);
    for reg in save { x64_push(a,reg); }
    x64_mov_mr(a,true,RDI,256,RSP);
    x64_mov_mr(a,true,RDI,264,RSI);
    x64_mov_mr(a,true,RDI,272,RDX);
    x64_mov_mr(a,true,RDI,280,RCX);
    x64_bind(a,unwind);
    x64_mov_rm(a,true,RSP,RDI,248);
    for i in 6 { x64_pop(a,save[5-i]); }
    host_return(a,2,true);
}

fn store_describe(a: X64Asm&) {
    x64_mov_rm(a,true,RAX,RSP,16);
    x64_mov_rm(a,true,RDI,RSP,8);
    x64_push(a,RBP);
    x64_mov_rr(a,true,RBP,RSP);
    x64_mov_ri64(a,RCX,0xfffffffffffffff0);
    x64_and_rr(a,true,RSP,RCX);
    a.code.append([0xff,0xd0]); // wt_store_get_desc
    x64_mov_rr(a,true,RSP,RBP);
    x64_pop(a,RBP);
    host_return(a,2,false);
}
