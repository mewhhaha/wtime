namespace waot;

import aot.a64_asm;
import aot.a64_store_abi;
import aot.a64_store_wait;

// table_grow(StoreState*, descriptor, initial, delta). The resident
// host reserves the full capacity, so the descriptor stays in place.
fn a64_resident_table_grow(a: A64Asm&) {
    let full = a64_new_label(a);
    let fill = a64_new_label(a);
    let done = a64_new_label(a);
    a64_emit(a,0xb9400820); // ldr w0,[x1,#8]
    a64_emit(a,0xb9400c25); // ldr w5,[x1,#12]
    a64_sub_rr(a,true,5,5,0);
    a64_cmp(a,3,5,8,full);
    a64_cmp(a,3,31,0,done);
    a64_add_rr(a,true,5,0,3);
    a64_emit(a,0xb9000825); // str w5,[x1,#8]
    a64_ldr64_uoff(a,4,1,0);
    a64_emit(a,0x8b000c84); // add x4,x4,x0,lsl #3
    a64_bind(a,fill);
    a64_emit(a,0xf8008482); // str x2,[x4],#8
    a64_sub_imm(a,true,3,3,1);
    a64_cmp(a,3,31,1,fill);
    a64_bind(a,done);
    a64_ret(a);
    a64_bind(a,full);
    a64_mov_imm64(a,0,0xffffffffffffffff);
    a64_ret(a);
}

// Store ABI 5 exn_alloc(state, global_tag_id, bytes). Keep records alive
// across catches and callbacks. The collector walks the linked slabs up
// to their individual high water marks, even after switching slabs.
fn a64_store_exn_alloc(a: A64Asm&) {
    let slab = a64_new_label(a);
    let fits = a64_new_label(a);
    let fail = a64_new_label(a);
    a64_mov_rr(a,true,9,0);
    a64_mov_rr(a,false,10,1);
    a64_mov_rr(a,false,11,2);
    a64_mov_imm64(a,12,16);
    a64_cmp(a,11,12,3,fail);
    a64_mov_imm64(a,12,65536-16);
    a64_cmp(a,11,12,8,fail);
    a64_ldr64_uoff(a,0,9,472);
    a64_cmp(a,0,31,0,slab);
    a64_emit(a,0xb940040c);  // ldr w12,[x0,#4]
    a64_emit(a,0x3708006c);  // tbnz w12,#1,+12
    a64_emit(a,0x121c6d8c);  // and w12,w12,#-16
    a64_add_rr(a,true,0,0,12);
    a64_ldr64_uoff(a,12,9,480);
    a64_sub_rr(a,true,12,12,0);
    a64_cmp(a,11,12,9,fits);
    a64_bind(a,slab);

    a64_mov_imm64(a,0,0);
    a64_mov_imm64(a,1,65536);
    a64_mov_imm64(a,2,3);
    a64_mov_imm64(a,3,0x22);
    a64_mov_imm64(a,4,0xffffffffffffffff);
    a64_mov_imm64(a,5,0);
    a64_syscall(a,222); // mmap
    a64_cmp(a,0,31,11,fail);
    a64_ldr64_uoff(a,12,9,464);
    a64_str64_uoff(a,12,0,0);
    a64_str64_uoff(a,0,9,464);
    a64_mov_imm64(a,12,65536);
    a64_add_rr(a,true,12,0,12);
    a64_str64_uoff(a,12,9,480);
    a64_add_imm(a,true,0,0,16);

    a64_bind(a,fits);
    a64_emit(a,0xb900000a); // str w10,[x0]
    a64_emit(a,0xb900040b); // str w11,[x0,#4]
    a64_str64_uoff(a,0,9,472);
    a64_add_rr(a,true,11,0,11);
    a64_ldr64_uoff(a,12,9,464);
    a64_str64_uoff(a,11,12,8);
    a64_ret(a);
    a64_bind(a,fail);
    a64_mov_imm64(a,0,0);
    a64_ret(a);
}

// Only reachable from the private runner's process helper. The Store
// frame holds two saved SPs. Park on the guest stack so a callback can
// run on the original Goose stack without retaining live guest registers.
fn a64_store_switch(a: A64Asm&, trap: i64) {
    let enter = a64_new_label(a);
    let unwind = a64_new_label(a);
    let park = a64_new_label(a);
    a64_mov_imm64(a,9,3);
    a64_cmp(a,1,9,8,trap);
    // Install the fuel callback on every switch. Synchronous re-entry
    // must not inherit the suspended caller's polling interval.
    let ready = a64_new_label(a);
    let ordinary = a64_new_label(a);
    a64_str64_uoff(a,31,0,224);
    a64_mov_imm64(a,9,2);
    a64_cmp(a,1,9,3,ordinary);
    a64_sub_imm(a,true,1,1,2);
    a64_emit(a,0x10000049); // adr x9, .+8
    a64_b(a,ready);
    a64_mov_imm64(a,10,0xfffffffffffffffb); // park with cost in x3
    a64_b(a,park);
    a64_bind(a,ready);
    a64_str64_uoff(a,9,0,224);
    a64_bind(a,ordinary);
    arm_store_save(a,96);
    a64_get_sp(a,9);
    a64_str64_uoff(a,9,0,248);
    a64_cmp(a,1,31,0,enter);

    // Resume exactly after the guest's call to the callback or grow stub.
    a64_ldr64_uoff(a,9,0,256);
    a64_add_imm(a,true,31,9,0);
    a64_ldr64_uoff(a,0,0,336);
    arm_store_restore(a,96);

    a64_bind(a,enter);
    let slots: u32[4] = [184,144,240,136];
    for slot,i in slots {
        let skip = a64_new_label(a);
        a64_emit(a,0x10000049); // adr x9, .+8
        a64_b(a,skip);
        // Callback, growth, stack switching and GC park with reasons
        // -1 through -4. The continuation ABI passes two extra words.
        if slot == 240 {
            a64_str64_uoff(a,4,0,488);
            a64_str64_uoff(a,5,0,496);
        }
        a64_mov_imm64(a,10,0xffffffffffffffff-(i as u64));
        a64_b(a,park);
        a64_bind(a,skip);
        a64_str64_uoff(a,9,0,slot);
    }
    let services: u32[4] = [176,152,160,168];
    for slot in services {
        let ready = a64_new_label(a);
        a64_emit(a,0x10000049); // adr x9, .+8
        a64_b(a,ready);
        if slot == 176 { a64_resident_table_grow(a); }
        else if slot == 152 { a64_resident_wait(a); }
        else if slot == 168 { a64_store_exn_alloc(a); }
        else { a64_resident_notify(a); }
        a64_bind(a,ready);
        a64_str64_uoff(a,9,0,slot);
    }
    a64_ldr64_uoff(a,9,0,288);
    a64_add_imm(a,true,31,9,0);
    a64_frame(a,16,true);
    // A continuation can return in a different invocation. fiber_restore
    // refreshes the state pointer at stack.top - 8 before each resume.
    a64_str64_uoff(a,0,31,8);
    a64_ldr64_uoff(a,9,0,296);
    for i in 1..4 { a64_ldr64_uoff(a,i as u32,0,304+8*(i as u32)); }
    a64_ldr64_uoff(a,0,0,304);
    a64_emit(a,0xd63f0120); // blr x9, init or export
    a64_mov_rr(a,false,0,0);
    a64_ldr64_uoff(a,9,31,8);
    a64_b(a,unwind);

    a64_bind(a,park);
    arm_store_save(a,96);
    a64_get_sp(a,9);
    a64_str64_uoff(a,9,0,256);
    for i in 1..4 { a64_str64_uoff(a,i as u32,0,256+8*(i as u32)); }
    a64_mov_rr(a,true,9,0);
    a64_mov_rr(a,true,0,10);
    a64_bind(a,unwind);
    a64_ldr64_uoff(a,9,9,248);
    a64_add_imm(a,true,31,9,0);
    for i in 12 { a64_ldr64_uoff(a,19+(i as u32),31,(i as u32)*8); }
    a64_frame(a,96,false);
}

// A single-use command owns the word and the timer until exit_group.
// The timer thread never returns to Goose or touches its linear memory.
fn a64_store_timer(a: A64Asm&) {
    let parent = a64_new_label(a);
    let wait = a64_new_label(a);
    a64_mov_rr(a,true,9,0);
    a64_emit(a,0xb9000921); // str w1,[x9,#8] (control socket or -1)
    a64_mov_imm64(a,10,0x2000); // POLLRDHUP, ignore normal HTTP/2 data
    a64_emit(a,0xb9000d2a); // str w10,[x9,#12]
    a64_str64_uoff(a,2,9,16);
    a64_str64_uoff(a,3,9,24);
    a64_mov_imm64(a,0,0x50f00);
    a64_mov_imm64(a,1,65536);
    a64_add_rr(a,true,1,9,1);
    for i in 2..5 { a64_mov_imm64(a,i as u32,0); }
    a64_syscall(a,220); // clone
    a64_cmp(a,0,31,1,parent);
    let no_timer = a64_new_label(a);
    a64_mov_imm64(a,2,0);
    a64_ldr64_uoff(a,10,9,16);
    a64_cmp(a,10,31,11,no_timer);
    a64_add_imm(a,true,2,9,16);
    a64_bind(a,no_timer);
    a64_bind(a,wait);
    a64_add_imm(a,true,0,9,8);
    a64_mov_imm64(a,1,1);
    a64_mov_imm64(a,3,0);
    a64_mov_imm64(a,4,8);
    a64_syscall(a,73); // ppoll updates remaining timeout on EINTR
    a64_mov_imm64(a,1,0xfffffffffffffffc);
    a64_cmp(a,0,1,0,wait);
    a64_mov_imm64(a,0,0x7fff0002);
    a64_emit(a,0xb9000120); // str w0,[x9]
    a64_mov_imm64(a,0,0);
    a64_syscall(a,93);
    a64_brk(a);
    a64_bind(a,parent);
}

// A recovering Store uses one Linux child per native stack segment. It
// shares the frame but has private signal dispositions. The owner joins
// the child before servicing callbacks or resuming on the guest stack.
fn a64_store_clone(a: A64Asm&) {
    let parent = a64_new_label(a);
    let done = a64_new_label(a);
    let install = a64_new_label(a);
    let failed = a64_new_label(a);
    // x0 = control, x1 = new SP. Only unkeyed recovery is
    // supported. Reject unsupported modes before allocating a worker.
    a64_mov_rr(a,true,9,0);
    a64_ldr64_uoff(a,2,9,16);
    a64_cmp(a,2,31,1,failed);
    a64_ldr64_uoff(a,2,9,80);
    a64_cmp(a,2,31,0,failed);
    a64_ldr64_uoff(a,2,9,32);
    a64_mov_imm64(a,3,3);
    a64_cmp(a,2,3,8,failed);
    a64_mov_imm64(a,0,0x300100); // VM | PARENT_SETTID | CHILD_CLEARTID
    a64_mov_rr(a,true,2,9);
    a64_mov_imm64(a,3,0);
    a64_mov_rr(a,true,4,9);
    a64_syscall(a,220);
    a64_cmp(a,0,31,1,parent);
    a64_mov_rr(a,true,19,9);
    a64_syscall(a,178);
    a64_ldr64_uoff(a,9,19,40);
    a64_cmp(a,0,9,0,done);

    // Keep signal frames off the guest stack even on guard overflow.
    a64_mov_imm64(a,9,8192);
    a64_add_rr(a,true,9,19,9);
    a64_str64_uoff(a,9,19,128);
    a64_str64_uoff(a,31,19,136);
    a64_mov_imm64(a,9,131072);
    a64_str64_uoff(a,9,19,144);
    a64_add_imm(a,true,0,19,128);
    a64_mov_imm64(a,1,0);
    a64_syscall(a,132); // sigaltstack
    a64_cmp(a,0,31,1,done);
    a64_emit(a,0x10000049); // adr x9, .+8
    a64_b(a,install);

    // Linux AArch64 SA_SIGINFO handler. Only report synchronous faults
    // delivered on the alternate stack. The owner checks the saved PC
    // against the image before turning a signal into a Wasm trap.
    a64_emit(a,0xb9800829); // ldrsw x9,[x1,#8] (si_code)
    a64_cmp(a,9,31,13,done);
    a64_ldr64_uoff(a,9,2,16); // uc_stack.ss_sp
    a64_get_sp(a,10);
    a64_sub_rr(a,true,10,10,9);
    a64_mov_imm64(a,11,131072);
    a64_cmp(a,10,11,2,done);
    a64_mov_imm64(a,10,8192);
    a64_sub_rr(a,true,19,9,10);
    a64_ldr64_uoff(a,9,19,24);
    a64_str64_uoff(a,0,9,264);
    a64_ldr64_uoff(a,10,1,16); // si_addr
    a64_str64_uoff(a,10,9,272);
    a64_ldr64_uoff(a,10,2,432); // uc_mcontext.sp
    a64_str64_uoff(a,10,9,280);
    a64_ldr64_uoff(a,10,2,440); // uc_mcontext.pc
    a64_str64_uoff(a,10,9,344);
    a64_mov_imm64(a,0,0x7fff0007);
    a64_str64_uoff(a,0,19,8);
    a64_b(a,done);

    a64_bind(a,install);
    a64_str64_uoff(a,9,19,160);
    a64_mov_imm64(a,9,0x08000004); // SA_ONSTACK | SA_SIGINFO
    a64_str64_uoff(a,9,19,168);
    a64_str64_uoff(a,31,19,176);
    a64_mov_imm64(a,9,0xffffffffffffffff);
    a64_str64_uoff(a,9,19,184);
    let signals: u64[4] = [4,7,8,11];
    for sig in signals {
        a64_mov_imm64(a,0,sig);
        a64_add_imm(a,true,1,19,160);
        a64_mov_imm64(a,2,0);
        a64_mov_imm64(a,3,8);
        a64_syscall(a,134); // rt_sigaction
        a64_cmp(a,0,31,1,done);
    }
    a64_mov_imm64(a,9,0x4c8);
    a64_str64_uoff(a,9,19,192);
    a64_mov_imm64(a,0,1);
    a64_add_imm(a,true,1,19,192);
    a64_mov_imm64(a,2,0);
    a64_mov_imm64(a,3,8);
    a64_syscall(a,135); // rt_sigprocmask(SIG_UNBLOCK)
    a64_cmp(a,0,31,1,done);
    a64_ldr64_uoff(a,0,19,24);
    a64_ldr64_uoff(a,1,19,32);
    a64_store_switch(a,done);
    a64_str64_uoff(a,0,19,8);
    a64_bind(a,done);
    a64_emit(a,0xd5033bbf); // dmb ish before Linux clears child_tid
    a64_mov_imm64(a,0,0);
    a64_syscall(a,93);
    a64_emit(a,0xd4200000);
    a64_bind(a,failed);
    a64_mov_imm64(a,0,0xffffffffffffffff);
    a64_bind(a,parent);
}
