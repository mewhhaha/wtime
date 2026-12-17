namespace waot;

import decode.module;
import aot.x64_asm;
import aot.x64_simd;
import aot.store_calls;

// The Store owns the wait queue. Pass the effective host address so
// independent instances using the same memory meet on the same queue.
fn store_atomic_event(a: X64Asm&, sub: u16) {
    x64_mov_rr(a,sub == 2,RDX,RCX);
    if sub != 0 {
        x64_mov_rr(a,true,RCX,R8);
        x64_mov_ri32(a,R8,if sub == 2 { 1 } else { 0 });
    }
    x64_push(a,RBP);
    x64_mov_rr(a,true,RBP,RSP);
    a.code.append("\x48\x83\xe4\xf0"); // and rsp,-16
    x64_sub_ri(a,true,RSP,96);
    store_host_xmm(a,0,true);
    x64_mov_rm(a,true,RDI,R15,144);
    x64_mov_rm(a,true,RAX,RDI,if sub == 0 { 160 } else { 152 });
    a.code.append("\xff\xd0"); // call rax
    store_host_xmm(a,0,false);
    x64_mov_rr(a,true,RSP,RBP);
    x64_pop(a,RBP);
    x64_mov_rr(a,false,RAX,RAX);
    x64_push(a,RAX);
}

// Standalone programs and Library Protocol guests share Linux private
// futex queues. RSI is the checked address, RCX the expected value or
// wake count, and R8 the signed timeout in nanoseconds.
fn x64_atomic_event(a: X64Asm&, sub: u16) {
    let done = x64_new_label(a);
    x64_mov_rr(a,true,RDI,RSI);
    if sub == 0 {
        let wake = x64_new_label(a);
        x64_mov_rr(a,false,RDX,RCX);
        x64_cmp_ri(a,false,RDX,0x7fffffff);
        x64_jcc(a,CC_BE,wake);
        x64_mov_ri32(a,RDX,0x7fffffff);
        x64_bind(a,wake);
        x64_mov_ri32(a,RSI,129); // FUTEX_WAKE_PRIVATE
        x64_mov_ri32(a,RAX,202);
        x64_syscall(a);
        x64_test_rr(a,true,RAX,RAX);
        x64_jcc(a,CC_GE,done);
        x64_xor_rr(a,false,RAX,RAX);
    } else {
        let retry = x64_new_label(a);
        let mismatch = x64_new_label(a);
        let timed = x64_new_label(a);
        let wide = sub == 2;
        x64_mov_rr(a,wide,R9,RCX);
        x64_mov_ri32(a,RSI,128); // FUTEX_WAIT_PRIVATE
        x64_sub_ri(a,true,RSP,16);
        x64_xor_rr(a,false,R10,R10); // Null timespec for an infinite wait.
        x64_test_rr(a,true,R8,R8);
        x64_jcc(a,CC_L,retry);
        x64_mov_rr(a,true,RAX,R8);
        x64_xor_rr(a,false,RDX,RDX);
        x64_mov_ri32(a,R10,1000000000);
        x64_div(a,true,R10);
        x64_mov_mr(a,true,RSP,0,RAX);
        x64_mov_mr(a,true,RSP,8,RDX);
        x64_mov_rr(a,true,R10,RSP);
        x64_bind(a,retry);
        // Linux compares the low word. Check all 64 bits before
        // sleeping and again after each signal interruption.
        x64_mov_rm(a,wide,RAX,RDI,0);
        x64_cmp_rr(a,wide,RAX,R9);
        x64_jcc(a,CC_NE,mismatch);
        x64_test_rr(a,true,R8,R8);
        x64_jcc(a,CC_E,timed);
        x64_mov_rr(a,false,RDX,R9);
        x64_mov_ri32(a,RAX,202);
        x64_syscall(a);
        x64_test_rr(a,true,RAX,RAX);
        x64_jcc(a,CC_E,done);
        x64_cmp_ri(a,true,RAX,-4); // EINTR
        x64_jcc(a,CC_E,retry);
        x64_cmp_ri(a,true,RAX,-110); // ETIMEDOUT
        x64_jcc(a,CC_E,timed);
        x64_bind(a,mismatch);
        x64_mov_ri32(a,RAX,1);
        x64_jmp(a,done);
        x64_bind(a,timed);
        x64_mov_ri32(a,RAX,2);
    }
    x64_bind(a,done);
    if sub != 0 { x64_add_ri(a,true,RSP,16); }
    x64_push(a,RAX);
}

// Aligned x64 loads are atomic. Stores use xchg, which has an implicit
// lock with a memory operand. A locked cmpxchg publishes each successful
// update and supplies the next observed value if we have to retry.
fn store_atomic_load(a: X64Asm&, width: u8) {
    if width == 1 { a.code.append("\x0f\xb6\x06"); } // movzx eax,byte [rsi]
    else if width == 2 { a.code.append("\x0f\xb7\x06"); }
    else { x64_mov_rm(a,width == 8,RAX,RSI,0); }
}

fn store_atomic_update(a: X64Asm&, kind: u16, width: u8) {
    if kind == 0 {
        store_atomic_load(a,width);
        x64_push(a,RAX);
        return;
    }
    if kind == 1 || kind == 7 {
        if width == 2 { a.code.push(0x66); }
        if width == 8 { a.code.push(0x48); }
        a.code.push(if width == 1 { 0x86 } else { 0x87 });
        x64_modrm_disp(a,RCX,RSI,0);
        if kind == 1 { return; }
        x64_mov_rr(a,true,RAX,RCX);
    } else {
        let retry = x64_new_label(a);
        if kind == 8 {
            x64_mov_rr(a,true,RAX,R8);
            x64_mov_rr(a,true,RDX,RCX);
        } else {
            store_atomic_load(a,width);
            x64_bind(a,retry);
            x64_mov_rr(a,true,RDX,RAX);
            if kind == 2 { x64_add_rr(a,true,RDX,RCX); }
            else if kind == 3 { x64_sub_rr(a,true,RDX,RCX); }
            else if kind == 4 { x64_and_rr(a,true,RDX,RCX); }
            else if kind == 5 { x64_or_rr(a,true,RDX,RCX); }
            else { x64_xor_rr(a,true,RDX,RCX); }
        }
        a.code.push(0xf0);
        if width == 2 { a.code.push(0x66); }
        if width == 8 { a.code.push(0x48); }
        a.code.push(0x0f);
        a.code.push(if width == 1 { 0xb0 } else { 0xb1 });
        x64_modrm_disp(a,RDX,RSI,0);
        if kind != 8 { x64_jcc(a,CC_NE,retry); }
    }
    // Success leaves the upper part of the expected register intact.
    if width == 1 { a.code.append("\x0f\xb6\xc0"); }
    else if width == 2 { a.code.append("\x0f\xb7\xc0"); }
    else if width == 4 { x64_mov_rr(a,false,RAX,RAX); }
    x64_push(a,RAX);
}

fn store_atomic(a: X64Asm&, m: const wdec::Module&, ins: wdec::Instruction,
    wide: bool, bounds: i64, unaligned: i64, unreachable_trap: i64, spectre: bool, store: bool) {
    let sub = ins.opcode-0xfe00;
    if sub == 3 { a.code.append("\x0f\xae\xf0"); return; } // mfence
    let mt,_ = wdec::mod_memory_type(m,ins.b);
    if (sub == 1 || sub == 2) && !mt.shared {
        x64_jmp(a,unreachable_trap);
        return;
    }
    let widths: u8[7] = [4,8,1,2,1,2,4];
    var width: u8 = 4;
    var kind: u16 = 0;
    if sub < 3 {
        if sub == 2 { width = 8; }
        if sub != 0 { x64_pop(a,R8); } // timeout
        x64_pop(a,RCX);
    } else {
        kind = (sub-16)/7;
        width = widths[(sub-16)%7];
        if kind != 0 { x64_pop(a,RCX); }
        if kind == 8 { x64_pop(a,R8); } // expected
    }
    x64_pop(a,RAX);
    x64_emit_mem_bounds(a,wide,ins.u64_val,width,bounds,unaligned);
    if spectre { store_fence(a); }
    x64_mov_rr(a,true,RSI,R12);
    x64_add_rr(a,true,RSI,RAX);
    if sub >= 16 { store_atomic_update(a,kind,width); }
    else if mt.shared && store { store_atomic_event(a,sub); }
    else if mt.shared { x64_atomic_event(a,sub); }
    else {
        x64_xor_rr(a,false,RAX,RAX);
        x64_push(a,RAX); // notify on a private memory
    }
}
