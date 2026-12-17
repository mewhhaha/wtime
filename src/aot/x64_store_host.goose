namespace waot;

import aot.x64_asm;
import aot.x64_host;
import aot.x64_store_wait;

// Native Store ABI 5 bridge. These primitives are linked only into the
// private process support module of the Linux runner.
// Leaf 7 ECX bits 3 and 4 report hardware and OS protection-key support.
// Keep the result separate from the serialized compiler feature mask.
fn store_pku(a: X64Asm&) {
    x64_push(a,RBX);
    x64_xor_rr(a,false,RAX,RAX);
    a.code.append([0x0f,0xa2]); // cpuid
    x64_cmp_ri(a,false,RAX,7);
    let absent = x64_new_label(a);
    x64_jcc(a,CC_B,absent);
    x64_mov_ri32(a,RAX,7);
    x64_xor_rr(a,false,RCX,RCX);
    a.code.append([0x0f,0xa2]);
    x64_mov_ri32(a,RAX,24);
    x64_and_rr(a,false,RAX,RCX);
    x64_cmp_ri(a,false,RAX,24);
    x64_jcc(a,CC_NE,absent);
    x64_mov_ri32(a,RAX,1);
    x64_pop(a,RBX);
    host_return(a,0,true);
    x64_bind(a,absent);
    x64_xor_rr(a,false,RAX,RAX);
    x64_pop(a,RBX);
    host_return(a,0,true);
}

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

// ABI 5 exn_alloc(StoreState*, global_tag_id, size) returns a stable
// pointer. A caught exnref can escape to a global, table or another
// instance, so keep the zero-filled 64 KiB slabs until Store teardown.
// The first word links to the previous slab. Records are 16-byte aligned.
fn store_exn_alloc(a: X64Asm&) {
    let fits = x64_new_label(a);
    let fail = x64_new_label(a);
    x64_mov_rr(a,false,RDX,RDX);
    x64_cmp_ri(a,false,RDX,16);
    x64_jcc(a,CC_B,fail);
    x64_cmp_ri(a,false,RDX,65536-16);
    x64_jcc(a,CC_A,fail);
    x64_mov_rm(a,true,RAX,RDI,472);
    x64_mov_rm(a,true,RCX,RDI,480);
    x64_sub_rr(a,true,RCX,RAX);
    x64_cmp_rr(a,true,RDX,RCX);
    x64_jcc(a,CC_BE,fits);
    x64_push(a,RDI);
    x64_push(a,RSI);
    x64_push(a,RDX);
    x64_mov_ri32(a,RAX,9);
    x64_xor_rr(a,false,RDI,RDI);
    x64_mov_ri32(a,RSI,65536);
    x64_mov_ri32(a,RDX,3);
    x64_mov_ri32(a,R10,0x22);
    x64_mov_ri64(a,R8,0xffffffffffffffff);
    x64_xor_rr(a,false,R9,R9);
    x64_syscall(a);
    x64_pop(a,RDX);
    x64_pop(a,RSI);
    x64_pop(a,RDI);
    x64_cmp_ri(a,true,RAX,-4095);
    x64_jcc(a,CC_AE,fail);
    x64_mov_rm(a,true,RCX,RDI,464);
    x64_mov_mr(a,true,RAX,0,RCX);
    x64_mov_mr(a,true,RDI,464,RAX);
    x64_mov_rr(a,true,RCX,RAX);
    x64_add_ri(a,true,RCX,65536);
    x64_mov_mr(a,true,RDI,480,RCX);
    x64_add_ri(a,true,RAX,16);
    x64_bind(a,fits);
    x64_mov_mr(a,false,RAX,0,RSI);
    x64_add_rr(a,true,RDX,RAX);
    x64_mov_mr(a,true,RDI,472,RDX);
    // Keep an extent in each slab. A partially filled page can outlive
    // the active allocation cursor when the next tag needs more space.
    x64_mov_rm(a,true,RCX,RDI,464);
    x64_mov_mr(a,true,RCX,8,RDX);
    x64_ret(a);
    x64_bind(a,fail);
    x64_xor_rr(a,false,RAX,RAX);
    x64_ret(a);
}

// The first 248 bytes are StoreState. The private continuation slots
// immediately following it keep the two SysV stacks disjoint. A native
// host trampoline parks its frame while Goose processes a WASI call.
// No pointer into a transient support page survives a return to Goose.
fn store_enter(a: X64Asm&, polling: bool = false) {
    let save: u8[6] = [RBX,RBP,R12,R13,R14,R15];
    let enter = x64_new_label(a);
    let unwind = x64_new_label(a);
    let callback = x64_new_label(a);
    let grow = x64_new_label(a);
    let table_grow = x64_new_label(a);
    let collect = x64_new_label(a);
    let refill = x64_new_label(a);
    let exn = x64_new_label(a);
    let park = x64_new_label(a);
    let cont = x64_new_label(a);
    let wait = x64_new_label(a);
    let notify = x64_new_label(a);

    x64_mov_rm(a,true,RDI,RSP,16); // address of StoreState
    x64_mov_rm(a,true,RAX,RSP,8);  // resume
    for reg in save { x64_push(a,reg); }
    x64_mov_mr(a,true,RDI,248,RSP);
    if polling {
        // Reinstall on every switch. A synchronous host callback can
        // re-enter this Store without inheriting the caller's quantum.
        let set = x64_new_label(a);
        x64_xor_rr(a,false,RCX,RCX);
        x64_cmp_ri(a,true,RAX,2);
        x64_jcc(a,CC_B,set);
        x64_lea_rip(a,RCX,0,refill);
        x64_sub_ri(a,true,RAX,2);
        x64_bind(a,set);
        x64_mov_mr(a,true,RDI,224,RCX);
    }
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
    x64_lea_rip(a,RAX,0,table_grow);
    x64_mov_mr(a,true,RBX,176,RAX);
    x64_lea_rip(a,RAX,0,exn);
    x64_mov_mr(a,true,RBX,168,RAX);
    x64_lea_rip(a,RAX,0,collect);
    x64_mov_mr(a,true,RBX,136,RAX);
    x64_lea_rip(a,RAX,0,grow);
    x64_mov_mr(a,true,RBX,144,RAX);
    x64_lea_rip(a,RAX,0,wait);
    x64_mov_mr(a,true,RBX,152,RAX);
    x64_lea_rip(a,RAX,0,notify);
    x64_mov_mr(a,true,RBX,160,RAX);
    x64_lea_rip(a,RAX,0,cont);
    x64_mov_mr(a,true,RBX,240,RAX);
    x64_mov_rm(a,true,RSP,RBX,288);
    // A continuation can finish in a different invocation. Its current
    // StoreState is in the top stack slot, refreshed by the scheduler.
    x64_push(a,RBX);
    x64_push(a,RBX);
    x64_mov_rm(a,true,RAX,RBX,296);
    x64_mov_rm(a,true,RDI,RBX,304);
    x64_mov_rm(a,true,RSI,RBX,312);
    x64_mov_rm(a,true,RDX,RBX,320);
    x64_mov_rm(a,true,RCX,RBX,328);
    a.code.append([0xff,0xd0]); // SysV init(ctx) or export(ctx, code, args, results)
    x64_mov_rr(a,false,RAX,RAX);
    x64_mov_rm(a,true,RDI,RSP,8);
    x64_jmp(a,unwind);

    x64_bind(a,exn);
    store_exn_alloc(a);
    x64_bind(a,wait);
    store_wait(a);
    x64_bind(a,notify);
    store_notify(a);

    x64_bind(a,refill);
    if polling {
        // RDX points at the mapped guest return PC, RCX is the cost
        // of the block whose debit must be retried after resumption.
        x64_mov_ri64(a,RAX,0xfffffffffffffffb);
        x64_jmp(a,park);
    }

    // Park at the allocating instruction. RSI carries the request size
    // and RDX points at the mapped return PC above the stub's saved GPRs.
    x64_bind(a,collect);
    x64_mov_ri64(a,RAX,0xfffffffffffffffc);
    x64_jmp(a,park);

    // table_grow(StoreState*, desc, init, delta). The frame already
    // owns max_len slots. Check remaining capacity before adding delta.
    x64_bind(a,table_grow);
    let full = x64_new_label(a);
    x64_mov_rm(a,false,R8,RSI,8);
    x64_mov_rm(a,false,R9,RSI,12);
    x64_sub_rr(a,true,R9,R8);
    x64_cmp_rr(a,true,RCX,R9);
    x64_jcc(a,CC_A,full);
    x64_mov_rr(a,true,R9,R8);
    x64_add_rr(a,true,R9,RCX);
    x64_mov_mr(a,false,RSI,8,R9);
    x64_mov_rm(a,true,RDI,RSI,0);
    x64_mov_rr(a,true,RAX,R8);
    x64_shift_imm(a,true,4,RAX,3);
    x64_add_rr(a,true,RDI,RAX);
    x64_mov_rr(a,true,RAX,RDX);
    a.code.append("\xf3\x48\xab");
    x64_mov_rr(a,true,RAX,R8);
    x64_ret(a);
    x64_bind(a,full);
    x64_mov_ri64(a,RAX,0xffffffffffffffff);
    x64_ret(a);

    x64_bind(a,cont);
    x64_mov_mr(a,true,RDI,488,R8);
    x64_mov_mr(a,true,RDI,496,R9);
    x64_mov_ri64(a,RAX,0xfffffffffffffffd);
    x64_jmp(a,park);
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

// Called only inside a single-use command or HTTP request process. A
// watcher shares its interrupt word and sleeps until the request
// deadline or the listener half-closes the control socket. exit_group
// reclaims both the watcher and its mapping when the request finishes.
fn store_watch(a: X64Asm&) {
    let parent = x64_new_label(a);
    let wait = x64_new_label(a);
    let no_timer = x64_new_label(a);
    x64_mov_rm(a,true,R9,RSP,32); // page base, word at offset zero
    x64_mov_rm(a,false,RAX,RSP,24);
    x64_mov_mr(a,false,R9,8,RAX);
    x64_mov_ri32(a,RAX,0x2000); // POLLRDHUP, ignore normal HTTP/2 data
    x64_mov_mr(a,false,R9,12,RAX);
    x64_mov_rm(a,true,RAX,RSP,16);
    x64_mov_mr(a,true,R9,16,RAX);
    x64_mov_rm(a,true,RAX,RSP,8);
    x64_mov_mr(a,true,R9,24,RAX);
    x64_mov_rr(a,true,RSI,R9);
    x64_add_ri(a,true,RSI,65536);
    x64_mov_ri32(a,RDI,0x50f00); // share VM, files and thread group
    x64_mov_ri32(a,RAX,56);
    x64_syscall(a);
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_NE,parent);
    x64_mov_rr(a,true,RDI,R9);
    x64_add_ri(a,true,RDI,8);
    x64_mov_ri32(a,RSI,1);
    x64_xor_rr(a,false,RDX,RDX);
    x64_mov_rm(a,true,RAX,R9,16);
    x64_cmp_ri(a,true,RAX,-1);
    x64_jcc(a,CC_E,no_timer);
    x64_mov_rr(a,true,RDX,R9);
    x64_add_ri(a,true,RDX,16);
    x64_bind(a,no_timer);
    x64_xor_rr(a,false,R10,R10);
    x64_mov_ri32(a,R8,8);
    x64_bind(a,wait);
    x64_mov_ri32(a,RAX,271); // ppoll updates the remaining timeout
    x64_syscall(a);
    x64_cmp_ri(a,true,RAX,-4);
    x64_jcc(a,CC_E,wait);
    x64_mov_ri32(a,RAX,0x7fff0002);
    x64_mov_mr(a,false,R9,0,RAX);
    x64_xor_rr(a,false,RDI,RDI);
    x64_mov_ri32(a,RAX,60);
    x64_syscall(a);
    x64_bind(a,parent);
    host_return(a,4,true);
}
