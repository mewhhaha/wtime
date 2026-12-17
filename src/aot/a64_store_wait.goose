namespace waot;

import aot.a64_asm;

// Linux resident Store. X9 is the shared queue (lock, head, tail).
// Serialize comparison and insertion with selection and removal. Each
// waiter keeps its own futex word on the guest stack, so wait32 and
// wait64 on the same address participate in the same FIFO.
fn a64_wait_lock(a: A64Asm&) {
    let retry = a64_new_label(a);
    let busy = a64_new_label(a);
    let acquired = a64_new_label(a);
    a64_mov_imm64(a,8,1);
    a64_bind(a,retry);
    a64_emit(a,0x885ffd26); // ldaxr w6,[x9]
    a64_cmp(a,6,31,1,busy);
    a64_emit(a,0x88077d28); // stxr w7,w8,[x9]
    a64_cmp(a,7,31,0,acquired);
    a64_bind(a,busy);
    a64_emit(a,0xd503203f); // yield
    a64_b(a,retry);
    a64_bind(a,acquired);
}

fn a64_wait_unlock(a: A64Asm&) {
    a64_emit(a,0x889ffd3f); // stlr wzr,[x9]
}

fn a64_resident_notify(a: A64Asm&) {
    let check = a64_new_label(a);
    let next = a64_new_label(a);
    let done = a64_new_label(a);
    a64_ldr64_uoff(a,9,0,432);
    a64_mov_rr(a,true,10,1);
    a64_mov_rr(a,false,11,2);
    a64_mov_imm64(a,12,0);
    a64_wait_lock(a);
    a64_ldr64_uoff(a,0,9,8);
    a64_bind(a,check);
    a64_cmp(a,12,11,0,done);
    a64_cmp(a,0,31,0,done);
    a64_ldr64_uoff(a,5,0,8);
    a64_cmp(a,5,10,1,next);
    a64_ldr64_uoff(a,5,0,0);
    a64_cmp(a,5,31,1,next);
    a64_mov_rr(a,true,13,0);
    a64_mov_imm64(a,5,1);
    a64_emit(a,0x889ffc05); // stlr w5,[x0]
    a64_mov_imm64(a,1,129); // FUTEX_WAKE_PRIVATE
    a64_mov_imm64(a,2,1);
    a64_syscall(a,98);
    a64_mov_rr(a,true,0,13);
    a64_add_imm(a,true,12,12,1);
    a64_bind(a,next);
    a64_ldr64_uoff(a,0,0,16);
    a64_b(a,check);
    a64_bind(a,done);
    a64_wait_unlock(a);
    a64_mov_rr(a,false,0,12);
    a64_ret(a);
}

fn a64_resident_wait(a: A64Asm&) {
    let narrow = a64_new_label(a);
    let compare = a64_new_label(a);
    let done = a64_new_label(a);
    let first = a64_new_label(a);
    let linked = a64_new_label(a);
    let retry = a64_new_label(a);

    let remove = a64_new_label(a);
    let head = a64_new_label(a);
    let back = a64_new_label(a);
    let tail = a64_new_label(a);
    let result = a64_new_label(a);
    // signal, address, next, prev, absolute monotonic deadline
    a64_frame(a,48,true);
    a64_ldr64_uoff(a,9,0,432);
    a64_wait_lock(a);
    a64_cmp(a,4,31,0,narrow);
    a64_emit(a,0xc8dffc25); // ldar x5,[x1]
    a64_b(a,compare);
    a64_bind(a,narrow);
    a64_emit(a,0x88dffc25); // ldar w5,[x1]
    a64_bind(a,compare);
    a64_mov_imm64(a,0,1);
    a64_cmp(a,5,2,1,done);
    a64_mov_imm64(a,0,2);
    a64_cmp(a,3,31,0,done);
    a64_get_sp(a,10);
    a64_str64_uoff(a,31,10,0);
    a64_str64_uoff(a,1,10,8);
    a64_str64_uoff(a,31,10,16);
    a64_ldr64_uoff(a,5,9,16);
    a64_str64_uoff(a,5,10,24);
    a64_cmp(a,5,31,0,first);
    a64_str64_uoff(a,10,5,16);
    a64_b(a,linked);
    a64_bind(a,first);
    a64_str64_uoff(a,10,9,8);
    a64_bind(a,linked);
    a64_str64_uoff(a,10,9,16);
    a64_wait_unlock(a);

    // FUTEX_WAIT_BITSET takes an absolute deadline. An interrupted
    // syscall can use the same deadline without extending the wait.
    a64_mov_imm64(a,11,0);
    a64_cmp(a,3,31,11,retry); // signed timeout < 0
    a64_add_imm(a,true,11,10,32);
    a64_mov_imm64(a,0,1);
    a64_mov_rr(a,true,1,11);
    a64_syscall(a,113); // clock_gettime(CLOCK_MONOTONIC)
    a64_cmp(a,0,31,1,remove);
    a64_ldr64_uoff(a,5,11,8);
    a64_add_rr(a,true,3,3,5);
    a64_mov_imm64(a,6,1000000000);
    a64_emit(a,0x9ac60865); // udiv x5,x3,x6
    a64_emit(a,0x9b068ca6); // msub x6,x5,x6,x3
    a64_str64_uoff(a,6,11,8);
    a64_ldr64_uoff(a,6,11,0);
    a64_add_rr(a,true,5,5,6);
    a64_str64_uoff(a,5,11,0);
    a64_bind(a,retry);
    a64_mov_rr(a,true,0,10);
    a64_mov_imm64(a,1,137); // FUTEX_WAIT_BITSET_PRIVATE
    a64_mov_imm64(a,2,0);
    a64_mov_rr(a,true,3,11);
    a64_mov_imm64(a,4,0);
    a64_mov_imm64(a,5,0xffffffff);
    a64_syscall(a,98);
    a64_mov_imm64(a,5,0xfffffffffffffffc); // EINTR
    a64_cmp(a,0,5,0,retry);
    a64_cmp(a,0,31,1,remove);
    a64_ldr64_uoff(a,5,10,0);
    a64_cmp(a,5,31,0,retry);
    a64_bind(a,remove);
    a64_wait_lock(a);
    a64_ldr64_uoff(a,1,10,16);
    a64_ldr64_uoff(a,2,10,24);
    a64_cmp(a,2,31,0,head);
    a64_str64_uoff(a,1,2,16);
    a64_b(a,back);
    a64_bind(a,head);
    a64_str64_uoff(a,1,9,8);
    a64_bind(a,back);
    a64_cmp(a,1,31,0,tail);
    a64_str64_uoff(a,2,1,24);
    a64_b(a,result);
    a64_bind(a,tail);
    a64_str64_uoff(a,2,9,16);
    a64_bind(a,result);
    a64_ldr64_uoff(a,5,10,0);
    a64_mov_imm64(a,0,2);
    a64_cmp(a,5,31,0,done);
    a64_mov_imm64(a,0,0);
    a64_bind(a,done);
    a64_wait_unlock(a);
    a64_frame(a,48,false);
    a64_ret(a);
}
