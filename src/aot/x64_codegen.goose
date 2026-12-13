namespace waot;

import std;
import binary;
import types.error;
import types.types;
import decode.module;
import aot.elf;
import aot.x64_asm;
import aot.x64_loops;
import aot.x64_scalar;

// Standalone Linux x86-64 AOT compiler & cdylib ABI 8 emitter (pure Goose, zero external tools)
// Register conventions across compiled Wasm functions:
//   R12 = memory 0 base pointer
//   R13 = memory 0 byte length
//   R14 = globals base pointer (8 bytes per global)
//   R15 = runtime context pointer:
//         [R15 + 0]  = current memory pages
//         [R15 + 8]  = max memory pages (or 0xFFFFFFFFFFFFFFFF)
//         [R15 + 16] = argc
//         [R15 + 24] = argv pointer
//         [R15 + 32] = memory page_size_log2
//   RBP = frame pointer; locals at [RBP - 8*(i+1)]
//   RSP = Wasm operand stack (8-byte slots; top at [RSP])
//
// Internal calling convention:
//   Caller pushes args on RSP (arg 0 deepest, arg N-1 at [RSP]).
//   CALL pushes return address -> callee saves RBP, sets RBP = RSP + 8 (so ret addr at [RBP - 8],
//   last arg at [RBP + 0], arg 0 at [RBP + 8*(N-1)]).
//   Callee copies args into [RBP - 8*(i+1)], executes body, places results back in caller's
//   stack slots [RBP + 8*(N - 1 - r)], restores RBP, pops ret addr, and adjusts RSP so results
//   sit cleanly on top of the operand stack!

struct X64Block {
    opcode: u16 = 0,
    start_lbl: i64 = 0,
    else_lbl: i64 = -1,
    end_lbl: i64 = 0,
    arity: i64 = 0,
    is_loop: bool = false,
}

fn x64_emit_trap_stub(a: X64Asm&) -> i64 {
    let lbl = x64_new_label(a);
    x64_bind(a, lbl);
    let msg_off = x64_add_rodata(a, "wtime-aot: guest trap\n");
    // write(2, msg, 22)
    x64_mov_ri32(a, RAX, 1);   // SYS_write
    x64_mov_ri32(a, RDI, 2);   // stderr
    x64_mov_rodata_addr(a, RSI, msg_off);
    x64_mov_ri32(a, RDX, 22);
    x64_syscall(a);
    // exit_group(3)
    x64_mov_ri32(a, RAX, 231); // SYS_exit_group
    x64_mov_ri32(a, RDI, 3);
    x64_syscall(a);
    x64_ud2(a);
    return lbl;
}

// Helper: emit WASI fd_write(fd, iovs, iovs_len, nwritten) -> errno
// Args on stack at [RSP + 8] = nwritten, [RSP + 16] = iovs_len, [RSP + 24] = iovs, [RSP + 32] = fd
fn x64_emit_wasi_fd_write(a: X64Asm&, trap_lbl: i64) -> i64 {
    let lbl = x64_new_label(a);
    x64_bind(a, lbl);
    x64_push(a, RBP);
    x64_mov_rr(a, true, RBP, RSP);
    // [RBP + 16] = nwritten_ptr, [RBP + 24] = iovs_len, [RBP + 32] = iovs_ptr, [RBP + 40] = fd
    x64_push(a, RBX);
    x64_mov_rm(a, false, R8, RBP, 32);  // iovs_ptr (u32)
    x64_mov_rm(a, false, R9, RBP, 24);  // iovs_len (u32)
    x64_xor_rr(a, false, RBX, RBX);     // total written = 0

    let loop_lbl = x64_new_label(a);
    let done_lbl = x64_new_label(a);
    x64_bind(a, loop_lbl);
    x64_test_rr(a, false, R9, R9);
    x64_jcc(a, CC_E, done_lbl);
    // Load iov.buf = mem[R8], iov.len = mem[R8 + 4]
    x64_mov_rr(a, true, R10, R8);
    x64_add_ri(a, true, R10, 8);
    x64_cmp_rr(a, true, R10, R13);
    x64_jcc(a, CC_A, trap_lbl);
    x64_load_idx32(a, RSI, R12, R8);   // buf_off
    x64_mov_rr(a, true, R10, R8);
    x64_add_ri(a, true, R10, 4);
    x64_load_idx32(a, RDX, R12, R10);  // buf_len
    // Bounds check buf_off + buf_len <= R13
    x64_mov_rr(a, true, R10, RSI);
    x64_add_rr(a, true, R10, RDX);
    x64_cmp_rr(a, true, R10, R13);
    x64_jcc(a, CC_A, trap_lbl);
    // SYS_write(fd, R12 + buf_off, buf_len)
    x64_add_rr(a, true, RSI, R12);
    x64_mov_rm(a, false, RDI, RBP, 40); // fd
    x64_mov_ri32(a, RAX, 1);
    x64_push(a, R8);
    x64_push(a, R9);
    x64_syscall(a);
    x64_pop(a, R9);
    x64_pop(a, R8);
    x64_cmp_ri(a, true, RAX, 0);
    x64_jcc(a, CC_L, done_lbl);
    x64_add_rr(a, true, RBX, RAX);
    x64_add_ri(a, true, R8, 8);
    x64_sub_ri(a, false, R9, 1);
    x64_jmp(a, loop_lbl);

    x64_bind(a, done_lbl);
    // Store total written into mem[nwritten_ptr]
    x64_mov_rm(a, false, R8, RBP, 16);
    x64_mov_rr(a, true, R10, R8);
    x64_add_ri(a, true, R10, 4);
    x64_cmp_rr(a, true, R10, R13);
    x64_jcc(a, CC_A, trap_lbl);
    x64_store_idx32(a, R12, R8, RBX);
    x64_pop(a, RBX);
    x64_pop(a, RBP);
    // Replace 4 args with 1 result (errno = 0)
    x64_pop(a, R11); // ret addr
    x64_add_ri(a, true, RSP, 32);
    x64_xor_rr(a, false, RAX, RAX);
    x64_push(a, RAX);
    x64_push(a, R11);
    x64_ret(a);
    return lbl;
}

// Helper: emit WASI proc_exit(code)
fn x64_emit_wasi_proc_exit(a: X64Asm&) -> i64 {
    let lbl = x64_new_label(a);
    x64_bind(a, lbl);
    x64_mov_rm(a, false, RDI, RSP, 8);
    x64_mov_ri32(a, RAX, 231);
    x64_syscall(a);
    x64_ud2(a);
    return lbl;
}

// Helper: emit generic Goose stdout/stderr writer (ptr, len) -> ()
fn x64_emit_goose_write(a: X64Asm&, fd: u32, trap_lbl: i64) -> i64 {
    let lbl = x64_new_label(a);
    x64_bind(a, lbl);
    // [RSP+8] = len, [RSP+16] = ptr
    x64_mov_rm(a, true, RDX, RSP, 8);
    x64_mov_rm(a, true, RSI, RSP, 16);
    x64_mov_rr(a, true, R10, RSI);
    x64_add_rr(a, true, R10, RDX);
    x64_cmp_rr(a, true, R10, R13);
    x64_jcc(a, CC_A, trap_lbl);
    x64_add_rr(a, true, RSI, R12);
    x64_mov_ri32(a, RDI, fd);
    x64_mov_ri32(a, RAX, 1);
    x64_syscall(a);
    x64_pop(a, R11);
    x64_add_ri(a, true, RSP, 16);
    x64_push(a, R11);
    x64_ret(a);
    return lbl;
}

fn x64_emit_import_stub(
    a: X64Asm&,
    m: const wdec::Module&,
    imp: wdec::ImportRec,
    trap_lbl: i64,
    wasi_write_lbl: i64,
    wasi_exit_lbl: i64,
    goose_stdout_lbl: i64,
    goose_stderr_lbl: i64,
) -> i64 {
    let mname = wdec::mod_slice(m, imp.module_span);
    let iname = wdec::mod_slice(m, imp.name_span);
    if mname == "wasi_snapshot_preview1" {
        if iname == "fd_write" { return wasi_write_lbl; }
        if iname == "proc_exit" { return wasi_exit_lbl; }
    }
    if mname == "env" {
        if iname == "gs_os_write_stdout" { return goose_stdout_lbl; }
        if iname == "gs_os_write_stderr" { return goose_stderr_lbl; }
    }
    // Generic stub: pop params, push zero results
    let lbl = x64_new_label(a);
    x64_bind(a, lbl);
    let st = m.subtypes[imp.type_idx];
    x64_pop(a, R11);
    if st.len1 > 0 {
        x64_add_ri(a, true, RSP, (st.len1 * 8) as! i32);
    }
    if st.len2 > 0 {
        x64_xor_rr(a, false, RAX, RAX);
        for _ in 0..st.len2 { x64_push(a, RAX); }
    }
    x64_push(a, R11);
    x64_ret(a);
    let _ = trap_lbl;
    return lbl;
}

fn x64_emit_mem_bounds(a: X64Asm&, is64: bool, offset: u64, width: u64, trap_lbl: i64) {
    // Expects base address in RAX; computes effective address in RAX, traps if out of bounds
    if !is64 {
        x64_mov_rr(a, false, RAX, RAX); // zero-extend 32 -> 64
    }
    if offset > 0 {
        x64_mov_ri64(a, RDX, offset);
        x64_add_rr(a, true, RAX, RDX);
        x64_jcc(a, CC_B, trap_lbl); // overflow check
    }
    x64_mov_rr(a, true, RDX, RAX);
    x64_add_ri(a, true, RDX, width as! i32);
    x64_jcc(a, CC_B, trap_lbl);
    x64_cmp_rr(a, true, RDX, R13);
    x64_jcc(a, CC_A, trap_lbl);
}

fn x64_compile_func(
    a: X64Asm&,
    m: const wdec::Module&,
    body_idx: i64,
    func_lbls: const i64[:],
    trap_lbl: i64,
    guards: bool,
) -> wtype::Error {
    let tidx = m.functions[body_idx];
    let fn_ty = m.subtypes[tidx];
    let body = m.bodies[body_idx];
    let total_locs = fn_ty.len1 + body.locals_len;
    let frame_bytes = (total_locs * 8) as! i32;

    let mem0_is64 = m.memories.len > 0 && m.memories[0].index_type == wtype::IndexType.I64;

    let fn_lbl = func_lbls[(m.imported_funcs as i64) + body_idx];
    x64_bind(a, fn_lbl);
    if x64_try_scalar(a, m, body_idx) { return wtype::err_ok(); }

    // Prologue: save RBP, set RBP = RSP, allocate local slots
    x64_push(a, RBP);
    x64_mov_rr(a, true, RBP, RSP);
    if frame_bytes > 0 {
        x64_sub_ri(a, true, RSP, frame_bytes);
    }
    // Copy arguments from caller stack [RBP + 16 + 8*(len1 - 1 - i)] into [RBP - 8*(i+1)]
    for i in 0..fn_ty.len1 {
        let src_disp = (16 + (fn_ty.len1 - 1 - i) * 8) as! i32;
        let dst_disp = (0 - (i + 1) * 8) as! i32;
        x64_mov_rm(a, true, RAX, RBP, src_disp);
        x64_mov_mr(a, true, RBP, dst_disp, RAX);
    }
    // Zero-initialize declared locals
    if body.locals_len > 0 {
        x64_xor_rr(a, false, RAX, RAX);
        for i in fn_ty.len1..total_locs {
            let dst_disp = (0 - (i + 1) * 8) as! i32;
            x64_mov_mr(a, true, RBP, dst_disp, RAX);
        }
    }

    let epilogue_lbl = x64_new_label(a);
    var blocks: X64Block[>..<] = [];
    blocks.push(X64Block {
        opcode: 0x00,
        start_lbl: fn_lbl,
        else_lbl: -1,
        end_lbl: epilogue_lbl,
        arity: fn_ty.len2,
        is_loop: false,
    });

    var skip_until: i64 = 0;
    for ip in body.insns_start..body.insns_start + body.insns_len {
        if ip < skip_until { continue; }
        if m.insns[ip].opcode == 0x03 {
            skip_until = x64_try_counted_loop(a, m, ip, body.insns_start + body.insns_len);
            if skip_until > ip { continue; }
        }
        let ins = m.insns[ip];
        let op = ins.opcode;

        if op == 0x00 {
            x64_jmp(a, trap_lbl);
        } else if op == 0x01 {
            // nop
        } else if op == 0x02 || op == 0x03 {
            let sl = x64_new_label(a);
            let el = x64_new_label(a);
            x64_bind(a, sl);
            blocks.push(X64Block { opcode: op, start_lbl: sl, else_lbl: -1, end_lbl: el, arity: 0, is_loop: op == 0x03 });
        } else if op == 0x04 {
            let el = x64_new_label(a);
            let els = x64_new_label(a);
            x64_pop(a, RAX);
            x64_test_rr(a, false, RAX, RAX);
            x64_jcc(a, CC_E, els);
            blocks.push(X64Block { opcode: 0x04, start_lbl: -1, else_lbl: els, end_lbl: el, arity: 0, is_loop: false });
        } else if op == 0x05 {
            let bidx = blocks.len - 1;
            x64_jmp(a, blocks[bidx].end_lbl);
            x64_bind(a, blocks[bidx].else_lbl);
            blocks[bidx].else_lbl = -1;
        } else if op == 0x0B {
            let blk = blocks.pop();
            if blk.else_lbl >= 0 {
                x64_bind(a, blk.else_lbl);
            }
            if blocks.len > 0 {
                x64_bind(a, blk.end_lbl);
            }
        } else if op == 0x0C {
            let target = blocks[blocks.len - 1 - (ins.a as i64)];
            x64_jmp(a, if target.is_loop { target.start_lbl } else { target.end_lbl });
        } else if op == 0x0D {
            let target = blocks[blocks.len - 1 - (ins.a as i64)];
            x64_pop(a, RAX);
            x64_test_rr(a, false, RAX, RAX);
            x64_jcc(a, CC_NE, if target.is_loop { target.start_lbl } else { target.end_lbl });
        } else if op == 0x0E {
            x64_pop(a, RAX);
            for k in 0..ins.pool_len {
                let lbl_d = m.u32_pool[ins.pool_start + k];
                let target = blocks[blocks.len - 1 - (lbl_d as i64)];
                x64_cmp_ri(a, false, RAX, k as! i32);
                x64_jcc(a, CC_E, if target.is_loop { target.start_lbl } else { target.end_lbl });
            }
            let def_t = blocks[blocks.len - 1 - (ins.b as i64)];
            x64_jmp(a, if def_t.is_loop { def_t.start_lbl } else { def_t.end_lbl });
        } else if op == 0x0F {
            x64_jmp(a, epilogue_lbl);
        } else if op == 0x10 || op == 0x12 {
            x64_call(a, func_lbls[ins.a]);
            if op == 0x12 { x64_jmp(a, epilogue_lbl); }
        } else if op == 0x1A {
            x64_add_ri(a, true, RSP, 8);
        } else if op == 0x1B || op == 0x1C {
            x64_pop(a, RAX); // cond
            x64_pop(a, RCX); // v2
            x64_pop(a, RDX); // v1
            let l_keep = x64_new_label(a);
            x64_test_rr(a, false, RAX, RAX);
            x64_jcc(a, CC_NE, l_keep);
            x64_mov_rr(a, true, RDX, RCX);
            x64_bind(a, l_keep);
            x64_push(a, RDX);
        } else if op == 0x20 {
            let disp = (0 - ((ins.a as i64) + 1) * 8) as! i32;
            x64_mov_rm(a, true, RAX, RBP, disp);
            x64_push(a, RAX);
        } else if op == 0x21 {
            let disp = (0 - ((ins.a as i64) + 1) * 8) as! i32;
            x64_pop(a, RAX);
            x64_mov_mr(a, true, RBP, disp, RAX);
        } else if op == 0x22 {
            let disp = (0 - ((ins.a as i64) + 1) * 8) as! i32;
            x64_mov_rm(a, true, RAX, RSP, 0);
            x64_mov_mr(a, true, RBP, disp, RAX);
        } else if op == 0x23 {
            let disp = ((ins.a as i64) * 8) as! i32;
            x64_mov_rm(a, true, RAX, R14, disp);
            x64_push(a, RAX);
        } else if op == 0x24 {
            let disp = ((ins.a as i64) * 8) as! i32;
            x64_pop(a, RAX);
            x64_mov_mr(a, true, R14, disp, RAX);
        } else if op >= 0x28 && op <= 0x35 {
            x64_pop(a, RAX);
            var w: u64 = 4;
            if op == 0x29 || op == 0x2B { w = 8; }
            else if op == 0x2C || op == 0x2D || op == 0x30 || op == 0x31 { w = 1; }
            else if op == 0x2E || op == 0x2F || op == 0x32 || op == 0x33 { w = 2; }
            x64_emit_mem_bounds(a, mem0_is64, ins.u64_val, w, trap_lbl);
            if op == 0x28 || op == 0x2A || op == 0x35 { x64_load_idx32(a, RAX, R12, RAX); }
            else if op == 0x29 || op == 0x2B { x64_load_idx64(a, RAX, R12, RAX); }
            else if op == 0x2C { x64_load_idx8_sx(a, false, RAX, R12, RAX); }
            else if op == 0x2D || op == 0x31 { x64_load_idx8_zx(a, RAX, R12, RAX); }
            else if op == 0x2E { x64_load_idx16_sx(a, false, RAX, R12, RAX); }
            else if op == 0x2F || op == 0x33 { x64_load_idx16_zx(a, RAX, R12, RAX); }
            else if op == 0x30 { x64_load_idx8_sx(a, true, RAX, R12, RAX); }
            else if op == 0x32 { x64_load_idx16_sx(a, true, RAX, R12, RAX); }
            else { x64_load_idx32_sx64(a, RAX, R12, RAX); }
            x64_push(a, RAX);
        } else if op >= 0x36 && op <= 0x3E {
            x64_pop(a, RCX); // val
            x64_pop(a, RAX); // addr
            var w: u64 = 4;
            if op == 0x37 || op == 0x39 { w = 8; }
            else if op == 0x3A || op == 0x3C { w = 1; }
            else if op == 0x3B || op == 0x3D { w = 2; }
            x64_emit_mem_bounds(a, mem0_is64, ins.u64_val, w, trap_lbl);
            if op == 0x36 || op == 0x38 || op == 0x3E { x64_store_idx32(a, R12, RAX, RCX); }
            else if op == 0x37 || op == 0x39 { x64_store_idx64(a, R12, RAX, RCX); }
            else if op == 0x3A || op == 0x3C { x64_store_idx8(a, R12, RAX, RCX); }
            else { x64_store_idx16(a, R12, RAX, RCX); }
        } else if op == 0x3F {
            x64_mov_rm(a, true, RAX, R15, 0);
            x64_push(a, RAX);
        } else if op == 0x40 {
            // memory.grow: simple check against max pages + update [R15+0] & R13
            x64_pop(a, RCX); // delta
            if !mem0_is64 { x64_mov_rr(a, false, RCX, RCX); }
            x64_mov_rm(a, true, RAX, R15, 0); // old pages
            x64_mov_rr(a, true, RDX, RAX);
            x64_add_rr(a, true, RDX, RCX); // new pages
            let l_fail = x64_new_label(a);
            let l_ok = x64_new_label(a);
            x64_jcc(a, CC_B, l_fail);
            x64_mov_rm(a, true, R8, R15, 8); // max pages
            x64_cmp_rr(a, true, RDX, R8);
            x64_jcc(a, CC_A, l_fail);
            if guards {
                // Commit only the new pages. Leave the old size intact on failure.
                x64_mov_rr(a, true, R8, RDX);
                x64_mov_rr(a, true, R9, RAX);
                x64_mov_rr(a, true, RDI, R12);
                x64_add_rr(a, true, RDI, R13);
                x64_mov_rr(a, true, RSI, RCX);
                x64_shift_imm(a, true, 4, RSI, 16);
                x64_mprotect_rw(a, l_fail);
                x64_mov_rr(a, true, RDX, R8);
                x64_mov_rr(a, true, RAX, R9);
            }
            x64_mov_mr(a, true, R15, 0, RDX);
            x64_shift_imm(a, true, 4, RDX, 16);
            x64_mov_rr(a, true, R13, RDX);
            x64_push(a, RAX);
            x64_jmp(a, l_ok);
            x64_bind(a, l_fail);
            x64_mov_ri64(a, RAX, 0xFFFFFFFFFFFFFFFF);
            x64_push(a, RAX);
            x64_bind(a, l_ok);
        } else if op == 0x41 || op == 0x43 {
            x64_mov_ri32(a, RAX, ins.a);
            x64_push(a, RAX);
        } else if op == 0x42 || op == 0x44 {
            x64_mov_ri64(a, RAX, ins.u64_val);
            x64_push(a, RAX);
        } else if op == 0x45 || op == 0x50 {
            let w64 = op == 0x50;
            x64_pop(a, RAX);
            x64_test_rr(a, w64, RAX, RAX);
            x64_setcc(a, CC_E, RAX);
            x64_movzx_r8(a, RAX, RAX);
            x64_push(a, RAX);
        } else if (op >= 0x46 && op <= 0x4F) || (op >= 0x51 && op <= 0x5A) {
            let w64 = op >= 0x51;
            let k = if w64 { op - 0x51 } else { op - 0x46 };
            x64_pop(a, RCX);
            x64_pop(a, RAX);
            x64_cmp_rr(a, w64, RAX, RCX);
            var cc: u8 = CC_E;
            if k == 0 { cc = CC_E; } else if k == 1 { cc = CC_NE; }
            else if k == 2 { cc = CC_L; } else if k == 3 { cc = CC_B; }
            else if k == 4 { cc = CC_G; } else if k == 5 { cc = CC_A; }
            else if k == 6 { cc = CC_LE; } else if k == 7 { cc = CC_BE; }
            else if k == 8 { cc = CC_GE; } else { cc = CC_AE; }
            x64_setcc(a, cc, RAX);
            x64_movzx_r8(a, RAX, RAX);
            x64_push(a, RAX);
        } else if (op >= 0x5B && op <= 0x60) || (op >= 0x61 && op <= 0x66) {
            let is64 = op >= 0x61;
            let k = if is64 { op - 0x61 } else { op - 0x5B };
            x64_pop(a, RCX);
            x64_pop(a, RAX);
            x64_movq_xmm_gpr(a, 0, RAX);
            x64_movq_xmm_gpr(a, 1, RCX);
            if is64 { x64_ucomisd(a, 0, 1); } else { x64_ucomiss(a, 0, 1); }
            if k == 0 { // eq: E && NP
                x64_setcc(a, CC_E, RAX);
                x64_setcc(a, CC_NP, RCX);
                x64_and_rr(a, false, RAX, RCX);
            } else if k == 1 { // ne: NE || P
                x64_setcc(a, CC_NE, RAX);
                x64_setcc(a, CC_P, RCX);
                x64_or_rr(a, false, RAX, RCX);
            } else if k == 2 { // lt: swap and A
                if is64 { x64_ucomisd(a, 1, 0); } else { x64_ucomiss(a, 1, 0); }
                x64_setcc(a, CC_A, RAX);
            } else if k == 3 { // gt: A
                x64_setcc(a, CC_A, RAX);
            } else if k == 4 { // le: swap and AE
                if is64 { x64_ucomisd(a, 1, 0); } else { x64_ucomiss(a, 1, 0); }
                x64_setcc(a, CC_AE, RAX);
            } else { // ge: AE
                x64_setcc(a, CC_AE, RAX);
            }
            x64_movzx_r8(a, RAX, RAX);
            x64_push(a, RAX);
        } else if op == 0x67 || op == 0x79 {
            // clz
            let w64 = op == 0x79;
            let l_z = x64_new_label(a);
            let l_d = x64_new_label(a);
            x64_pop(a, RAX);
            x64_test_rr(a, w64, RAX, RAX);
            x64_jcc(a, CC_E, l_z);
            x64_bsr(a, w64, RAX, RAX);
            x64_mov_ri32(a, RCX, if w64 { 63 } else { 31 });
            x64_sub_rr(a, w64, RCX, RAX);
            x64_mov_rr(a, w64, RAX, RCX);
            x64_jmp(a, l_d);
            x64_bind(a, l_z);
            x64_mov_ri32(a, RAX, if w64 { 64 } else { 32 });
            x64_bind(a, l_d);
            x64_push(a, RAX);
        } else if op == 0x68 || op == 0x7A {
            // ctz
            let w64 = op == 0x7A;
            let l_z = x64_new_label(a);
            let l_d = x64_new_label(a);
            x64_pop(a, RAX);
            x64_test_rr(a, w64, RAX, RAX);
            x64_jcc(a, CC_E, l_z);
            x64_bsf(a, w64, RAX, RAX);
            x64_jmp(a, l_d);
            x64_bind(a, l_z);
            x64_mov_ri32(a, RAX, if w64 { 64 } else { 32 });
            x64_bind(a, l_d);
            x64_push(a, RAX);
        } else if op == 0x69 || op == 0x7B {
            // popcnt loop (works on every x86-64 CPU without SSE4.2!)
            let w64 = op == 0x7B;
            x64_pop(a, RAX);
            if !w64 { x64_mov_rr(a, false, RAX, RAX); }
            x64_xor_rr(a, false, RCX, RCX);
            let l_lp = x64_new_label(a);
            let l_dn = x64_new_label(a);
            x64_bind(a, l_lp);
            x64_test_rr(a, true, RAX, RAX);
            x64_jcc(a, CC_E, l_dn);
            x64_mov_rr(a, true, RDX, RAX);
            x64_sub_ri(a, true, RDX, 1);
            x64_and_rr(a, true, RAX, RDX);
            x64_add_ri(a, false, RCX, 1);
            x64_jmp(a, l_lp);
            x64_bind(a, l_dn);
            x64_push(a, RCX);
        } else if (op >= 0x6A && op <= 0x78) || (op >= 0x7C && op <= 0x8A) {
            let w64 = op >= 0x7C;
            let k = if w64 { op - 0x7C } else { op - 0x6A };
            x64_pop(a, RCX);
            x64_pop(a, RAX);
            if k == 0 { x64_add_rr(a, w64, RAX, RCX); }
            else if k == 1 { x64_sub_rr(a, w64, RAX, RCX); }
            else if k == 2 { x64_imul_rr(a, w64, RAX, RCX); }
            else if k == 3 || k == 5 {
                // div_s / rem_s with div-by-zero & MIN/-1 checks
                x64_test_rr(a, w64, RCX, RCX);
                x64_jcc(a, CC_E, trap_lbl);
                let l_go = x64_new_label(a);
                let l_done = x64_new_label(a);
                x64_cmp_ri(a, w64, RCX, -1);
                x64_jcc(a, CC_NE, l_go);
                if w64 { x64_mov_ri64(a, RDX, 0x8000000000000000); }
                else { x64_mov_ri32(a, RDX, 0x80000000); }
                x64_cmp_rr(a, w64, RAX, RDX);
                x64_jcc(a, CC_NE, l_go);
                if k == 3 { x64_jmp(a, trap_lbl); }
                else { x64_xor_rr(a, false, RAX, RAX); x64_jmp(a, l_done); }
                x64_bind(a, l_go);
                if w64 { x64_cqo(a); } else { x64_cdq(a); }
                x64_idiv(a, w64, RCX);
                if k == 5 { x64_mov_rr(a, w64, RAX, RDX); }
                x64_bind(a, l_done);
            } else if k == 4 || k == 6 {
                // div_u / rem_u
                x64_test_rr(a, w64, RCX, RCX);
                x64_jcc(a, CC_E, trap_lbl);
                x64_xor_rr(a, false, RDX, RDX);
                x64_div(a, w64, RCX);
                if k == 6 { x64_mov_rr(a, w64, RAX, RDX); }
            } else if k == 7 { x64_and_rr(a, w64, RAX, RCX); }
            else if k == 8 { x64_or_rr(a, w64, RAX, RCX); }
            else if k == 9 { x64_xor_rr(a, w64, RAX, RCX); }
            else if k == 10 { x64_shift_cl(a, w64, 4, RAX); }
            else if k == 11 { x64_shift_cl(a, w64, 7, RAX); }
            else if k == 12 { x64_shift_cl(a, w64, 5, RAX); }
            else if k == 13 { x64_shift_cl(a, w64, 0, RAX); }
            else { x64_shift_cl(a, w64, 1, RAX); }
            x64_push(a, RAX);
        } else if op == 0x8B || op == 0x8C || op == 0x99 || op == 0x9A {
            // float abs / neg
            x64_pop(a, RAX);
            if op == 0x8B { x64_mov_ri32(a, RCX, 0x7FFFFFFF); x64_and_rr(a, false, RAX, RCX); }
            else if op == 0x8C { x64_mov_ri32(a, RCX, 0x80000000); x64_xor_rr(a, false, RAX, RCX); }
            else if op == 0x99 { x64_mov_ri64(a, RCX, 0x7FFFFFFFFFFFFFFF); x64_and_rr(a, true, RAX, RCX); }
            else { x64_mov_ri64(a, RCX, 0x8000000000000000); x64_xor_rr(a, true, RAX, RCX); }
            x64_push(a, RAX);
        } else if op == 0x91 || op == 0x9F {
            // f32/f64 sqrt
            x64_pop(a, RAX);
            x64_movq_xmm_gpr(a, 0, RAX);
            x64_sse_op(a, if op == 0x9F { 0xF2 } else { 0xF3 }, 0x51, 0, 0);
            x64_movq_gpr_xmm(a, RAX, 0);
            x64_push(a, RAX);
        } else if (op >= 0x92 && op <= 0x98) || (op >= 0xA0 && op <= 0xA6) {
            let is64 = op >= 0xA0;
            let k = if is64 { op - 0xA0 } else { op - 0x92 };
            x64_pop(a, RCX);
            x64_pop(a, RAX);
            if k == 6 {
                // copysign
                if is64 {
                    x64_mov_ri64(a, RDX, 0x7FFFFFFFFFFFFFFF); x64_and_rr(a, true, RAX, RDX);
                    x64_mov_ri64(a, RDX, 0x8000000000000000); x64_and_rr(a, true, RCX, RDX);
                    x64_or_rr(a, true, RAX, RCX);
                } else {
                    x64_mov_ri32(a, RDX, 0x7FFFFFFF); x64_and_rr(a, false, RAX, RDX);
                    x64_mov_ri32(a, RDX, 0x80000000); x64_and_rr(a, false, RCX, RDX);
                    x64_or_rr(a, false, RAX, RCX);
                }
            } else {
                let pfx: u8 = if is64 { 0xF2 } else { 0xF3 };
                x64_movq_xmm_gpr(a, 0, RAX);
                x64_movq_xmm_gpr(a, 1, RCX);
                var sse_op: u8 = 0x58; // add
                if k == 1 { sse_op = 0x5C; }
                else if k == 2 { sse_op = 0x59; }
                else if k == 3 { sse_op = 0x5E; }
                else if k == 4 { sse_op = 0x5D; }
                else if k == 5 { sse_op = 0x5F; }
                x64_sse_op(a, pfx, sse_op, 0, 1);
                x64_movq_gpr_xmm(a, RAX, 0);
            }
            x64_push(a, RAX);
        } else if op >= 0xA7 && op <= 0xC4 {
            x64_pop(a, RAX);
            if op == 0xA7 || op == 0xAD { x64_mov_rr(a, false, RAX, RAX); }
            else if op == 0xAC { x64_movsx_r32(a, RAX, RAX); }
            else if op == 0xA8 || op == 0xAA || op == 0xAE || op == 0xB0 {
                let is_f64 = op == 0xAA || op == 0xB0;
                let w64 = op == 0xAE || op == 0xB0;
                x64_movq_xmm_gpr(a, 0, RAX);
                x64_cvttfp2si(a, w64, is_f64, RAX, 0);
            } else if op == 0xB2 || op == 0xB4 || op == 0xB7 || op == 0xB9 {
                let is_f64 = op == 0xB7 || op == 0xB9;
                let w64 = op == 0xB4 || op == 0xB9;
                x64_cvtsi2fp(a, w64, is_f64, 0, RAX);
                x64_movq_gpr_xmm(a, RAX, 0);
            } else if op == 0xB3 || op == 0xB8 {
                let is_f64 = op == 0xB8;
                x64_mov_rr(a, false, RAX, RAX); // zero-extend u32 -> i64
                x64_cvtsi2fp(a, true, is_f64, 0, RAX);
                x64_movq_gpr_xmm(a, RAX, 0);
            } else if op == 0xB6 {
                x64_movq_xmm_gpr(a, 0, RAX);
                x64_sse_op(a, 0xF2, 0x5A, 0, 0); // cvtsd2ss
                x64_movq_gpr_xmm(a, RAX, 0);
            } else if op == 0xBB {
                x64_movq_xmm_gpr(a, 0, RAX);
                x64_sse_op(a, 0xF3, 0x5A, 0, 0); // cvtss2sd
                x64_movq_gpr_xmm(a, RAX, 0);
            } else if op == 0xC0 { x64_movsx_r8(a, false, RAX, RAX); }
            else if op == 0xC1 { x64_movsx_r16(a, false, RAX, RAX); }
            else if op == 0xC2 { x64_movsx_r8(a, true, RAX, RAX); }
            else if op == 0xC3 { x64_movsx_r16(a, true, RAX, RAX); }
            else if op == 0xC4 { x64_movsx_r32(a, RAX, RAX); }
            // Reinterpretations (0xBC..0xBF) are no-ops on 64-bit slots!
            x64_push(a, RAX);
        } else if op == 0xFC0A || op == 0xFC0B {
            // memory.copy / memory.fill
            if op == 0xFC0B {
                x64_pop(a, RCX); // n
                x64_pop(a, RDX); // val
                x64_pop(a, RAX); // dst
                if !mem0_is64 { x64_mov_rr(a, false, RCX, RCX); x64_mov_rr(a, false, RAX, RAX); }
                x64_mov_rr(a, true, R8, RAX);
                x64_add_rr(a, true, R8, RCX);
                x64_jcc(a, CC_B, trap_lbl);
                x64_cmp_rr(a, true, R8, R13);
                x64_jcc(a, CC_A, trap_lbl);
                let l_lp = x64_new_label(a);
                let l_dn = x64_new_label(a);
                x64_bind(a, l_lp);
                x64_test_rr(a, true, RCX, RCX);
                x64_jcc(a, CC_E, l_dn);
                x64_store_idx8(a, R12, RAX, RDX);
                x64_add_ri(a, true, RAX, 1);
                x64_sub_ri(a, true, RCX, 1);
                x64_jmp(a, l_lp);
                x64_bind(a, l_dn);
            } else {
                x64_pop(a, RCX); // n
                x64_pop(a, RSI); // src
                x64_pop(a, RDI); // dst
                if !mem0_is64 { x64_mov_rr(a, false, RCX, RCX); x64_mov_rr(a, false, RSI, RSI); x64_mov_rr(a, false, RDI, RDI); }
                x64_mov_rr(a, true, R8, RSI); x64_add_rr(a, true, R8, RCX); x64_jcc(a, CC_B, trap_lbl); x64_cmp_rr(a, true, R8, R13); x64_jcc(a, CC_A, trap_lbl);
                x64_mov_rr(a, true, R8, RDI); x64_add_rr(a, true, R8, RCX); x64_jcc(a, CC_B, trap_lbl); x64_cmp_rr(a, true, R8, R13); x64_jcc(a, CC_A, trap_lbl);
                let l_lp = x64_new_label(a);
                let l_dn = x64_new_label(a);
                x64_bind(a, l_lp);
                x64_test_rr(a, true, RCX, RCX);
                x64_jcc(a, CC_E, l_dn);
                x64_load_idx8_zx(a, RAX, R12, RSI);
                x64_store_idx8(a, R12, RDI, RAX);
                x64_add_ri(a, true, RSI, 1);
                x64_add_ri(a, true, RDI, 1);
                x64_sub_ri(a, true, RCX, 1);
                x64_jmp(a, l_lp);
                x64_bind(a, l_dn);
            }
        }
    }

    // Epilogue: collect fn_ty.len2 results from top of stack into R8.. (up to 4) or temp stack,
    // unwind frame, pop caller's args, push results, return!
    x64_bind(a, epilogue_lbl);
    // Pop results into R8, R9, R10, R11 (or RAX for 1 result)
    if fn_ty.len2 == 1 {
        x64_pop(a, RAX);
    } else if fn_ty.len2 >= 2 {
        // Save up to 2 results in R8, R9 (top in R9, first in R8)
        x64_pop(a, R9);
        x64_pop(a, R8);
    }
    x64_mov_rr(a, true, RSP, RBP);
    x64_pop(a, RBP);
    x64_pop(a, R11); // return address
    if fn_ty.len1 > 0 {
        x64_add_ri(a, true, RSP, (fn_ty.len1 * 8) as! i32);
    }
    if fn_ty.len2 == 1 {
        x64_push(a, RAX);
    } else if fn_ty.len2 >= 2 {
        x64_push(a, R8);
        x64_push(a, R9);
    }
    x64_push(a, R11);
    x64_ret(a);
    return wtype::err_ok();
}

fn eval_simple_const_u64(m: const wdec::Module&, expr: wdec::ExprSpan) -> u64 {
    for i in expr.start..expr.start + expr.len {
        let ins = m.insns[i];
        if ins.opcode == 0x41 { return ins.a; }
        if ins.opcode == 0x42 { return ins.u64_val; }
        if ins.opcode == 0x43 { return ins.a; }
        if ins.opcode == 0x44 { return ins.u64_val; }
    }
    return 0;
}

fn x64_mprotect_rw(a: X64Asm&, failure: i64) {
    x64_mov_ri32(a, RAX, 10); // SYS_mprotect(RDI, RSI, PROT_READ | PROT_WRITE)
    x64_mov_ri32(a, RDX, 3);
    x64_syscall(a);
    x64_test_rr(a, true, RAX, RAX);
    x64_jcc(a, CC_NE, failure);
}

fn x64_init_memory(a: X64Asm&, m: const wdec::Module&, guards: bool, trap_lbl: i64) {
    var init_pages: u64 = 0;
    var max_pages: u64 = 1024;
    if m.memories.len > 0 {
        init_pages = m.memories[0].limits.min;
        if m.memories[0].limits.has_max && m.memories[0].limits.max < max_pages {
            max_pages = m.memories[0].limits.max;
        }
        if init_pages > max_pages { max_pages = init_pages; }
    }
    let reserve_bytes: u64 = (if max_pages > 0 { max_pages } else { 1 }) * 65536;
    x64_mov_ri64(a, RAX, init_pages); x64_mov_mr(a, true, R15, 0, RAX);
    x64_mov_ri64(a, RAX, max_pages); x64_mov_mr(a, true, R15, 8, RAX);
    // With guards, reserve PROT_NONE on both sides and past the current
    // end. Keep the explicit Wasm bounds checks for precise guest traps.
    x64_mov_ri32(a, RAX, 9);
    x64_xor_rr(a, false, RDI, RDI);
    x64_mov_ri64(a, RSI, if guards { reserve_bytes + 131072 } else { reserve_bytes });
    x64_mov_ri32(a, RDX, if guards { 0 } else { 3 });
    x64_mov_ri32(a, R10, 0x22);
    x64_mov_ri64(a, R8, 0xFFFFFFFFFFFFFFFF);
    x64_xor_rr(a, false, R9, R9);
    x64_syscall(a);
    x64_cmp_ri(a, true, RAX, -4095);
    x64_jcc(a, CC_AE, trap_lbl);
    x64_mov_rr(a, true, R12, RAX);
    x64_mov_ri64(a, R13, init_pages * 65536);
    if guards {
        x64_add_ri(a, true, R12, 65536);
        if init_pages > 0 {
            x64_mov_rr(a, true, RDI, R12);
            x64_mov_rr(a, true, RSI, R13);
            x64_mprotect_rw(a, trap_lbl);
        }
    }
}

fn compile_x64_elf(m: const wdec::Module&, cdylib: bool, guards: bool, out: u8[>..]&) -> wtype::Error {
    var a = X64Asm {};

    // Allocate labels for all functions (imports + defined)
    let total_funcs: i64 = wdec::mod_total_funcs(m);
    var func_lbls: i64[>..] = [];
    for _ in 0..total_funcs {
        func_lbls.push(x64_new_label(a));
    }

    let entry_lbl = x64_new_label(a);
    let trap_lbl = x64_emit_trap_stub(a);
    let wasi_write_lbl = x64_emit_wasi_fd_write(a, trap_lbl);
    let wasi_exit_lbl = x64_emit_wasi_proc_exit(a);
    let goose_stdout_lbl = x64_emit_goose_write(a, 1, trap_lbl);
    let goose_stderr_lbl = x64_emit_goose_write(a, 2, trap_lbl);

    // Bind import stubs
    var imp_f_idx: i64 = 0;
    for imp in m.imports {
        if imp.kind == wdec::ImportKindTag.Func || imp.kind == wdec::ImportKindTag.ExactFunc {
            let stub_lbl = x64_emit_import_stub(a, m, imp, trap_lbl, wasi_write_lbl, wasi_exit_lbl, goose_stdout_lbl, goose_stderr_lbl);
            x64_bind(a, func_lbls[imp_f_idx]);
            x64_jmp(a, stub_lbl);
            imp_f_idx += 1;
        }
    }

    // Compile all defined functions
    for bi in m.bodies.len {
        let e = x64_compile_func(a, m, bi, func_lbls, trap_lbl, guards);
        if !wtype::err_is_ok(e) { return e; }
    }

    if cdylib {
        // Emit PIC lazy-init helper: loads persistent R15/R14/R12/R13 from RW .bss segment,
        // mmap'ing linear memory 0, initializing globals & active data segments once on first call.
        let init_lbl = x64_new_label(a);
        let init_ready_lbl = x64_new_label(a);
        x64_bind(a, init_lbl);
        x64_lea_rip(a, R15, 3, 0); // persistent 16 KiB RW state
        x64_mov_rr(a, true, R14, R15);
        x64_add_ri(a, true, R14, 128); // globals base
        x64_mov_rm(a, true, RAX, R15, 48); // initialized flag
        x64_test_rr(a, true, RAX, RAX);
        x64_jcc(a, CC_NE, init_ready_lbl);

        // Save SysV argument registers while initializing
        x64_push(a, RDI); x64_push(a, RSI); x64_push(a, RDX); x64_push(a, RCX);
        x64_init_memory(a, m, guards, trap_lbl);
        x64_mov_mr(a, true, R15, 32, R12);
        x64_mov_mr(a, true, R15, 40, R13);

        for gi in m.globals.len {
            let gv = eval_simple_const_u64(m, m.globals[gi].init);
            x64_mov_ri64(a, RAX, gv);
            x64_mov_mr(a, true, R14, ((m.imported_globals as i64 + gi) * 8) as! i32, RAX);
        }
        for d in m.data {
            if d.mode == wdec::SegmentModeKind.Active && d.mem_idx == 0 {
                let bytes = wdec::mod_slice(m, d.bytes);
                if bytes.len > 0 {
                    let ro_off = x64_add_rodata(a, bytes);
                    let dst_off = eval_simple_const_u64(m, d.offset_expr);
                    x64_lea_rip(a, RSI, 2, ro_off);
                    x64_mov_ri64(a, RDI, dst_off);
                    x64_mov_ri64(a, RCX, bytes.len as u64);
                    x64_xor_rr(a, false, R8, R8);
                    let l_cp = x64_new_label(a);
                    let l_dn = x64_new_label(a);
                    x64_bind(a, l_cp);
                    x64_cmp_rr(a, true, R8, RCX);
                    x64_jcc(a, CC_AE, l_dn);
                    x64_load_idx8_zx(a, RAX, RSI, R8);
                    x64_store_idx8(a, R12, RDI, RAX);
                    x64_add_ri(a, true, R8, 1);
                    x64_add_ri(a, true, RDI, 1);
                    x64_jmp(a, l_cp);
                    x64_bind(a, l_dn);
                }
            }
        }
        x64_mov_ri32(a, RAX, 1);
        x64_mov_mr(a, true, R15, 48, RAX);
        if m.has_start {
            x64_call(a, func_lbls[m.start_func]);
            x64_mov_mr(a, true, R15, 40, R13);
        }
        x64_pop(a, RCX); x64_pop(a, RDX); x64_pop(a, RSI); x64_pop(a, RDI);
        x64_ret(a);

        x64_bind(a, init_ready_lbl);
        x64_mov_rm(a, true, R12, R15, 32);
        x64_mov_rm(a, true, R13, R15, 40);
        x64_ret(a);

        // Emit wtime-aot cdylib ABI 8 exports:
        //   wtime_aot_abi_version() -> 8
        //   plus C-ABI wrapper for each exported function (SysV ABI: args in RDI, RSI, RDX, RCX -> RAX)!
        var sym_names: u8[>..] = [];
        var syms: ElfSym[>..] = [];

        let abi_off = a.code.len as u64;
        x64_mov_ri32(a, RAX, 8);
        x64_ret(a);
        let ns0 = sym_names.len;
        sym_names.append("wtime_aot_abi_version");
        syms.push(ElfSym { name_start: ns0, name_len: 21, code_off: abi_off, size: (a.code.len as u64) - abi_off });

        for ex in m.exports {
            if ex.kind == wtype::ExternalKind.Func {
                let fn_off = a.code.len as u64;
                let tidx, _ = wdec::mod_func_type_idx(m, ex.index);
                let ft = m.subtypes[tidx];
                // Save callee-saved regs R12..R15
                x64_push(a, R12); x64_push(a, R13); x64_push(a, R14); x64_push(a, R15);
                x64_call(a, init_lbl);
                // Push up to 4 SysV args onto Wasm stack
                if ft.len1 >= 1 { x64_push(a, RDI); }
                if ft.len1 >= 2 { x64_push(a, RSI); }
                if ft.len1 >= 3 { x64_push(a, RDX); }
                if ft.len1 >= 4 { x64_push(a, RCX); }
                x64_call(a, func_lbls[ex.index]);
                x64_mov_mr(a, true, R15, 40, R13);
                if ft.len2 >= 1 { x64_pop(a, RAX); }
                else { x64_xor_rr(a, false, RAX, RAX); }
                x64_pop(a, R15); x64_pop(a, R14); x64_pop(a, R13); x64_pop(a, R12);
                x64_ret(a);
                let nm = wdec::mod_slice(m, ex.name);
                let nstart = sym_names.len;
                sym_names.append(nm);
                syms.push(ElfSym { name_start: nstart, name_len: nm.len, code_off: fn_off, size: (a.code.len as u64) - fn_off });
            }
        }

        let c_code_vaddr, c_ro_vaddr, c_bss_vaddr = cdylib_layout(a.code.len as u64, a.rodata.len as u64, sym_names.len, syms.len);
        x64_patch_fixups_pic(a, c_code_vaddr, c_ro_vaddr, c_bss_vaddr);
        emit_cdylib_elf64(EM_X86_64, a.code, a.rodata, sym_names, syms, out);
        return wtype::err_ok();
    }

    // Standalone Linux x86-64 _start
    x64_bind(a, entry_lbl);
    // Reserve runtime context + globals on stack (4 KiB)
    x64_mov_rm(a, true, R8, RSP, 0);     // argc
    x64_mov_rr(a, true, R9, RSP);
    x64_add_ri(a, true, R9, 8);          // argv
    x64_sub_ri(a, true, RSP, 4096);
    x64_mov_rr(a, true, R15, RSP);       // ctx at R15
    x64_mov_rr(a, true, R14, RSP);
    x64_add_ri(a, true, R14, 128);       // globals at R14
    x64_mov_mr(a, true, R15, 16, R8);
    x64_mov_mr(a, true, R15, 24, R9);

    x64_init_memory(a, m, guards, trap_lbl);

    // Initialize globals
    for gi in m.globals.len {
        let gv = eval_simple_const_u64(m, m.globals[gi].init);
        x64_mov_ri64(a, RAX, gv);
        x64_mov_mr(a, true, R14, ((m.imported_globals as i64 + gi) * 8) as! i32, RAX);
    }

    // Copy active data segments into linear memory 0
    for d in m.data {
        if d.mode == wdec::SegmentModeKind.Active && d.mem_idx == 0 {
            let bytes = wdec::mod_slice(m, d.bytes);
            if bytes.len > 0 {
                let ro_off = x64_add_rodata(a, bytes);
                let dst_off = eval_simple_const_u64(m, d.offset_expr);
                x64_mov_rodata_addr(a, RSI, ro_off);
                x64_mov_ri64(a, RDI, dst_off);
                x64_mov_ri64(a, RCX, bytes.len as u64);
                x64_xor_rr(a, false, R8, R8);
                let l_cp = x64_new_label(a);
                let l_dn = x64_new_label(a);
                x64_bind(a, l_cp);
                x64_cmp_rr(a, true, R8, RCX);
                x64_jcc(a, CC_AE, l_dn);
                x64_load_idx8_zx(a, RAX, RSI, R8);
                x64_store_idx8(a, R12, RDI, RAX);
                x64_add_ri(a, true, R8, 1);
                x64_add_ri(a, true, RDI, 1);
                x64_jmp(a, l_cp);
                x64_bind(a, l_dn);
            }
        }
    }

    // Find entry function: `start` section, or `_start` export, or `main` export, or first 0-arg export
    if m.has_start {
        x64_call(a, func_lbls[m.start_func]);
    }
    var run_fn: i64 = -1;
    var run_returns_i32 = false;
    for ex in m.exports {
        if ex.kind == wtype::ExternalKind.Func {
            let nm = wdec::mod_slice(m, ex.name);
            if nm == "_start" || nm == "main" {
                let tidx, _ = wdec::mod_func_type_idx(m, ex.index);
                let ft = m.subtypes[tidx];
                if ft.len1 == 0 {
                    run_fn = ex.index;
                    run_returns_i32 = ft.len2 == 1;
                    break;
                }
            }
        }
    }
    if run_fn < 0 {
        for ex in m.exports {
            if ex.kind == wtype::ExternalKind.Func {
                let tidx, _ = wdec::mod_func_type_idx(m, ex.index);
                let ft = m.subtypes[tidx];
                if ft.len1 == 0 {
                    run_fn = ex.index;
                    run_returns_i32 = ft.len2 == 1;
                    break;
                }
            }
        }
    }
    if run_fn >= 0 {
        x64_call(a, func_lbls[run_fn]);
        if run_returns_i32 {
            x64_pop(a, RDI); // return value becomes exit code!
        } else {
            x64_xor_rr(a, false, RDI, RDI);
        }
    } else {
        x64_xor_rr(a, false, RDI, RDI);
    }
    x64_mov_ri32(a, RAX, 231); // SYS_exit_group
    x64_syscall(a);
    x64_ud2(a);

    // Compute rodata vaddr, patch all fixups, and emit final ELF64
    let ro_off = align_up(ELF_CODE_OFFSET + (a.code.len as u64), 0x1000);
    let ro_vaddr = ELF_BASE_VADDR + ro_off;
    x64_patch_fixups(a, ro_vaddr);
    let _ = emit_static_elf64(EM_X86_64, a.code, a.rodata, a.labels[entry_lbl] as u64, out);
    return wtype::err_ok();
}
