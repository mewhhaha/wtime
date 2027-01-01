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

fn shani_op(a: X64Asm&, pfx: u8, esc: u8, op: u8, dst: u8, src: u8, has_imm: bool, imm: u8) {
    if pfx != 0 { a.code.push(pfx); }
    var rex: u8 = 0x40;
    if dst >= 8 { rex |= 4; }
    if src >= 8 { rex |= 1; }
    if rex != 0x40 { a.code.push(rex); }
    a.code.push(0x0f);
    if esc != 0 { a.code.push(esc); }
    a.code.push(op);
    a.code.push(0xc0 | ((dst & 7) << 3) | (src & 7));
    if has_imm { a.code.push(imm); }
}

// Returns 1 if the processor has what store_sha256_ni needs, otherwise 0.
fn store_sha256_ready(a: X64Asm&, standalone: bool) {
    if standalone && a.has_hw_caps {
        // Under a hypervisor each CPUID takes microseconds. Use the probe at the start of the program.
        x64_mov_rm(a, true, RAX, R15, SAVED_CTX);
        x64_mov_rm(a, true, RAX, RAX, HW_CAPS_SLOT);
        x64_shift_imm(a, false, 5, RAX, 3);
        x64_alu_ri(a, false, 4, RAX, 1);
        host_return(a, 0, true);
        return;
    }
    let absent = x64_new_label(a);
    x64_push(a, RBX);
    x64_xor_rr(a, false, RAX, RAX);
    a.code.append([0x0f, 0xa2]); // cpuid leaf 0
    x64_cmp_ri(a, false, RAX, 7);
    x64_jcc(a, CC_B, absent);
    x64_mov_ri32(a, RAX, 1);
    a.code.append([0x0f, 0xa2]); // cpuid leaf 1
    x64_mov_ri32(a, RDX, 0x00080201); // SSE3 + SSSE3 + SSE4.1
    x64_and_rr(a, false, RCX, RDX);
    x64_cmp_rr(a, false, RCX, RDX);
    x64_jcc(a, CC_NE, absent);
    x64_mov_ri32(a, RAX, 7);
    x64_xor_rr(a, false, RCX, RCX);
    a.code.append([0x0f, 0xa2]); // cpuid leaf 7, subleaf 0
    x64_mov_ri32(a, RDX, 0x20000000); // SHA-NI (EBX bit 29)
    x64_test_rr(a, false, RBX, RDX);
    x64_jcc(a, CC_E, absent);
    x64_mov_ri32(a, RAX, 1);
    x64_pop(a, RBX);
    host_return(a, 0, true);

    x64_bind(a, absent);
    x64_xor_rr(a, false, RAX, RAX);
    x64_pop(a, RBX);
    host_return(a, 0, true);
}

// SHA-256 block compression for trusted Linux hosts, with (state_addr,
// src_addr, blocks) on the Wasm stack. Call it only after store_sha256_ready
// has returned 1. A second input in step gains nothing on Ice Lake.
fn store_sha256_ni(a: X64Asm&) {
    let done = x64_new_label(a);
    let blk_loop = x64_new_label(a);

    // [SHUF_MASK (16B), K[0..63] (256B, LE u32)] in rodata.
    let tbl_off = x64_add_rodata(a, "\x03\x02\x01\x00\x07\x06\x05\x04\x0b\x0a\x09\x08\x0f\x0e\x0d\x0c\x98\x2f\x8a\x42\x91\x44\x37\x71\xcf\xfb\xc0\xb5\xa5\xdb\xb5\xe9\x5b\xc2\x56\x39\xf1\x11\xf1\x59\xa4\x82\x3f\x92\xd5\x5e\x1c\xab\x98\xaa\x07\xd8\x01\x5b\x83\x12\xbe\x85\x31\x24\xc3\x7d\x0c\x55\x74\x5d\xbe\x72\xfe\xb1\xde\x80\xa7\x06\xdc\x9b\x74\xf1\x9b\xc1\xc1\x69\x9b\xe4\x86\x47\xbe\xef\xc6\x9d\xc1\x0f\xcc\xa1\x0c\x24\x6f\x2c\xe9\x2d\xaa\x84\x74\x4a\xdc\xa9\xb0\x5c\xda\x88\xf9\x76\x52\x51\x3e\x98\x6d\xc6\x31\xa8\xc8\x27\x03\xb0\xc7\x7f\x59\xbf\xf3\x0b\xe0\xc6\x47\x91\xa7\xd5\x51\x63\xca\x06\x67\x29\x29\x14\x85\x0a\xb7\x27\x38\x21\x1b\x2e\xfc\x6d\x2c\x4d\x13\x0d\x38\x53\x54\x73\x0a\x65\xbb\x0a\x6a\x76\x2e\xc9\xc2\x81\x85\x2c\x72\x92\xa1\xe8\xbf\xa2\x4b\x66\x1a\xa8\x70\x8b\x4b\xc2\xa3\x51\x6c\xc7\x19\xe8\x92\xd1\x24\x06\x99\xd6\x85\x35\x0e\xf4\x70\xa0\x6a\x10\x16\xc1\xa4\x19\x08\x6c\x37\x1e\x4c\x77\x48\x27\xb5\xbc\xb0\x34\xb3\x0c\x1c\x39\x4a\xaa\xd8\x4e\x4f\xca\x9c\x5b\xf3\x6f\x2e\x68\xee\x82\x8f\x74\x6f\x63\xa5\x78\x14\x78\xc8\x84\x08\x02\xc7\x8c\xfa\xff\xbe\x90\xeb\x6c\x50\xa4\xf7\xa3\xf9\xbe\xf2\x78\x71\xc6");

    x64_mov_rm(a, true, RDI, RSP, 24); // state_addr
    x64_mov_rm(a, true, RSI, RSP, 16); // src_addr
    x64_mov_rm(a, true, RCX, RSP, 8); // blocks
    x64_test_rr(a, true, RCX, RCX);
    x64_jcc(a, CC_LE, done);

    // XMM allocation:
    //   0=MSG, 1=STATE0(FEBA), 2=STATE1(HGDC), 3=ABEF_SAVE, 4=CDGH_SAVE,
    //   5..8=M0..M3, 9=SHUF_MASK, 10=TMP
    x64_mov_rodata_addr(a, RDX, tbl_off);
    x64_movdqu_rm(a, 9, RDX, 0);
    x64_movdqu_rm(a, 10, RDI, 0);                  // tmp    = [A, B, C, D]
    x64_movdqu_rm(a, 2, RDI, 16);                  // state1 = [E, F, G, H]
    shani_op(a, 0x66, 0, 0x70, 10, 10, true, 0xb1);// tmp    = [B, A, D, C]
    shani_op(a, 0x66, 0, 0x70, 2, 2, true, 0x1b);  // state1 = [H, G, F, E]
    shani_op(a, 0x66, 0, 0x6f, 1, 10, false, 0);   // state0 = [B, A, D, C]
    shani_op(a, 0x66, 0x3a, 0x0f, 1, 2, true, 8);  // state0 = [F, E, B, A]
    shani_op(a, 0x66, 0x3a, 0x0e, 2, 10, true, 0xf0);// state1 = [H, G, D, C]

    x64_bind(a, blk_loop);
    shani_op(a, 0x66, 0, 0x6f, 3, 1, false, 0);    // ABEF_SAVE = STATE0
    shani_op(a, 0x66, 0, 0x6f, 4, 2, false, 0);    // CDGH_SAVE = STATE1
    for j in 0..4 {
        let mr = (5 + j) as! u8;
        x64_movdqu_rm(a, mr, RSI, (j * 16) as i32);
        shani_op(a, 0x66, 0x38, 0x00, mr, 9, false, 0); // pshufb mr, SHUF_MASK
    }
    x64_add_ri(a, true, RSI, 64);

    for step in 0..16 {
        let cur = (5 + (step & 3)) as! u8;
        let next = (5 + ((step + 1) & 3)) as! u8;
        let prev2 = (5 + ((step + 2) & 3)) as! u8;
        let prev1 = (5 + ((step + 3) & 3)) as! u8;
        x64_movdqu_rm(a, 0, RDX, (16 + step * 16) as i32);
        shani_op(a, 0x66, 0, 0xfe, 0, cur, false, 0);   // paddd xmm0, cur
        shani_op(a, 0, 0x38, 0xcb, 2, 1, false, 0);     // sha256rnds2 STATE1, STATE0, <xmm0>
        shani_op(a, 0x66, 0, 0x70, 0, 0, true, 0x0e);
        shani_op(a, 0, 0x38, 0xcb, 1, 2, false, 0);     // sha256rnds2 STATE0, STATE1, <xmm0>
        if step < 12 {
            shani_op(a, 0, 0x38, 0xcc, cur, next, false, 0);  // sha256msg1 cur, next
            shani_op(a, 0x66, 0, 0x6f, 10, prev1, false, 0);  // tmp = prev1
            shani_op(a, 0x66, 0x3a, 0x0f, 10, prev2, true, 4);// palignr tmp, prev2, 4
            shani_op(a, 0x66, 0, 0xfe, cur, 10, false, 0);    // paddd cur, tmp
            shani_op(a, 0, 0x38, 0xcd, cur, prev1, false, 0); // sha256msg2 cur, prev1
        }
    }
    shani_op(a, 0x66, 0, 0xfe, 1, 3, false, 0); // STATE0 += ABEF_SAVE
    shani_op(a, 0x66, 0, 0xfe, 2, 4, false, 0); // STATE1 += CDGH_SAVE
    x64_sub_ri(a, true, RCX, 1);
    x64_jcc(a, CC_NE, blk_loop);

    // Unpack STATE0=[F,E,B,A], STATE1=[H,G,D,C] back to [A,B,C,D], [E,F,G,H].
    shani_op(a, 0x66, 0, 0x70, 1, 1, true, 0x1b);   // state0 = [A, B, E, F]
    shani_op(a, 0x66, 0, 0x70, 2, 2, true, 0xb1);   // state1 = [G, H, C, D]
    shani_op(a, 0x66, 0, 0x6f, 10, 1, false, 0);    // tmp    = [A, B, E, F]
    shani_op(a, 0x66, 0x3a, 0x0e, 10, 2, true, 0xf0);// tmp   = [A, B, C, D]
    shani_op(a, 0x66, 0x3a, 0x0f, 2, 1, true, 8);   // state1 = [E, F, G, H]
    x64_movdqu_mr(a, RDI, 0, 10);
    x64_movdqu_mr(a, RDI, 16, 2);

    x64_bind(a, done);
    host_return(a, 3, false);
}

// ABI 5 exn_alloc(StoreState*, global_tag_id, size) returns a stable
// pointer. A caught exnref can escape to a global, table or another
// instance, so keep the zero-filled 64 KiB slabs until Store teardown.
// The first word links to the previous slab. Records are 16-byte aligned.
// The state points to the last one. Its space is free again if store_caught
// has marked it so, and otherwise the next record follows it.
fn store_exn_alloc(a: X64Asm&) {
    let free = x64_new_label(a);
    let slab = x64_new_label(a);
    let fits = x64_new_label(a);
    let fail = x64_new_label(a);
    x64_mov_rr(a,false,RDX,RDX);
    x64_cmp_ri(a,false,RDX,16);
    x64_jcc(a,CC_B,fail);
    x64_cmp_ri(a,false,RDX,65536-16);
    x64_jcc(a,CC_A,fail);
    x64_mov_rm(a,true,RAX,RDI,472);
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_E,slab);
    x64_mov_rm(a,false,RCX,RAX,4);
    a.code.append([0xf6,0xc1,0x02]); // test cl,2
    x64_jcc(a,CC_NE,free);
    a.code.append([0x83,0xe1,0xf0]); // and ecx,-16
    x64_add_rr(a,true,RAX,RCX);
    x64_bind(a,free);
    x64_mov_rm(a,true,RCX,RDI,480);
    x64_sub_rr(a,true,RCX,RAX);
    x64_cmp_rr(a,true,RDX,RCX);
    x64_jcc(a,CC_BE,fits);
    x64_bind(a,slab);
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
    x64_mov_mr(a,false,RAX,4,RDX);
    x64_mov_mr(a,true,RDI,472,RAX);
    x64_add_rr(a,true,RDX,RAX);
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
