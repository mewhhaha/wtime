namespace waot;

import std;
import aot.x64_asm;

let THREAD_CONTEXT: i32 = 1024; // in the control page of a tool's thread: a copy of the context

fn host_return(a: X64Asm&, argc: i32, result: bool, record: bool = false) {
    x64_pop(a, R11);
    if record { a.returns.registers = a.code.len; }
    if argc > 0 { x64_add_ri(a, true, RSP, argc * 8); }
    if result { x64_push(a, RAX); }
    x64_push(a, R11);
    if record { a.returns.saved = a.code.len; }
    if a.exceptions { x64_xor_rr(a,false,R11,R11); }
    x64_ret(a);
    if record { a.returns.end = a.code.len; }
}

// Linux clock_gettime. Input RDI is the clock ID, result RAX is nanoseconds.
// Also clobbers RSI, RCX, RDX, R11.
fn host_clock(a: X64Asm&) {
    x64_sub_ri(a, true, RSP, 16);
    x64_mov_rr(a, true, RSI, RSP);
    x64_mov_ri32(a, RAX, 228);
    x64_syscall(a);
    x64_mov_rm(a, true, RAX, RSP, 0);
    x64_mov_ri32(a, RDX, 1000000000);
    x64_imul_rr(a, true, RAX, RDX);
    x64_mov_rm(a, true, RDX, RSP, 8);
    x64_add_rr(a, true, RAX, RDX);
    x64_add_ri(a, true, RSP, 16);
}

fn host_timestamp(a: X64Asm&, slot: i32) {
    x64_mov_ri32(a, RDI, 1);
    host_clock(a);
    x64_mov_mr(a, true, R15, slot, RAX);
}

fn host_guest_clock(a: X64Asm&, wasi: bool, wall: bool) {
    let finish = x64_new_label(a);
    let absolute = x64_new_label(a);
    let ready = x64_new_label(a);
    x64_mov_rm(a, true, R8, R15, CLOCK_STEP);
    x64_mov_ri32(a, RAX, if wasi { 2 } else { 0 });
    x64_cmp_ri(a, true, R8, -1);
    x64_jcc(a, CC_E, finish);
    if wasi {
        x64_mov_rm(a, false, R9, RSP, 8);
        x64_mov_rr(a, true, RDX, R9);
        x64_add_ri(a, true, RDX, 8);
        x64_mov_ri32(a, RAX, 21);
        if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, RDX, R15, a.mem0_len_slot); }
        else { x64_cmp_rr(a, true, RDX, R13); }
        x64_jcc(a, CC_A, finish);
        x64_mov_rm(a, false, RDI, RSP, 24);
        x64_mov_ri32(a, RAX, 28);
        x64_cmp_ri(a, false, RDI, 1);
        x64_jcc(a, CC_A, finish);
    } else {
        x64_mov_ri32(a, RDI, if wall { 0 } else { 1 });
    }
    host_clock(a);
    x64_test_rr(a, false, RDI, RDI);
    x64_jcc(a, CC_E, absolute);
    x64_mov_rm(a, true, RDX, R15, CLOCK_ORIGIN);
    x64_sub_rr(a, true, RAX, RDX);
    x64_bind(a, absolute);
    x64_cmp_ri(a, true, R8, 1);
    x64_jcc(a, CC_BE, ready);
    x64_xor_rr(a, false, RDX, RDX);
    x64_div(a, true, R8);
    x64_imul_rr(a, true, RAX, R8);
    x64_bind(a, ready);
    if wasi {
        x64_store_idx64(a, R12, R9, RAX);
        x64_xor_rr(a, false, RAX, RAX);
    }
    x64_bind(a, finish);
    host_return(a, if wasi { 3 } else { 0 }, true);
}

// Compare the NUL-terminated option at RSI without reading past a short argument.
fn host_option(a: X64Asm&, name: const u8[:], mismatch: i64) {
    let pos = x64_add_rodata(a, name);
    a.rodata.push(0);
    x64_mov_rodata_addr(a, RDI, pos);
    x64_mov_ri32(a, RCX, (name.len + 1) as u32);
    a.code.push(0xf3); a.code.push(0xa6); // repe cmpsb
    x64_jcc(a, CC_NE, mismatch);
}

fn host_next_arg(a: X64Asm&, missing: i64) {
    x64_test_rr(a, true, R8, R8);
    x64_jcc(a, CC_E, missing);
    x64_mov_rm(a, true, RSI, R9, 0);
    x64_add_ri(a, true, R9, 8);
    x64_sub_ri(a, true, R8, 1);
}

// Read a nonempty unsigned decimal argument at RSI into RAX.
fn host_parse_number(a: X64Asm&, invalid: i64) {
    let digit = x64_new_label(a);
    let multiply = x64_new_label(a);
    let done = x64_new_label(a);
    x64_xor_rr(a, false, RCX, RCX);
    x64_xor_rr(a, false, RAX, RAX);
    x64_mov_ri32(a, RDI, 10);
    x64_mov_ri64(a, R10, 1844674407370955161);
    x64_bind(a, digit);
    x64_load_idx8_zx(a, RDX, RSI, RCX);
    x64_test_rr(a, false, RDX, RDX);
    x64_jcc(a, CC_E, done);
    x64_sub_ri(a, false, RDX, 48);
    x64_cmp_ri(a, false, RDX, 9);
    x64_jcc(a, CC_A, invalid);
    x64_cmp_rr(a, true, RAX, R10);
    x64_jcc(a, CC_A, invalid);
    x64_jcc(a, CC_B, multiply);
    x64_cmp_ri(a, false, RDX, 5);
    x64_jcc(a, CC_A, invalid);
    x64_bind(a, multiply);
    x64_imul_rr(a, true, RAX, RDI);
    x64_add_rr(a, true, RAX, RDX);
    x64_add_ri(a, true, RCX, 1);
    x64_jmp(a, digit);
    x64_bind(a, done);
    x64_test_rr(a, true, RCX, RCX);
    x64_jcc(a, CC_E, invalid);
}

fn host_options(a: X64Asm&) {
    let next = x64_new_label(a);
    let timing = x64_new_label(a);
    let deny = x64_new_label(a);
    let coarsen = x64_new_label(a);
    let files = x64_new_label(a);
    let env = x64_new_label(a);
    let output = x64_new_label(a);
    let rest = x64_new_label(a);
    let invalid = x64_new_label(a);
    let parse_num = x64_new_label(a);
    let done = x64_new_label(a);
    x64_xor_rr(a, false, RAX, RAX);
    x64_mov_mr(a, true, R15, CLOCK_STEP, RAX);
    x64_mov_mr(a, true, R15, TIMING_PATH, RAX);
    x64_mov_mr(a, true, R15, DIR_COUNT, RAX);
    x64_mov_mr(a, true, R15, FILE_WRITTEN, RAX);
    x64_mov_mr(a, true, R15, ENV_COUNT, RAX);
    x64_mov_mr(a, true, R15, PROGRAM, RAX);
    x64_mov_mr(a, true, R15, FORK_STATE, RAX);
    x64_mov_mr(a, true, R15, ROOT_GRANT, RAX);
    x64_mov_mr(a, true, R15, FILE_BUFFER, RAX);
    x64_mov_rr(a, true, RAX, R8);
    x64_shift_imm(a, true, 4, RAX, 3);
    x64_add_rr(a, true, RAX, R9);
    x64_add_ri(a, true, RAX, 8);
    x64_mov_mr(a, true, R15, ENVP, RAX);
    x64_xor_rr(a, false, RAX, RAX);
    x64_mov_mr(a, true, R15, RESERVING, RAX);
    x64_mov_ri32(a, RAX, 268435456);
    x64_mov_mr(a, true, R15, OUTPUT_LIMIT, RAX);
    host_next_arg(a, done); // program name
    x64_mov_mr(a, true, R15, PROGRAM, RSI);
    x64_bind(a, next);
    host_next_arg(a, done);
    host_option(a, "--", timing);
    x64_jmp(a, done);
    x64_bind(a, timing);
    x64_mov_rm(a, true, RSI, R9, -8);
    host_option(a, "--timing-json", deny);
    host_next_arg(a, invalid);
    x64_mov_mr(a, true, R15, TIMING_PATH, RSI);
    x64_jmp(a, next);
    x64_bind(a, deny);
    x64_mov_rm(a, true, RSI, R9, -8);
    host_option(a, "--no-clock", coarsen);
    x64_mov_ri64(a, RAX, 0xffffffffffffffff);
    x64_mov_mr(a, true, R15, CLOCK_STEP, RAX);
    x64_jmp(a, next);
    x64_bind(a, coarsen);
    x64_mov_rm(a, true, RSI, R9, -8);
    host_option(a, "--clock-coarsen-ns", files);
    host_next_arg(a, invalid);
    x64_call(a, parse_num);
    x64_test_rr(a, true, RAX, RAX);
    x64_jcc(a, CC_E, invalid);
    x64_cmp_ri(a, true, RAX, -1);
    x64_jcc(a, CC_E, invalid);
    x64_mov_mr(a, true, R15, CLOCK_STEP, RAX);
    x64_jmp(a, next);
    x64_bind(a, files);
    x64_mov_rm(a, true, RSI, R9, -8);
    host_option(a, "--allow-files", env);
    host_next_arg(a, invalid);
    x64_mov_rm(a, true, R10, R15, DIR_COUNT);
    x64_cmp_ri(a, true, R10, 32);
    x64_jcc(a, CC_AE, invalid);
    x64_mov_rr(a, true, RDI, RSI);
    x64_mov_ri32(a, RSI, 0x90000); // O_DIRECTORY | O_CLOEXEC
    x64_mov_ri32(a, RAX, 2);
    x64_syscall(a);
    x64_cmp_ri(a, true, RAX, 0);
    x64_jcc(a, CC_L, invalid);
    x64_mov_rr(a, true, RCX, R10);
    x64_shift_imm(a, true, 4, RCX, 3);
    x64_add_ri(a, true, RCX, DIR_FDS);
    x64_store_idx64(a, R15, RCX, RAX);
    x64_add_ri(a, true, R10, 1);
    x64_mov_mr(a, true, R15, DIR_COUNT, R10);
    x64_jmp(a, next);
    x64_bind(a, env);
    x64_mov_rm(a, true, RSI, R9, -8);
    host_option(a, "--allow-env", output);
    host_next_arg(a, invalid);
    x64_mov_rm(a, true, R10, R15, ENV_COUNT);
    x64_cmp_ri(a, true, R10, CTX_ENV_LIMIT);
    x64_jcc(a, CC_AE, invalid);
    x64_mov_rr(a, true, RCX, R10);
    x64_shift_imm(a, true, 4, RCX, 3);
    x64_add_ri(a, true, RCX, ENV_KEYS);
    x64_store_idx64(a, R15, RCX, RSI);
    x64_add_ri(a, true, R10, 1);
    x64_mov_mr(a, true, R15, ENV_COUNT, R10);
    x64_jmp(a, next);
    x64_bind(a, output);
    x64_mov_rm(a, true, RSI, R9, -8);
    let limits = x64_new_label(a);
    host_option(a, "--output-limit", limits);
    host_next_arg(a, invalid);
    x64_call(a, parse_num);
    x64_mov_mr(a, true, R15, OUTPUT_LIMIT, RAX);
    x64_jmp(a, next);
    x64_bind(a, limits);
    let owned = x64_new_label(a);
    x64_mov_rm(a, true, RSI, R9, -8);
    host_option(a, "--allow-fork", owned);
    x64_mov_ri32(a, RAX, 1);
    x64_mov_mr(a, true, R15, FORK_STATE, RAX);
    x64_jmp(a, next);
    // The launcher owns these limits. Consume their arguments so later
    // host options are still applied before the guest argument boundary.
    x64_bind(a, owned);
    for flag in ["--time-limit", "--stack-limit-mib"] {
        let miss = x64_new_label(a);
        x64_mov_rm(a, true, RSI, R9, -8);
        host_option(a, flag, miss);
        host_next_arg(a, done);
        x64_jmp(a, next);
        x64_bind(a, miss);
    }
    x64_jmp(a, rest);
    x64_bind(a, invalid);
    x64_mov_ri32(a, RDI, 2);
    x64_mov_ri32(a, RAX, 231);
    x64_syscall(a);
    x64_bind(a, parse_num);
    host_parse_number(a, invalid);
    x64_ret(a);
    x64_bind(a, rest);
    x64_sub_ri(a, true, R9, 8);
    x64_add_ri(a, true, R8, 1);
    x64_bind(a, done);
    x64_mov_mr(a, true, R15, 16, R8);
    x64_mov_mr(a, true, R15, 24, R9);

    let stamp = x64_new_label(a);
    let skip = x64_new_label(a);
    x64_mov_rm(a, true, RAX, R15, CLOCK_STEP);
    x64_cmp_ri(a, true, RAX, -1);
    x64_jcc(a, CC_NE, stamp);
    x64_mov_rm(a, true, RAX, R15, TIMING_PATH);
    x64_test_rr(a, true, RAX, RAX);
    x64_jcc(a, CC_E, skip);
    x64_bind(a, stamp);
    host_timestamp(a, CLOCK_ORIGIN);
    x64_mov_mr(a, true, R15, START_NS, RAX);
    x64_bind(a, skip);
}

// Linux CLI startup grants the root directory for ordinary file paths
// and ignores SIGPIPE so a broken pipe is reported through write.
fn host_cli_root(a: X64Asm&) {
    // Grant "/" to DIR_FDS[0] so wt_cli_input preserves native kernel path resolution
    let slash_off = x64_add_rodata(a, "/");
    a.rodata.push(0);
    x64_mov_rodata_addr(a, RDI, slash_off);
    x64_mov_ri32(a, RSI, 0x90000); // O_DIRECTORY | O_CLOEXEC
    x64_mov_ri32(a, RAX, 2); // SYS_open
    x64_syscall(a);
    let no_root = x64_new_label(a);
    x64_cmp_ri(a, true, RAX, 0);
    x64_jcc(a, CC_L, no_root);
    x64_mov_mr(a, true, R15, DIR_FDS, RAX);
    x64_mov_ri32(a, RAX, 1);
    x64_mov_mr(a, true, R15, DIR_COUNT, RAX);
    x64_bind(a, no_root);
    // rt_sigaction(SIGPIPE=13, {SIG_IGN=1, 0, 0, 0}, NULL, 8)
    x64_sub_ri(a, true, RSP, 32);
    x64_mov_ri32(a, RAX, 1);
    x64_mov_mr(a, true, RSP, 0, RAX);
    x64_xor_rr(a, false, RAX, RAX);
    x64_mov_mr(a, true, RSP, 8, RAX);
    x64_mov_mr(a, true, RSP, 16, RAX);
    x64_mov_mr(a, true, RSP, 24, RAX);
    x64_mov_ri32(a, RDI, 13);
    x64_mov_rr(a, true, RSI, RSP);
    x64_xor_rr(a, false, RDX, RDX);
    x64_mov_ri32(a, R10, 8);
    x64_mov_ri32(a, RAX, 13);
    x64_syscall(a);
    x64_add_ri(a, true, RSP, 32);
}

fn host_cli_options(a: X64Asm&, allow_env: bool = false) {
    let done = x64_new_label(a);
    host_timestamp(a, CLOCK_ORIGIN);
    x64_mov_mr(a, true, R15, START_NS, RAX);
    x64_xor_rr(a, false, RAX, RAX);
    x64_mov_mr(a, true, R15, CLOCK_STEP, RAX);
    x64_mov_mr(a, true, R15, TIMING_PATH, RAX);
    x64_mov_mr(a, true, R15, DIR_COUNT, RAX);
    x64_mov_mr(a, true, R15, FILE_WRITTEN, RAX);
    x64_mov_mr(a, true, R15, ENV_COUNT, RAX);
    x64_mov_mr(a, true, R15, PROGRAM, RAX);
    x64_mov_mr(a, true, R15, FORK_STATE, RAX);
    x64_mov_mr(a, true, R15, ROOT_GRANT, RAX);
    x64_mov_mr(a, true, R15, FILE_BUFFER, RAX);
    x64_mov_rr(a, true, RAX, R8);
    x64_shift_imm(a, true, 4, RAX, 3);
    x64_add_rr(a, true, RAX, R9);
    x64_add_ri(a, true, RAX, 8);
    if a.platform_call >= 0 {
        // Private tool startup supplies envp or null in the last slot.
        // Match the direct host launcher's explicit --allow-env '*' grant.
        let empty = x64_new_label(a);
        x64_mov_rm(a,true,RDX,RAX,0);
        x64_test_rr(a,true,RDX,RDX);
        x64_jcc(a,CC_E,empty);
        x64_mov_rr(a,true,RAX,RDX);
        x64_mov_mi32(a,true,R15,ENV_KEYS+8,42);
        x64_lea_disp(a,RDX,R15,ENV_KEYS+8);
        x64_mov_mr(a,true,R15,ENV_KEYS,RDX);
        x64_mov_mi32(a,true,R15,ENV_COUNT,1);
        x64_bind(a,empty);
    } else if allow_env {
        x64_mov_mi32(a,true,R15,ENV_KEYS+8,42);
        x64_lea_disp(a,RDX,R15,ENV_KEYS+8);
        x64_mov_mr(a,true,R15,ENV_KEYS,RDX);
        x64_mov_mi32(a,true,R15,ENV_COUNT,1);
    }
    x64_mov_mr(a, true, R15, ENVP, RAX);
    x64_xor_rr(a, false, RAX, RAX);
    x64_mov_mr(a, true, R15, RESERVING, RAX);
    x64_mov_ri32(a, RAX, 268435456);
    x64_mov_mr(a, true, R15, OUTPUT_LIMIT, RAX);
    if a.platform_call < 0 { host_cli_root(a); }
    host_next_arg(a, done); // program name
    x64_mov_mr(a, true, R15, PROGRAM, RSI);
    x64_bind(a, done);
    x64_mov_mr(a, true, R15, 16, R8);
    x64_mov_mr(a, true, R15, 24, R9);
}

// Write to RDI. An interrupted or short write can leave a suffix to retry.
fn host_write(a: X64Asm&) {
    let again = x64_new_label(a);
    let done = x64_new_label(a);
    x64_bind(a, again);
    x64_mov_ri32(a, RAX, 1);
    x64_syscall(a);
    x64_cmp_ri(a, true, RAX, -4);
    x64_jcc(a, CC_E, again);
    x64_cmp_ri(a, true, RAX, 0);
    x64_jcc(a, CC_LE, done);
    x64_add_rr(a, true, RSI, RAX);
    x64_sub_rr(a, true, RDX, RAX);
    x64_jcc(a, CC_NE, again);
    x64_bind(a, done);
}

fn host_literal(a: X64Asm&, text: const u8[:], writer: i64 = -1) {
    let off = x64_add_rodata(a, text);
    x64_mov_rodata_addr(a, RSI, off);
    x64_mov_ri32(a, RDX, text.len as u32);
    if writer >= 0 { x64_call(a, writer); } else { host_write(a); }
}

// Format RAX backwards into a private stack buffer. Use unsigned division
// even for signed inputs so INT64_MIN has a representable magnitude.
fn host_decimal(a: X64Asm&, signed: bool) {
    let digits = x64_new_label(a);
    let positive = x64_new_label(a);
    x64_mov_rr(a, true, RSI, RSP);
    x64_sub_ri(a, true, RSP, 32);
    x64_xor_rr(a, false, R8, R8);
    if signed {
        x64_test_rr(a, true, RAX, RAX);
        x64_jcc(a, CC_GE, positive);
        x64_sub_rr(a, true, R8, RAX);
        x64_mov_rr(a, true, RAX, R8);
        x64_mov_ri32(a, R8, 1);
    }
    x64_bind(a, positive);
    x64_mov_ri32(a, R10, 10);
    x64_xor_rr(a, false, RCX, RCX);
    x64_bind(a, digits);
    x64_xor_rr(a, false, RDX, RDX);
    x64_div(a, true, R10);
    x64_add_ri(a, false, RDX, 48);
    x64_sub_ri(a, true, RSI, 1);
    x64_store_idx8(a, RSI, RCX, RDX);
    x64_test_rr(a, true, RAX, RAX);
    x64_jcc(a, CC_NE, digits);
    if signed {
        let ready = x64_new_label(a);
        x64_test_rr(a, false, R8, R8);
        x64_jcc(a, CC_E, ready);
        x64_sub_ri(a, true, RSI, 1);
        x64_mov_ri32(a, RDX, 45);
        x64_store_idx8(a, RSI, RCX, RDX);
        x64_bind(a, ready);
    }
    x64_mov_rr(a, true, RDX, RSP);
    x64_add_ri(a, true, RDX, 32);
    x64_sub_rr(a, true, RDX, RSI);
    host_write(a);
    x64_add_ri(a, true, RSP, 32);
}

fn host_duration(a: X64Asm&, begin: i32, end: i32, decimal: i64) {
    x64_mov_rm(a, true, RAX, R15, end);
    x64_mov_rm(a, true, RDX, R15, begin);
    x64_sub_rr(a, true, RAX, RDX);
    x64_call(a, decimal);
}

// A process waits at its end until the system has freed its memory, and its
// parent waits with it: milliseconds for the gigabytes that processes made by
// wt_fork share. So one that has forked leaves its memory to a process that
// only waits for the end of this one. It has no stack of its own, so it may
// only make system calls. Without it, this one frees the memory as before.
fn leave_memory(a: X64Asm&) {
    let end = x64_new_label(a);
    let wait = x64_new_label(a);
    let gone = x64_new_label(a);
    x64_cmp_mi8(a, true, R15, FORK_STATE, 2); // the address of a table after the first fork
    x64_jcc(a, CC_B, end);
    x64_mov_rm(a, true, RAX, R15, FORK_STATE);
    x64_cmp_mi8(a, true, RAX, 0, 0); // not in a child
    x64_jcc(a, CC_NE, end);
    // All that reads what this process wrote should see its end now.
    x64_xor_rr(a, false, RDI, RDI);
    x64_mov_ri32(a, RSI, 0xffffffff);
    x64_xor_rr(a, false, RDX, RDX);
    x64_mov_ri32(a, RAX, 436); // close_range
    x64_syscall(a);
    x64_mov_ri32(a, RAX, 39); // getpid
    x64_syscall(a);
    x64_mov_rr(a, true, RBX, RAX);
    x64_mov_ri32(a, RDI, 0x100); // CLONE_VM, and no signal at its end
    x64_xor_rr(a, false, RSI, RSI);
    x64_xor_rr(a, false, RDX, RDX);
    x64_xor_rr(a, false, R10, R10);
    x64_xor_rr(a, false, R8, R8);
    x64_mov_ri32(a, RAX, 56); // clone
    x64_syscall(a);
    x64_test_rr(a, true, RAX, RAX);
    x64_jcc(a, CC_NE, end);
    x64_mov_ri32(a, RDI, 1); // PR_SET_PDEATHSIG
    x64_mov_ri32(a, RSI, 9);
    x64_mov_ri32(a, RAX, 157); // prctl
    x64_syscall(a);
    x64_mov_ri32(a, RAX, 110); // getppid
    x64_syscall(a);
    x64_cmp_rr(a, true, RAX, RBX);
    x64_jcc(a, CC_NE, gone);
    x64_bind(a, wait);
    x64_mov_ri32(a, RAX, 34); // pause
    x64_syscall(a);
    x64_jmp(a, wait);
    x64_bind(a, gone);
    x64_xor_rr(a, false, RDI, RDI);
    x64_mov_ri32(a, RAX, 231); // exit_group
    x64_syscall(a);
    x64_bind(a, end);
}

// Shared normal return, proc_exit and guest trap epilogue. RDI = exit code.
fn host_exit(a: X64Asm&, standalone: bool, forks: bool) -> i64 {
    let lbl = x64_new_label(a);
    x64_bind(a, lbl);
    if standalone {
        let done = x64_new_label(a);
        let write_fn = x64_new_label(a);
        let dec_fn = x64_new_label(a);
        x64_push(a, RDI);
        x64_mov_rm(a, true, RSI, R15, TIMING_PATH);
        x64_test_rr(a, true, RSI, RSI);
        x64_jcc(a, CC_E, done);
        host_timestamp(a, END_NS);
        x64_mov_rm(a, true, RDI, R15, TIMING_PATH);
        x64_mov_ri32(a, RSI, 0x241);
        x64_mov_ri32(a, RDX, 420);
        x64_mov_ri32(a, RAX, 2); // open
        x64_syscall(a);
        x64_cmp_ri(a, true, RAX, 0);
        x64_jcc(a, CC_L, done);
        x64_mov_rr(a, true, RDI, RAX);
        host_literal(a, "{\n  \"engine\": \"wtime-aot\",\n  \"compile_instantiate_ns\": ", write_fn);
        host_duration(a, CLOCK_ORIGIN, START_NS, dec_fn);
        host_literal(a, ",\n  \"compile_ns\": 0,\n  \"start_function_ns\": ", write_fn);
        host_duration(a, START_NS, END_NS, dec_fn);
        host_literal(a, ",\n  \"engine_total_ns\": ", write_fn);
        host_duration(a, CLOCK_ORIGIN, END_NS, dec_fn);
        host_literal(a, "\n}\n", write_fn);
        x64_mov_ri32(a, RAX, 3); // close
        x64_syscall(a);
        x64_bind(a, done);
        if forks && a.platform_call < 0 { leave_memory(a); }
        x64_pop(a, RDI);
        x64_mov_ri32(a, RAX, 231);
        x64_syscall(a);
        x64_ud2(a);

        // Local helpers for --timing-json (unreachable after exit_group)
        x64_bind(a, dec_fn);
        host_decimal(a, false);
        x64_ret(a);

        x64_bind(a, write_fn);
        host_write(a);
        x64_ret(a);
        return lbl;
    }
    x64_mov_ri32(a, RAX, 231);
    x64_syscall(a);
    x64_ud2(a);
    return lbl;
}

fn host_print(a: X64Asm&, name: const u8[:]) {
    x64_mov_ri32(a, RDI, 1);
    if name == "newline" {
        host_literal(a, "\n");
        host_return(a, 0, false);
        return;
    }
    x64_mov_rm(a, true, RAX, RSP, 8);
    if name == "print_bool" {
        let no = x64_new_label(a);
        let done = x64_new_label(a);
        x64_test_rr(a, false, RAX, RAX);
        x64_jcc(a, CC_E, no);
        host_literal(a, "true");
        x64_jmp(a, done);
        x64_bind(a, no);
        host_literal(a, "false");
        x64_bind(a, done);
    } else {
        host_decimal(a, name == "print_i64");
    }
    host_return(a, 1, false);
}

// Validate a guest slice before converting its byte offset to a host pointer.
fn host_range(a: X64Asm&, base: u8, size: u8, fault: i64) {
    x64_mov_rr(a, true, RAX, base);
    x64_add_rr(a, true, RAX, size);
    x64_jcc(a, CC_B, fault);
    if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, RAX, R15, a.mem0_len_slot); }
    else { x64_cmp_rr(a, true, RAX, R13); }
    x64_jcc(a, CC_A, fault);
}

fn host_wasi_io(a: X64Asm&, write: bool, wide: bool) {
    let bad_fd = x64_new_label(a);
    let fault = x64_new_label(a);
    let loop_lbl = x64_new_label(a);
    let retry = x64_new_label(a);
    let next = x64_new_label(a);
    let done = x64_new_label(a);
    let finish = x64_new_label(a);
    let width: i32 = if wide { 8 } else { 4 };
    x64_mov_rm(a, false, RDI, RSP, 32);
    if write {
        x64_cmp_ri(a, false, RDI, 1);
        x64_jcc(a, CC_B, bad_fd);
        x64_cmp_ri(a, false, RDI, 2);
        x64_jcc(a, CC_A, bad_fd);
    } else {
        x64_test_rr(a, false, RDI, RDI);
        x64_jcc(a, CC_NE, bad_fd);
    }
    x64_mov_rm(a, wide, R8, RSP, 8);
    x64_mov_ri32(a, RDX, width as u32);
    host_range(a, R8, RDX, fault);
    x64_mov_rm(a, wide, R8, RSP, 24); // current iovec
    x64_mov_rm(a, wide, R9, RSP, 16); // remaining count
    x64_xor_rr(a, false, R10, R10); // total
    x64_bind(a, loop_lbl);
    x64_test_rr(a, true, R9, R9);
    x64_jcc(a, CC_E, done);
    x64_mov_ri32(a, RDX, (width * 2) as u32);
    host_range(a, R8, RDX, fault);
    x64_mov_rr(a, true, RCX, R12);
    x64_add_rr(a, true, RCX, R8);
    x64_mov_rm(a, wide, RSI, RCX, 0);
    x64_mov_rm(a, wide, RDX, RCX, width);
    host_range(a, RSI, RDX, fault);
    x64_add_rr(a, true, RSI, R12);
    x64_bind(a, retry);
    x64_test_rr(a, true, RDX, RDX);
    x64_jcc(a, CC_E, next);
    x64_mov_ri32(a, RAX, if write { 1 } else { 0 });
    x64_syscall(a);
    x64_cmp_ri(a, true, RAX, -4);
    x64_jcc(a, CC_E, retry);
    x64_cmp_ri(a, true, RAX, 0);
    x64_jcc(a, CC_LE, done);
    x64_add_rr(a, true, R10, RAX);
    if write {
        x64_add_rr(a, true, RSI, RAX);
        x64_sub_rr(a, true, RDX, RAX);
        x64_jmp(a, retry);
    } else {
        x64_jmp(a, done);
    }
    x64_bind(a, next);
    x64_add_ri(a, true, R8, 2 * width);
    x64_sub_ri(a, true, R9, 1);
    x64_jmp(a, loop_lbl);
    x64_bind(a, done);
    x64_mov_rm(a, wide, R8, RSP, 8);
    x64_add_rr(a, true, R8, R12);
    x64_mov_mr(a, wide, R8, 0, R10);
    x64_xor_rr(a, false, RAX, RAX);
    x64_jmp(a, finish);
    x64_bind(a, bad_fd);
    x64_mov_ri32(a, RAX, 8);
    x64_jmp(a, finish);
    x64_bind(a, fault);
    x64_mov_ri32(a, RAX, 21);
    x64_bind(a, finish);
    host_return(a, 4, true);
}

// Puts next in the first word of a slice if it holds old, in one step for all processes. The result is what it held.
// Arguments: the slice's address and count, old, next.
fn host_word_cas(a: X64Asm&, wide: bool, fault: i64) {
    x64_mov_rm(a, wide, R8, RSP, 32);
    x64_mov_ri32(a, RDX, 4);
    host_range(a, R8, RDX, fault);
    x64_mov_rm(a, false, RAX, RSP, 16);
    x64_mov_rm(a, false, RDX, RSP, 8);
    a.code.append([0xf0,0x43,0x0f,0xb1,0x14,0x04]); // lock cmpxchg [r12+r8],edx
    host_return(a, 4, true);
}

fn host_wasi_args(a: X64Asm&, sizes: bool, wide: bool) {
    let fault = x64_new_label(a);
    let next = x64_new_label(a);
    let scan = x64_new_label(a);
    let done = x64_new_label(a);
    let finish = x64_new_label(a);
    let width: i32 = if wide { 8 } else { 4 };
    x64_mov_rm(a, wide, R8, RSP, 16);
    x64_mov_rm(a, wide, R9, RSP, 8);
    x64_mov_rm(a, true, R10, R15, 16);
    x64_mov_rm(a, true, R11, R15, 24);
    if sizes {
        x64_mov_ri32(a, RDX, width as u32);
        host_range(a, R8, RDX, fault);
        host_range(a, R9, RDX, fault);
        x64_add_rr(a, true, R8, R12);
        x64_mov_mr(a, wide, R8, 0, R10);
        x64_xor_rr(a, false, RDI, RDI);
    } else {
        x64_mov_rr(a, true, RDX, R10);
        x64_shift_imm(a, true, 4, RDX, if wide { 3 } else { 2 });
        host_range(a, R8, RDX, fault);
        x64_add_rr(a, true, R8, R12);
        x64_mov_rr(a, true, RDI, R9);
    }
    x64_bind(a, next);
    x64_test_rr(a, true, R10, R10);
    x64_jcc(a, CC_E, done);
    if !sizes {
        x64_mov_mr(a, wide, R8, 0, RDI);
        x64_add_ri(a, true, R8, width);
    }
    x64_mov_rm(a, true, RSI, R11, 0);
    x64_xor_rr(a, false, RCX, RCX);
    x64_bind(a, scan);
    x64_load_idx8_zx(a, RDX, RSI, RCX);
    if !sizes {
        if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, RDI, R15, a.mem0_len_slot); }
        else { x64_cmp_rr(a, true, RDI, R13); }
        x64_jcc(a, CC_AE, fault);
        x64_store_idx8(a, R12, RDI, RDX);
    }
    x64_add_ri(a, true, RDI, 1);
    x64_add_ri(a, true, RCX, 1);
    x64_test_rr(a, false, RDX, RDX);
    x64_jcc(a, CC_NE, scan);
    x64_add_ri(a, true, R11, 8);
    x64_sub_ri(a, true, R10, 1);
    x64_jmp(a, next);
    x64_bind(a, done);
    if sizes {
        x64_add_rr(a, true, R9, R12);
        x64_mov_mr(a, wide, R9, 0, RDI);
    }
    x64_xor_rr(a, false, RAX, RAX);
    x64_jmp(a, finish);
    x64_bind(a, fault);
    x64_mov_ri32(a, RAX, 21);
    x64_bind(a, finish);
    host_return(a, 2, true);
}

fn host_abort(a: X64Asm&, wide: bool, trap_lbl: i64, exit_lbl: i64) {
    x64_mov_ri32(a, RDI, 2);
    host_literal(a, "goose runtime error: ");
    x64_mov_rm(a, wide, RSI, RSP, 24);
    x64_mov_rm(a, wide, RDX, RSP, 16);
    host_range(a, RSI, RDX, trap_lbl);
    x64_add_rr(a, true, RSI, R12);
    host_write(a);
    host_literal(a, " (line ");
    x64_mov_rm(a, false, RAX, RSP, 8);
    host_decimal(a, false);
    host_literal(a, ")\n");
    x64_mov_ri32(a, RDI, 1);
    x64_jmp(a, exit_lbl);
}

// One page of private linear memory plus 128 bytes each for context and
// globals. The last 32 bytes hold the formatted result. The library uses
// only fixed arrays, so it needs no allocator or mutable process state.
let SUPPORT_FRAME: i32 = 65536 + 256;
let SUPPORT_SAVED: i32 = SUPPORT_FRAME + 32;

fn support_enter(a: X64Asm&, init: i64) {
    x64_push(a, R12); x64_push(a, R13); x64_push(a, R14); x64_push(a, R15);
    x64_reserve_stack(a,SUPPORT_FRAME,a.windows_abi);
    x64_mov_rr(a, true, R12, RSP);
    x64_mov_ri32(a, R13, 65536);
    x64_mov_rr(a, true, R15, RSP);
    x64_add_ri(a, true, R15, 65536);
    x64_mov_rr(a, true, R14, R15);
    x64_add_ri(a, true, R14, 128);
    x64_call(a, init);
}

fn support_leave(a: X64Asm&) {
    x64_mov_rr(a, true, RSI, R14);
    x64_add_ri(a, true, RSI, 96);
    x64_add_ri(a, true, RSP, SUPPORT_FRAME);
    x64_pop(a, R15); x64_pop(a, R14); x64_pop(a, R13); x64_pop(a, R12);
}
