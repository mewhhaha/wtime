namespace waot;

import aot.x64_asm;

// Linux x64 Store callbacks. The queue lives in the owning frame. A waiter
// keeps its own futex word on the native stack so a change to the guest
// value alone cannot wake it. A single lock serializes compare-and-enqueue,
// notification and removal, including for overlapping wait32 and wait64.
fn wait_lock(a: X64Asm&) {
    let retry = x64_new_label(a);
    let locked = x64_new_label(a);
    x64_bind(a,retry);
    x64_mov_ri32(a,RAX,1);
    a.code.append("\x87\x03"); // xchg eax,[rbx]
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_E,locked);
    a.code.append("\xf3\x90"); // pause
    x64_jmp(a,retry);
    x64_bind(a,locked);
}

fn wait_unlock(a: X64Asm&) {
    x64_xor_rr(a,false,R10,R10);
    x64_mov_mr(a,false,RBX,0,R10);
}

// notify(StoreState*, address, count) -> number selected in FIFO order.
fn store_notify(a: X64Asm&) {
    let check = x64_new_label(a);
    let next = x64_new_label(a);
    let done = x64_new_label(a);
    x64_push(a,RBX);
    x64_mov_rm(a,true,RBX,RDI,432);
    x64_mov_rr(a,true,R8,RSI);
    x64_mov_rr(a,false,R9,RDX);
    wait_lock(a);
    x64_mov_rm(a,true,RDI,RBX,8);
    x64_xor_rr(a,false,R10,R10);
    x64_bind(a,check);
    x64_cmp_rr(a,false,R10,R9);
    x64_jcc(a,CC_E,done);
    x64_test_rr(a,true,RDI,RDI);
    x64_jcc(a,CC_E,done);
    x64_mov_rm(a,true,RAX,RDI,8);
    x64_cmp_rr(a,true,RAX,R8);
    x64_jcc(a,CC_NE,next);
    x64_mov_rm(a,false,RAX,RDI,0);
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_NE,next);
    x64_mov_ri32(a,RDX,1);
    x64_mov_mr(a,false,RDI,0,RDX);
    x64_mov_ri32(a,RSI,129); // FUTEX_WAKE_PRIVATE
    x64_mov_ri32(a,RAX,202);
    x64_syscall(a);
    x64_add_ri(a,false,R10,1);
    x64_bind(a,next);
    x64_mov_rm(a,true,RDI,RDI,16);
    x64_jmp(a,check);
    x64_bind(a,done);
    x64_mov_rr(a,false,RAX,R10);
    wait_unlock(a);
    x64_pop(a,RBX);
    x64_ret(a);
}

fn wait_clock(a: X64Asm&) {
    x64_mov_ri32(a,RDI,1); // CLOCK_MONOTONIC
    x64_mov_rr(a,true,RSI,RSP);
    x64_add_ri(a,true,RSI,32);
    x64_mov_ri32(a,RAX,228); // clock_gettime
    x64_syscall(a);
    x64_mov_rm(a,true,RAX,RSP,32);
    x64_mov_ri32(a,RCX,1000000000);
    x64_imul_rr(a,true,RAX,RCX);
    x64_mov_rm(a,true,RCX,RSP,40);
    x64_add_rr(a,true,RAX,RCX);
}

// wait(StoreState*, address, expected, timeout_ns, is64) -> 0, 1 or 2.
// RSP holds signal, address, next, prev, then a scratch timespec.
fn store_wait(a: X64Asm&) {
    let mismatch = x64_new_label(a);
    let timeout = x64_new_label(a);
    let woken = x64_new_label(a);
    let done = x64_new_label(a);
    let narrow = x64_new_label(a);
    let compared = x64_new_label(a);
    let first = x64_new_label(a);
    let linked = x64_new_label(a);
    x64_push(a,RBX);
    x64_push(a,R12);
    x64_push(a,R13);
    x64_sub_ri(a,true,RSP,48);
    x64_mov_rm(a,true,RBX,RDI,432);
    // The command host may supply a separate explicit interruption word.
    // Epoch expiry alone cannot stand in for an atomic notification.
    x64_mov_rm(a,true,R12,RDI,512+216);
    x64_mov_rm(a,true,RAX,RDI,504);
    x64_test_rr(a,true,RAX,RAX);
    x64_cmovcc(a,true,CC_NE,R12,RAX);
    x64_mov_rr(a,true,R13,RCX);
    wait_lock(a);
    x64_mov_rm(a,false,RAX,R12,0);
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_NE,woken);
    x64_test_rr(a,false,R8,R8);
    x64_jcc(a,CC_E,narrow);
    x64_mov_rm(a,true,RAX,RSI,0);
    x64_cmp_rr(a,true,RAX,RDX);
    x64_jmp(a,compared);
    x64_bind(a,narrow);
    x64_mov_rm(a,false,RAX,RSI,0);
    x64_cmp_rr(a,false,RAX,RDX);
    x64_bind(a,compared);
    x64_jcc(a,CC_NE,mismatch);
    x64_test_rr(a,true,R13,R13);
    x64_jcc(a,CC_E,timeout);
    x64_xor_rr(a,false,RAX,RAX);
    x64_mov_mr(a,true,RSP,0,RAX);
    x64_mov_mr(a,true,RSP,8,RSI);
    x64_mov_mr(a,true,RSP,16,RAX);
    x64_mov_rm(a,true,RAX,RBX,16);
    x64_mov_mr(a,true,RSP,24,RAX);
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_E,first);
    x64_mov_mr(a,true,RAX,16,RSP);
    x64_jmp(a,linked);
    x64_bind(a,first);
    x64_mov_mr(a,true,RBX,8,RSP);
    x64_bind(a,linked);
    x64_mov_mr(a,true,RBX,16,RSP);
    wait_unlock(a);

    // Poll interruption at most 10 ms apart. Recompute the remaining
    // duration after a signal or a spurious wake, preserving the deadline.
    let forever = x64_new_label(a);
    let poll = x64_new_label(a);
    let sleep = x64_new_label(a);
    let remove = x64_new_label(a);
    x64_test_rr(a,true,R13,R13);
    x64_jcc(a,CC_L,forever);
    wait_clock(a);
    x64_add_rr(a,true,R13,RAX);
    x64_jmp(a,poll);
    x64_bind(a,forever);
    x64_mov_ri64(a,R13,0xffffffffffffffff);
    x64_bind(a,poll);
    x64_mov_rm(a,false,RAX,RSP,0);
    x64_mov_rm(a,false,RCX,R12,0);
    x64_or_rr(a,false,RAX,RCX);
    x64_jcc(a,CC_NE,remove);
    wait_clock(a);
    x64_cmp_rr(a,true,RAX,R13);
    x64_jcc(a,CC_AE,remove);
    x64_mov_rr(a,true,RCX,R13);
    x64_sub_rr(a,true,RCX,RAX);
    x64_cmp_ri(a,true,RCX,10000000);
    x64_jcc(a,CC_B,sleep);
    x64_mov_ri32(a,RCX,10000000);
    x64_bind(a,sleep);
    x64_xor_rr(a,false,RDX,RDX);
    x64_mov_mr(a,true,RSP,32,RDX);
    x64_mov_mr(a,true,RSP,40,RCX);
    x64_mov_rr(a,true,R10,RSP);
    x64_add_ri(a,true,R10,32);
    x64_mov_rr(a,true,RDI,RSP);
    x64_mov_ri32(a,RSI,128); // FUTEX_WAIT_PRIVATE
    x64_mov_ri32(a,RAX,202);
    x64_syscall(a);
    x64_jmp(a,poll);

    let head = x64_new_label(a);
    let tail = x64_new_label(a);
    let back = x64_new_label(a);
    let removed = x64_new_label(a);
    x64_bind(a,remove);
    wait_lock(a);
    x64_mov_rm(a,true,RCX,RSP,16);
    x64_mov_rm(a,true,RDX,RSP,24);
    x64_test_rr(a,true,RDX,RDX);
    x64_jcc(a,CC_E,head);
    x64_mov_mr(a,true,RDX,16,RCX);
    x64_jmp(a,back);
    x64_bind(a,head);
    x64_mov_mr(a,true,RBX,8,RCX);
    x64_bind(a,back);
    x64_test_rr(a,true,RCX,RCX);
    x64_jcc(a,CC_E,tail);
    x64_mov_mr(a,true,RCX,24,RDX);
    x64_jmp(a,removed);
    x64_bind(a,tail);
    x64_mov_mr(a,true,RBX,16,RDX);
    x64_bind(a,removed);
    x64_mov_rm(a,false,RAX,RSP,0);
    x64_mov_rm(a,false,RCX,R12,0);
    x64_or_rr(a,false,RAX,RCX);
    x64_jcc(a,CC_NE,woken);
    x64_bind(a,timeout);
    x64_mov_ri32(a,RAX,2);
    x64_jmp(a,done);
    x64_bind(a,mismatch);
    x64_mov_ri32(a,RAX,1);
    x64_jmp(a,done);
    x64_bind(a,woken);
    x64_xor_rr(a,false,RAX,RAX);
    x64_bind(a,done);
    wait_unlock(a);
    x64_add_ri(a,true,RSP,48);
    x64_pop(a,R13);
    x64_pop(a,R12);
    x64_pop(a,RBX);
    x64_ret(a);
}
