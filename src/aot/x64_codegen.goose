namespace waot;

import std;
import aot.native_guards;
import os;
import binary;
import types.error;
import types.types;
import decode.module;
import decode.decoder;
import types.features;
import validate.validator;
import aot.x64_numbers;
import aot.number_imports;
import aot.x64_process;
import aot.host_module;
import aot.elf;
import aot.embedding_layout;
import aot.guest_dwarf;
import aot.x64_asm;
import aot.x64_reuse;
import aot.store_incremental;
import aot.x64_simd;
import aot.x64_host;
import aot.x64_library;
import aot.library;
import aot.store_encode;
import aot.store_calls;
import aot.store_integer;
import aot.store_cont;
import aot.store_exceptions;
import aot.native_exceptions;
import aot.native_gc;
import aot.store_atomic;
import aot.store_layout;
import aot.store_tables;
import aot.store_segments;
import aot.store_arrays;
import aot.store_gc;
import aot.x64_loops;
import aot.x64_sparse;
import aot.x64_byte_loops;
import aot.x64_crc32;
import aot.x64_vec_loops;
import aot.x64_outer;
import aot.x64_axpy;
import aot.x64_dce;
import aot.x64_inline;
import aot.x64_compress;
import aot.x64_heap;
import aot.x64_scalar;
import aot.x64_frameless;
import aot.x64_ssa;
import aot.x64_ssa_alloc;
import aot.x64_ssa_emit;
import aot.x64_vreg;
import aot.x64_float_expr;
import aot.x64_straight;
import aot.host_range;
import aot.x64_float;
import aot.x64_tables;
import aot.pgo;
import aot.x64_pgo;
import aot.x64_counts;
import validate.subtype;

// Standalone Linux x86-64 AOT compiler & cdylib ABI 8 emitter (pure Goose, zero external tools)
// Register conventions across compiled Wasm functions:
//   R12 = memory 0 base pointer
//   R13 = memory 0 byte length
//   R14 = base of scalar globals. Defined vectors follow the fixed slots.
//   R15 = runtime context pointer:
//         [R15 + 0]  = current memory pages
//         [R15 + 8]  = max memory pages (or 0xFFFFFFFFFFFFFFFF)
//         [R15 + 16] = argc
//         [R15 + 24] = argv pointer
//         [R15 + 32..55] = cdylib memory, initialization and hardware capability bits
//         [R15 + 56..95] = clock policy and timestamps
//   RBP = frame pointer; locals at [RBP - 8*(i+1)]
//   RSP = Wasm operand stack (8-byte slots; top at [RSP])
//
// Callees save RBP below the return address. Arguments start at RBP+16,
// last argument first. A v128 uses two contiguous slots, low half first.
// Locals grow down from RBP. The epilogue replaces arguments with results.

// The index and offset both fit in 32 bits. Their sum and the last
// accessed byte therefore fit in 64 bits. CMP sets carry for last < len
// and the trap branch preserves it. SBB turns carry into a mask for the
// entire effective address. Only clamp to zero when every scalar width
// is valid there. Other mitigated accesses retain the fence.
fn x64_scalar_bounds(a: X64Asm&, wide: bool, offset: u64, width: u64, trap: i64,
    spectre: bool, clamp: bool, mem0: bool = false) {
    if a.implicit_guards && mem0 && !wide && !spectre && offset <= 0xffffffff {
        x64_mov_rr(a, false, RAX, RAX);
        if offset != 0 {
            x64_mov_ri32(a, RDX, offset as u32);
            x64_add_rr(a, true, RAX, RDX);
        }
        return;
    }
    if a.implicit_guards64 && mem0 && wide && !spectre && offset <= MEM64_GUARD_TAIL && width <= MEM64_GUARD_TAIL - offset {
        if !a.trusted64 {
            if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, RAX, R15, a.mem0_len_slot); }
            else { x64_cmp_rr(a, true, RAX, R13); }
            x64_jcc(a, CC_AE, trap);
        }
        if offset != 0 {
            x64_add_ri(a, true, RAX, offset as! i32);
        }
        return;
    }
    if !clamp || offset > 0xffffffff {
        x64_emit_mem_bounds(a,wide,offset,width,trap);
        if spectre { store_fence(a); }
        return;
    }
    x64_mov_rr(a,false,RAX,RAX);
    if offset != 0 {
        x64_mov_ri32(a,RDX,offset as u32);
        x64_add_rr(a,true,RAX,RDX);
    }
    x64_lea_disp(a,RDX,RAX,(width-1) as i32);
    if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a,true,0x3B,RDX,R15,a.mem0_len_slot); }
    else { x64_cmp_rr(a,true,RDX,R13); }
    x64_jcc(a,CC_AE,trap);
    x64_alu_rr(a,true,0x19,R11,R11); // sbb r11, r11
    x64_and_rr(a,true,RAX,R11);
}

fn x64_map_record(functions: const i64[:], fast: const i64[:]) {
    if !x64_map_functions { return; }
    x64_map_labels.clear();
    for label, index in functions {
        x64_map_labels.push(if index < fast.len && fast[index] >= 0 { fast[index] } else { label });
    }
}

fn x64_map_write(a: const X64Asm&, code_vaddr: u64) {
    for label, function in x64_map_labels {
        if label >= 0 && a.labels[label] >= 0 {
            wtype::append_hex_padded(x64_map_text, code_vaddr + (a.labels[label] as u64), 16);
            format(x64_map_text, " ", function, "\n");
        }
    }
}

fn x64_emit_trap_exit(a: X64Asm&, exit_lbl: i64) -> i64 {
    let lbl = x64_new_label(a);
    x64_bind(a, lbl);
    x64_mov_ri32(a, RDI, 2);
    host_write(a);
    // A small function may use R15 for a local. Then it is not an address a little above the stack pointer,
    // and the exit gets a context without a path for the timing report and without children.
    let known = x64_new_label(a);
    x64_mov_rr(a, true, RAX, R15);
    x64_alu_rr(a, true, 0x29, RAX, RSP);
    x64_shift_imm(a, true, 5, RAX, 32);
    x64_jcc(a, CC_E, known);
    x64_xor_rr(a, false, RAX, RAX);
    x64_push(a, RAX);
    x64_lea_disp(a, RSP, RSP, TIMING_PATH + 8 - FORK_STATE);
    x64_push(a, RAX);
    x64_lea_disp(a, R15, RSP, -TIMING_PATH);
    x64_bind(a, known);
    x64_mov_ri32(a, RDI, 1);
    x64_jmp(a, exit_lbl);
    return lbl;
}

fn x64_emit_trap_stub(a: X64Asm&, exit_lbl: i64, text: const u8[:], trap_exit: i64 = -1) -> i64 {
    let lbl = x64_new_label(a);
    x64_bind(a, lbl);
    if trap_exit >= 0 {
        let off = x64_add_rodata(a, text);
        x64_mov_rodata_addr(a, RSI, off);
        x64_mov_ri32(a, RDX, text.len as u32);
        x64_jmp(a, trap_exit);
        return lbl;
    }
    x64_mov_ri32(a, RDI, 2);
    host_literal(a, text);
    x64_mov_ri32(a, RDI, 1);
    x64_jmp(a, exit_lbl);
    return lbl;
}

// Helper: emit WASI proc_exit(code)
fn x64_emit_wasi_proc_exit(a: X64Asm&, exit_lbl: i64) -> i64 {
    let lbl = x64_new_label(a);
    x64_bind(a, lbl);
    x64_mov_rm(a, false, RDI, RSP, 8);
    x64_jmp(a, exit_lbl);
    return lbl;
}

// Goose memory32 OS writes pass one slice (len << 32 | ptr). Memory64
// and goose.write use separate arguments. The return stack must consume
// the declared number of slots and optionally produce a zero status.
fn x64_emit_goose_write(a: X64Asm&, fd: u32, trap_lbl: i64,
                        m: const wdec::Module&, st: wtype::SubTypeRec) -> i64 {
    let lbl = x64_new_label(a);
    x64_bind(a,lbl);
    let ptr64 = m.val_types[st.start1].kind == wtype::ValKind.I64;
    if st.len1 == 1 {
        x64_mov_rm(a,ptr64,RDX,RSP,8);
        x64_mov_rr(a,false,RSI,RDX);
        x64_shift_imm(a,true,5,RDX,32);
    } else {
        x64_mov_rm(a,m.val_types[st.start1+1].kind == wtype::ValKind.I64,RDX,RSP,8);
        x64_mov_rm(a,ptr64,RSI,RSP,16);
    }
    host_range(a,RSI,RDX,trap_lbl);
    x64_add_rr(a,true,RSI,R12);
    x64_mov_ri32(a,RDI,fd);
    host_write(a);
    if st.len2 != 0 { x64_xor_rr(a,false,RAX,RAX); }
    host_return(a,st.len1 as i32,st.len2 != 0);
    return lbl;
}

// When the import body was just emitted here, its own entry is also
// the Wasm function's entry. A jump backwards from the end of the body
// would put samples inside it under the preceding function in FILE.map.
// Retain the jump for shared wrappers and forward references.
fn x64_bind_import(a: X64Asm&, function: i64, stub: i64, start: i64) {
    if stub >= 0 && a.labels[stub] == start && a.code.len > start {
        a.labels[function] = start;
    } else {
        x64_bind(a, function);
        x64_jmp(a, stub);
    }
}

fn x64_emit_import_stub(
    a: X64Asm&,
    m: const wdec::Module&,
    imp: wdec::ImportRec,
    trap_lbl: i64,
    exit_lbl: i64,
    wasi_exit_lbl: i64,
    numbers: SupportCode,
) -> i64 {
    let mname = wdec::mod_slice(m, imp.module_span);
    let iname = wdec::mod_slice(m, imp.name_span);
    if mname == "wasi_snapshot_preview1" {
        if iname == "proc_exit" { return wasi_exit_lbl; }
    }
    let st = m.subtypes[imp.type_idx];
    if (mname == "env" && (iname == "gs_os_write_stdout" || iname == "gs_os_write_stderr")) ||
       (mname == "goose" && iname == "write" && st.len1 == 2 && st.len2 == 0) {
        return x64_emit_goose_write(a,if iname == "gs_os_write_stderr" { 2 } else { 1 },trap_lbl,m,st);
    }
    if mname == "goose" && iname == "exit" && st.len1 == 1 && st.len2 == 0 { return wasi_exit_lbl; }
    let lbl = x64_new_label(a);
    x64_bind(a, lbl);
    if number_import(mname, iname) {
        if (iname == "frexp" || iname == "ldexp") && !scale_signature(m,imp) { return -1; }
        number_call(a, m, imp, numbers);
        return lbl;
    }
    let wide = m.memories.len > 0 && m.memories[0].index_type == wtype::IndexType.I64;
    if mname == "wasi_snapshot_preview1" && st.len2 == 1 {
        if st.len1 == 4 && (iname == "fd_write" || iname == "fd_read") {
            host_wasi_io(a, iname == "fd_write", wide);
            return lbl;
        }
        if st.len1 == 2 && (iname == "args_sizes_get" || iname == "args_get") {
            host_wasi_args(a, iname == "args_sizes_get", wide);
            return lbl;
        }
    }
    if mname == "goose" && iname == "abort" && st.len1 == 3 && st.len2 == 0 {
        host_abort(a, wide, trap_lbl, exit_lbl);
        return lbl;
    }
    if mname == "goose" && st.len2 == 0 &&
        ((st.len1 == 0 && iname == "newline") ||
        (st.len1 == 1 && (iname == "print_i64" || iname == "print_u64" || iname == "print_bool"))) {
        host_print(a, iname);
        return lbl;
    }
    if mname == "wasi_snapshot_preview1" && iname == "clock_time_get" && st.len1 == 3 && st.len2 == 1 {
        host_guest_clock(a, true, false);
        return lbl;
    }
    if mname == "env" && iname == "wt_word_cas" && st.len1 == 4 && st.len2 == 1 {
        host_word_cas(a, wide, trap_lbl);
        return lbl;
    }
    if mname == "env" && st.len1 == 0 && st.len2 == 1 &&
        (iname == "gs_os_clock_ns" || iname == "gs_os_time_ns" || iname == "bench_clock") {
        host_guest_clock(a, false, iname == "gs_os_time_ns");
        return lbl;
    }
    // Generic stub: pop params, push zero results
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

// A label consumes the block parameters. A loop branch supplies new
// parameters, whereas a branch to the end supplies the block results.
fn store_save_height(a: X64Asm&, slot: i32, params: i64) {
    if params == 0 { x64_mov_mr(a,true,RBP,slot,RSP); return; }
    x64_mov_rr(a,true,RDX,RSP);
    x64_add_ri(a,true,RDX,(8*params) as i32);
    x64_mov_mr(a,true,RBP,slot,RDX);
}

fn store_restore_height(a: X64Asm&, slot: i32, arity: i64) {
    if arity <= 1 {
        if arity == 1 { x64_pop(a,RAX); }
        x64_mov_rm(a,true,RSP,RBP,slot);
        if arity == 1 { x64_push(a,RAX); }
        return;
    }
    x64_mov_rm(a,true,RDX,RBP,slot);
    x64_sub_ri(a,true,RDX,(8*arity) as i32);
    // The destination may be higher and overlap the original values.
    for i in arity {
        let off = (8*(arity-i-1)) as i32;
        x64_mov_rm(a,true,RAX,RSP,off);
        x64_mov_mr(a,true,RDX,off,RAX);
    }
    x64_mov_rr(a,true,RSP,RDX);
}

fn x64_tail_frame(a: X64Asm&, argc: i64, incoming: i32) {
    // Keep the original return address. Copy high slots first
    // when the next activation needs more argument space.
    let dest = 16+incoming-(8*argc) as i32;
    x64_mov_rm(a,true,R11,RBP,8);
    x64_mov_rm(a,true,RCX,RBP,0);
    for i in argc {
        let pos = ((argc-1-i)*8) as i32;
        x64_mov_rm(a,true,RAX,RSP,pos);
        x64_mov_mr(a,true,RBP,dest+pos,RAX);
    }
    x64_mov_rr(a,true,RSP,RBP);
    x64_add_ri(a,true,RSP,if a.tail_args > 0 { 16 } else { dest });
    x64_mov_rr(a,true,RBP,RCX);
    x64_push(a,R11);
}

// A normal native return clears R11d. An exceptional return passes
// the arena offset up the call chain without touching guest results.
fn x64_native_throw(a: X64Asm&, m: const wdec::Module&, ins: wdec::Instruction, handler: i64, bad: i64) {
    if ins.opcode == 10 {
        x64_pop(a,R11);
        x64_test_rr(a,true,R11,R11);
        x64_jcc(a,CC_E,bad);
        if !a.exceptions { x64_jmp(a,bad); return; }
        x64_mov_rm(a,true,RAX,R15,a.exception_offset);
        x64_mov_rm(a,true,RDX,RAX,0);
        x64_cmp_rr(a,true,R11,RDX);
        x64_jcc(a,CC_A,bad);
        x64_mov_ri32(a,RAX,15);
        x64_test_rr(a,true,R11,RAX);
        x64_jcc(a,CC_NE,bad);
    } else {
        var words: i32[>..] = [];
        let size = native_exn_words(m,ins.a,words);
        x64_mov_rm(a,true,RAX,R15,a.exception_offset);
        x64_mov_rm(a,true,R11,RAX,0);
        x64_lea_disp(a,RDX,R11,size);
        x64_cmp_ri(a,true,RDX,a.exception_bytes);
        x64_jcc(a,CC_A,a.exception_full);
        x64_add_ri(a,true,R11,NATIVE_EXN_HEADER as i32);
        x64_add_rr(a,true,RAX,R11);
        x64_mov_ri64(a,RCX,native_exn_header(ins.a,size));
        x64_mov_mr(a,true,RAX,0,RCX);
        for j in words.len {
            x64_pop(a,RCX);
            x64_mov_mr(a,true,RAX,words[words.len-1-j],RCX);
        }
    }
    x64_jmp(a,handler);
}

fn x64_native_catch(a: X64Asm&, m: const wdec::Module&, c: wdec::CatchRec, slot: i32, target: i64, spectre: bool, bad: i64) {
    let next = x64_new_label(a);
    if c.has_tag {
        x64_mov_rm(a,true,RAX,R15,a.exception_offset);
        x64_add_rr(a,true,RAX,R11);
        x64_mov_rm(a,false,RCX,RAX,0);
        x64_cmp_ri(a,false,RCX,c.tag as i32);
        x64_jcc(a,CC_NE,next);
        if spectre { store_fence(a); }
    }
    x64_mov_rm(a,true,RSP,RBP,slot);
    if c.has_tag {
        var words: i32[>..] = [];
        let size = native_exn_words(m,c.tag,words);
        x64_cmp_ri(a,true,R11,a.exception_bytes+(NATIVE_EXN_HEADER as i32)-size);
        x64_jcc(a,CC_A,bad);
        if spectre { store_fence(a); }
        for off in words {
            x64_mov_rm(a,true,RCX,RAX,off);
            x64_push(a,RCX);
        }
    }
    if (c.kind&1) != 0 {
        // Keep the record for as long as the instance.
        let kept = x64_new_label(a);
        x64_push(a,R11);
        x64_mov_rm(a,true,RAX,R15,a.exception_offset);
        x64_add_rr(a,true,R11,RAX);
        x64_mov_rm(a,false,RCX,R11,4);
        x64_add_rr(a,true,RCX,R11);
        x64_sub_rr(a,true,RCX,RAX);
        x64_sub_ri(a,true,RCX,NATIVE_EXN_HEADER as i32);
        a.code.append([0x48,0x3b,0x08]); // cmp rcx,[rax]
        x64_jcc(a,CC_BE,kept);
        x64_mov_mr(a,true,RAX,0,RCX);
        x64_bind(a,kept);
    }
    x64_xor_rr(a,false,R11,R11);
    x64_jmp(a,target);
    x64_bind(a,next);
}

fn x64_region(a: X64Asm&, ordinal: i64, fallthrough: bool, last_guard: i64&) {
    // A short branch to a previous import guard cannot cross fragments.
    if a.splitting { last_guard = -1; }
    let last = a.regions.len-1;
    if a.regions[last].start == a.code.len { return; }
    a.regions[last].falls_through = fallthrough;
    a.regions.push(X64Region { start: a.code.len, ordinal: ordinal, .. });
}

fn x64_mark_saved_blocks(m: const wdec::Module&, body: wdec::FunctionBodyRec, out: u8[>..]&, only_try: bool = false) {
    out.clear();
    out.resize(body.insns_len, 0);
    var stk: i64[>..<] = [];
    stk.push(-1);
    for off in 0..body.insns_len {
        let ins = m.insns[body.insns_start + off];
        let op = ins.opcode;
        if op == 0x1F {
            out[off] = 1;
            for ci in wdec::pool_start(ins)..wdec::pool_start(ins) + wdec::pool_len(ins) {
                let depth = m.catches[ci].label as i64;
                if depth < stk.len {
                    let target = stk[stk.len - 1 - depth];
                    if target >= 0 { out[target] = 1; }
                }
            }
            stk.push(off);
        } else if op == 0x02 || op == 0x03 || op == 0x04 {
            stk.push(off);
        } else if op == 0x0B {
            if stk.len > 0 { let _ = stk.pop(); }
        } else if !only_try && (op == 0x0C || op == 0x0D) {
            let depth = ins.a as i64;
            if depth < stk.len {
                let target = stk[stk.len - 1 - depth];
                if target >= 0 { out[target] = 1; }
            }
        } else if !only_try && op == 0x0E {
            let bd = ins.b as i64;
            if bd < stk.len {
                let target = stk[stk.len - 1 - bd];
                if target >= 0 { out[target] = 1; }
            }
            for ti in wdec::pool_start(ins)..wdec::pool_start(ins) + wdec::pool_len(ins) {
                let d = m.u32_pool[ti] as i64;
                if d < stk.len {
                    let target = stk[stk.len - 1 - d];
                    if target >= 0 { out[target] = 1; }
                }
            }
        }
    }
}

// Compute interprocedural `can_throw[fidx]` and `tail_target[fidx]` for exception-enabled modules.
// `tail_target[fidx]` marks any function reachable via indirect call (0x11/0x13) or tail call (0x12)
// so its fast-ABI epilogue always clears R11d even if it never throws itself.
fn x64_compute_can_throw(m: const wdec::Module&, cdylib: bool, store: bool, out: bool[>..]&, tail_out: bool[>..]&) {
    let total = wdec::mod_total_funcs(m);
    out.clear();
    out.resize(total, false);
    tail_out.clear();
    tail_out.resize(total, false);
    if cdylib || store {
        for i in 0..(m.imported_funcs as i64) { out[i] = true; }
    }
    var ind_types: bool[>..] = [];
    ind_types.resize(m.subtypes.len, false);
    var edge_src: i64[>..] = [];
    var edge_dst: i64[>..] = [];
    var ca_stk: u8[>..] = [];
    for bi in 0..m.bodies.len {
        let fidx = (m.imported_funcs as i64) + bi;
        let body = m.bodies[bi];
        ca_stk.clear();
        var ca_depth: i64 = 0;
        let body_end_ct = body.insns_start + body.insns_len;
        for ip in body.insns_start..body_end_ct {
            let ins = m.insns[ip];
            let op = ins.opcode;
            if op == 0x12 && (ins.a as i64) < total { tail_out[ins.a] = true; }
            if op == 0x10 && (ins.a as i64) < total && ip + 1 < body_end_ct
                && (m.insns[ip + 1].opcode == 0x0F || ip + 1 == body_end_ct - 1) {
                tail_out[ins.a] = true;
            }
            if (op == 0x11 || op == 0x13) && (ins.a as i64) < ind_types.len { ind_types[ins.a] = true; }
            if op == 0x02 || op == 0x03 || op == 0x04 {
                ca_stk.push(0);
            } else if op == 0x1F {
                var catches_all: u8 = 0;
                for ci in wdec::pool_start(ins)..wdec::pool_start(ins) + wdec::pool_len(ins) {
                    if !m.catches[ci].has_tag { catches_all = 1; break; }
                }
                ca_stk.push(catches_all);
                if catches_all != 0 { ca_depth += 1; }
            } else if op == 0x0B {
                if ca_stk.len > 0 {
                    if ca_stk.pop() != 0 { ca_depth -= 1; }
                }
            } else if ca_depth == 0 || op == 0x12 || op == 0x13 || op == 0x15 {
                // A tail call has left the try_table around it.
                if op == 0x08 || op == 0x0A || op == 0x11 || op == 0x13 || op == 0x14 || op == 0x15 {
                    out[fidx] = true;
                } else if op == 0x10 || op == 0x12 {
                    let target = ins.a as i64;
                    if target < total {
                        edge_src.push(fidx);
                        edge_dst.push(target);
                    }
                }
            }
        }
    }
    for f in 0..total {
        let tid, ok = wdec::mod_func_type_idx(m, f as u32);
        if !ok { continue; }
        for ty in 0..ind_types.len {
            if ind_types[ty] && wval::defined_subtype(m, 0, tid, 0, ty as u32) {
                tail_out[f] = true;
                break;
            }
        }
    }
    var changed = true;
    while changed {
        changed = false;
        for k in 0..edge_src.len {
            let s = edge_src[k];
            let d = edge_dst[k];
            if out[d] && !out[s] {
                out[s] = true;
                changed = true;
            }
        }
    }
}

// Interprocedural R13 (mem0_len) and R14 (globals) usage analysis.
// Functions with !out_r13[f] (under implicit guards) or !out_r14[f] can safely pin R13/R14
// as extra callee-saved GP registers without breaking any transitive callee.
fn x64_compute_reg_usage(a: X64Asm&, m: const wdec::Module&, cdylib: bool, store: bool) {
    a.uses_r13.clear();
    a.uses_r14.clear();
    if cdylib || store { return; }
    let total = wdec::mod_total_funcs(m);
    let imp_n = m.imported_funcs as i64;
    let multi_mem = m.imported_memories > 0 || m.memories.len > 1;
    a.uses_r13.resize(total, multi_mem);
    a.uses_r14.resize(total, false);
    for i in 0..imp_n {
        a.uses_r13[i] = true;
        a.uses_r14[i] = true;
    }
    var edge_src: i64[>..] = [];
    var edge_dst: i64[>..] = [];
    for bi in 0..m.bodies.len {
        let f = imp_n + bi;
        let body = m.bodies[bi];
        let body_end = body.insns_start + body.insns_len;
        var u13 = multi_mem;
        var u14 = false;
        for ip in body.insns_start..body_end {
            let ins = m.insns[ip];
            let op = ins.opcode;
            if op == 0x23 || op == 0x24 {
                u14 = true;
            } else if op == 0x3F || op == 0x40 || (op >= 0xFC08 && op <= 0xFC16) {
                u13 = true;
            } else if op == 0x11 || op == 0x13 || op == 0x14 || op == 0x15
                || (op >= 0xFB00 && op <= 0xFBFF) || (op >= 0xFE00 && op <= 0xFEFF) {
                u13 = true;
                u14 = true;
            } else if op == 0x10 || op == 0x12 {
                let callee = ins.a as i64;
                if callee < total && callee != f {
                    edge_src.push(f);
                    edge_dst.push(callee);
                }
            }
            if op == 0xFD1D && ins.a == 0 {
                // Loading only the first half of a vector does not reach the guard pages wherever the whole would,
                // so its bounds are compared.
                var from = ip - 1;
                while from > body.insns_start && m.insns[from].opcode == 0x0B { from -= 1; }
                if from >= body.insns_start && m.insns[from].opcode == 0xFD00 { u13 = true; }
            }
            if ins.imm_kind == wdec::IMM_MEMARG || ins.imm_kind == wdec::IMM_MEMLANE {
                if ins.b != 0 || ins.u64_val > 0x7FFFFFEF { u13 = true; }
            }
        }
        a.uses_r13[f] = u13;
        a.uses_r14[f] = u14;
    }
    var changed = true;
    while changed {
        changed = false;
        for k in 0..edge_src.len {
            let s = edge_src[k];
            let d = edge_dst[k];
            if a.uses_r13[d] && !a.uses_r13[s] { a.uses_r13[s] = true; changed = true; }
            if a.uses_r14[d] && !a.uses_r14[s] { a.uses_r14[s] = true; changed = true; }
        }
    }
}

fn x64_compute_always_throws(m: const wdec::Module&, out: bool[>..]&) {
    let total = wdec::mod_total_funcs(m);
    out.clear();
    out.resize(total, false);
    for _ in 0..4 {
        var changed = false;
        for bi in 0..m.bodies.len {
            let fidx = (m.imported_funcs as i64) + bi;
            if out[fidx] { continue; }
            let body = m.bodies[bi];
            if body.insns_len < 2 { continue; }
            let end = body.insns_start + body.insns_len;
            if m.insns[end - 1].opcode != 0x0B { continue; }
            let last = m.insns[end - 2];
            let lop = last.opcode;
            let last_term = lop == 0x00 || lop == 0x08 || lop == 0x0A
                || (lop == 0x10 && (last.a as i64) < total && out[last.a]);
            if !last_term { continue; }
            var depth: i64 = 0;
            var can_ret = false;
            for ip in body.insns_start..(end - 1) {
                let ins = m.insns[ip];
                let op = ins.opcode;
                if op == 0x02 || op == 0x03 || op == 0x04 || op == 0x1F { depth += 1; }
                else if op == 0x0B { if depth > 0 { depth -= 1; } }
                else if op == 0x0F || op == 0x12 || op == 0x13 || op == 0x15 { can_ret = true; break; }
                else if op == 0x0C || op == 0x0D || op == 0xD5 || op == 0xD6
                    || op == 0xFB18 || op == 0xFB19 || op == 0xFB25 || op == 0xFB26 {
                    if (ins.a as i64) >= depth { can_ret = true; break; }
                } else if op == 0x0E {
                    if (ins.b as i64) >= depth { can_ret = true; break; }
                    let npl = wdec::pool_len(ins);
                    for k in 0..npl {
                        if (m.u32_pool[wdec::pool_start(ins) + k] as i64) >= depth { can_ret = true; break; }
                    }
                    if can_ret { break; }
                }
            }
            if !can_ret {
                out[fidx] = true;
                changed = true;
            }
        }
        if !changed { break; }
    }
}

fn x64_emit_switch_tree(
    a: X64Asm&,
    vals: const u32[:],
    lbls: const i64[:],
    order: const i64[:],
    lo0: i64,
    hi0: i64,
    def_lbl: i64,
) {
    var s_lo: i64[>..] = [lo0];
    var s_hi: i64[>..] = [hi0];
    var s_bind: i64[>..] = [-1];
    while s_lo.len > 0 {
        let lo = s_lo.pop();
        let hi = s_hi.pop();
        let bl = s_bind.pop();
        if bl >= 0 { x64_bind(a, bl); }
        let cnt = hi - lo;
        if cnt <= 0 { x64_jmp(a, def_lbl); continue; }
        if cnt <= 3 {
            for i in lo..hi {
                let idx = order[i];
                x64_cmp_ri(a, false, RAX, vals[idx] as! i32);
                x64_jcc(a, CC_E, lbls[idx]);
            }
            x64_jmp(a, def_lbl);
            continue;
        }
        let min_c = vals[order[lo]];
        let max_c = vals[order[hi - 1]];
        let span: u64 = (max_c as u64) - (min_c as u64) + 1;
        if cnt >= 5 && span <= ((cnt as u64) * 2) && span <= 128 {
            var targets: i64[>..] = [];
            targets.resize(span as i64, def_lbl);
            for i in lo..hi {
                let idx = order[i];
                targets[((vals[idx] as u64) - (min_c as u64)) as i64] = lbls[idx];
            }
            if min_c != 0 { x64_sub_ri(a, false, RAX, min_c as! i32); }
            x64_emit_br_table_pic(a, targets, def_lbl, false, false, false);
            continue;
        }
        let mid = lo + (cnt >> 1);
        let mid_idx = order[mid];
        let right_lbl = x64_new_label(a);
        x64_cmp_ri(a, false, RAX, vals[mid_idx] as! i32);
        x64_jcc(a, CC_E, lbls[mid_idx]);
        x64_jcc(a, CC_A, right_lbl);
        // Push right first so left is emitted inline immediately after `ja right_lbl`!
        s_lo.push(mid + 1); s_hi.push(hi); s_bind.push(right_lbl);
        s_lo.push(lo); s_hi.push(mid); s_bind.push(-1);
    }
}

// Conservative abstract stack-height verifier for frameless exception unwinding.
// Returns true iff every throwing `call`/`call_indirect`/`throw`/`throw_ref` and every
// `return_call`/`return_call_indirect` executes via fast ABI with zero operands below its
// arguments on the Wasm stack, guaranteeing RSP == top_of_saved_regs on jump to `unwind`.
fn x64_throws_at_clean_rsp(
    m: const wdec::Module&,
    body: wdec::FunctionBodyRec,
    can_throw: const bool[:],
    fast_lbls: const i64[:],
    use_fast_disp: bool,
    spectre: bool,
) -> bool {
    var h: i64 = 0;
    var unreach = false;
    var b_entry: i64[>..] = [];
    var b_param: i64[>..] = [];
    var b_res: i64[>..] = [];
    let end = body.insns_start + body.insns_len;
    if end <= body.insns_start { return false; }
    for ip in body.insns_start..(end - 1) {
        let ins = m.insns[ip];
        let op = ins.opcode;
        if op == 0x02 || op == 0x03 || op == 0x04 {
            var bp: i64 = 0;
            var br: i64 = 0;
            if ins.imm_kind == wdec::IMM_BLOCK {
                let bt = ins.u64_val as! i64;
                if bt == -64 { bp = 0; br = 0; }
                else if bt < 0 { bp = 0; br = 1; }
                else if bt < m.subtypes.len {
                    bp = m.subtypes[bt].len1;
                    br = m.subtypes[bt].len2;
                } else { return false; }
            } else { return false; }
            if op == 0x04 { h -= 1; }
            if !unreach && h < bp { return false; }
            b_entry.push(if unreach { 0 } else { h - bp });
            b_param.push(bp);
            b_res.push(br);
            if unreach { return false; }
        } else if op == 0x05 {
            if b_entry.len == 0 { return false; }
            let top = b_entry.len - 1;
            h = b_entry[top] + b_param[top];
            unreach = false;
        } else if op == 0x0B {
            if b_entry.len == 0 { return false; }
            let eh = b_entry.pop();
            let _ = b_param.pop();
            let br = b_res.pop();
            h = eh + br;
            unreach = false;
        } else if op == 0x00 || op == 0x0C || op == 0x0E || op == 0x0F {
            unreach = true;
        } else if unreach {
            // Inside dead code before else/end; only block nesting matters (handled above),
            // reject `try_table` (0x1F) defensively.
            if op == 0x1F { return false; }
        } else if op == 0x01 || op == 0x22 || op == 0x40 || op == 0x45 || op == 0x50
            || (op >= 0x28 && op <= 0x35)
            || (op >= 0x67 && op <= 0x69) || (op >= 0x79 && op <= 0x7B)
            || (op >= 0x8B && op <= 0x91) || (op >= 0x99 && op <= 0x9F)
            || (op >= 0xA7 && op <= 0xC4)
            || (op >= 0xFC00 && op <= 0xFC07) || op == 0xFC09 {
            // stack-neutral
        } else if op == 0x20 || op == 0x23 || op == 0x3F || (op >= 0x41 && op <= 0x44)
            || op == 0xD0 || op == 0xD2 {
            h += 1;
        } else if op == 0x0D || op == 0x1A || op == 0x21 || op == 0x24
            || (op >= 0x46 && op <= 0x4F) || (op >= 0x51 && op <= 0x66)
            || (op >= 0x6A && op <= 0x78) || (op >= 0x7C && op <= 0x8A)
            || (op >= 0x92 && op <= 0x98) || (op >= 0xA0 && op <= 0xA6) {
            h -= 1;
        } else if op == 0x1B || op == 0x1C || (op >= 0x36 && op <= 0x3E) {
            h -= 2;
        } else if op == 0xFC08 || op == 0xFC0A || op == 0xFC0B {
            h -= 3;
        } else if op == 0x08 {
            let tt, tok = wdec::mod_tag_type(m, ins.a);
            if !tok || (tt.function as i64) >= m.subtypes.len { return false; }
            if h != m.subtypes[tt.function].len1 { return false; }
            unreach = true;
        } else if op == 0x0A {
            if h != 1 { return false; }
            unreach = true;
        } else if op == 0x10 || op == 0x12 {
            let fi = ins.a as i64;
            let tidx, ok = wdec::mod_func_type_idx(m, ins.a);
            if !ok { return false; }
            let fty = m.subtypes[tidx];
            var ns: i64 = 0;
            for p in 0..fty.len1 {
                if m.val_types[fty.start1 + p].kind != wtype::ValKind.V128 { ns += 1; }
            }
            let may_throw = op == 0x10 && (fi >= can_throw.len || can_throw[fi]);
            if may_throw || op == 0x12 {
                if fi >= fast_lbls.len || fast_lbls[fi] < 0 || ns > 5 { return false; }
                if h != fty.len1 { return false; }
            }
            if op == 0x12 { unreach = true; }
            else { h = h - fty.len1 + fty.len2; }
        } else if op == 0x11 || op == 0x13 {
            if !use_fast_disp || ins.b != 0 || spectre || (ins.a as i64) >= m.subtypes.len { return false; }
            let fty = m.subtypes[ins.a];
            if !vs_is_fast_sig(m, fty) { return false; }
            var ns: i64 = 0;
            for p in 0..fty.len1 {
                if m.val_types[fty.start1 + p].kind != wtype::ValKind.V128 { ns += 1; }
            }
            if ns > 5 || h != fty.len1 + 1 { return false; }
            if op == 0x13 { unreach = true; }
            else { h = h - (fty.len1 + 1) + fty.len2; }
        } else {
            return false;
        }
        if !unreach && h < 0 { return false; }
    }
    return b_entry.len == 0;
}

fn x64_compile_func_body(
    a: X64Asm&,
    m: const wdec::Module&,
    body_idx: i64,
    func_lbls: const i64[:],
    traps: X64Traps,
    guards: bool,
    dispatch: i64[>..]&,
    pgo: Pgo&?,
    vector_globals: const u32[:],
    store_stack_trap: i64,
    fuel_trap: i64,
    costs: const u64[:],
    spectre: bool,
    interrupt_exit: i64,
    store_slots: const u32[:],
    segments: const i64[:],
    canon_count: u32,
    alloc_fail: i64,
    field_offsets: const u32[:],
    inline_body: bool,
    library_stack_trap: i64,
    debug_info: bool,
    guard_funcs: const GuardFuncInfo[:],
    cold_stubs: ColdStubPool&?,
    offsets: const i32[:],
    local_roots: const u32[:],
    vs: X64VState&?,
    flow: ProfileFlow&?,
    helpers: i64[>..]&?,
    steps: const i64[:],
    recording: bool,
    optimize: bool,
    store: bool,
    checked: bool,
    controls: bool,
    primary64: bool,
    fn_lbl: i64,
    roles: const u8[:],
    fast_lbls: const i64[:] = [],
    fast_ret_kind: u8 = 0,
    count_heads: const bool[:] = [],
) -> wtype::Error {
    let trap_lbl = traps.bounds;
    let tidx = m.functions[body_idx];
    let fn_ty = m.subtypes[tidx];
    let body = m.bodies[body_idx];
    let total_locs = fn_ty.len1 + body.locals_len;
    let first_memory,_ = wdec::mod_memory_type(m,0);
    let clamp_primary = spectre && !store && !primary64 && m.imported_memories == 0 &&
        !first_memory.shared && first_memory.page_size_log2 == 16 && first_memory.limits.min > 0;
    let frame_bytes = offsets[total_locs];
    let param_bytes = offsets[fn_ty.len1];
    let incoming = store_incoming(a,param_bytes);
    var result_slots = fn_ty.len2;
    for i in fn_ty.len2 {
        if m.val_types[fn_ty.start2 + i].kind == wtype::ValKind.V128 { result_slots += 1; }
    }
    // Each live control frame saves one height. A Wasm value occupies
    // at most two words. Use the validator's peaks even for long, flat
    // bodies and calls returning multiple vectors in one instruction.
    let control_bytes = 8*(body.maximum_nesting as i64);
    var sparse_set = SparsePlanSet {};
    let v_sp_init = vs;
    if optimize && !controls && fuel_trap < 0 && steps.len == 0 && !recording
        && !a.recording_layout && !a.outlining && !debug_info && !inline_body
        && v_sp_init && v_sp_init.active && v_sp_init.block_loop_ips.len > 0 {
        sparse_analyze_func(m, body_idx, sparse_set, v_sp_init.block_loop_ips[..], true);
    }
    let sparse_bytes: i32 = if sparse_set.max_depth > 0 { sparse_set.max_depth * 32 } else { 0 };
    if checked {
        if store { store_poll_interrupt(a,interrupt_exit); }
        // Mapped direct calls can reserve space for a wider tail target
        // before the callee checks its own stack.
        let margin: i64 = if store { 4096 } else { XL_STACK_MARGIN };
        let needed = (frame_bytes as i64)+(sparse_bytes as i64)+control_bytes+16*(body.stack_peak as i64)+margin+a.tail_args;
        var fast_scalar_n: i64 = 0;
        if fast_ret_kind != 0 && !store {
            for pi in 0..fn_ty.len1 {
                if m.val_types[fn_ty.start1 + pi].kind != wtype::ValKind.V128 { fast_scalar_n += 1; }
            }
        }
        if fast_ret_kind != 0 && !store && fast_scalar_n >= 4 {
            // Preserve all 4 cdylib register-entry scalar args [RDI, RDX, RCX, RAX] by checking in R11.
            x64_lea_disp(a,R11,RSP,-(needed as i32));
            x64_alu_rm(a,true,0x3B,R11,R15,XL_FLOOR);
        } else if fast_ret_kind != 0 {
            x64_lea_disp(a,RAX,RSP,-(needed as i32));
            x64_alu_rm(a,true,0x3B,RAX,R15,XL_FLOOR);
        } else {
            x64_lea_disp(a,RAX,RSP,-(needed as i32));
            x64_mov_rm(a,true,RDX,R15,if store { 40 } else { XL_FLOOR });
            x64_cmp_rr(a,true,RAX,RDX);
        }
        x64_jcc(a,CC_B,if store { store_stack_trap } else { library_stack_trap });
        // Keep the normal stack floor even when all locals fit in volatile
        // registers. Failed attempts emit only text and shared-trap fixups.
        if library_stack_trap >= 0 && fast_ret_kind == 2 && optimize && !controls &&
            !spectre && !debug_info && !a.outlining && !a.recording_layout && !inline_body &&
            fuel_trap < 0 && !store && a.store_finish < 0 {
            let start = a.code.len;
            let fx = a.fixups.len;
            if x64_guarded_leaf(a,m,body_idx,traps) {
                a.frame_end = a.code.len;
                x64_ret(a);
                return wtype::err_ok();
            }
            a.last_push_end = -1;
            a.vec.end = -1;
            a.code.resize(start,0);
            a.fixups.resize(fx,X64Fixup {});
        }
        if store && a.optimize_store && fuel_trap < 0 && !inline_body && !vs {
            let start = a.code.len;
            let first_arg = if a.store_finish >= 0 { incoming-8 } else { incoming };
            if store_integer_leaf(a,m,body_idx,first_arg) {
                a.frame_end = a.code.len;
                if a.store_finish >= 0 {
                    if incoming > 0 { x64_add_ri(a,true,RSP,incoming); }
                    x64_push(a,RAX);
                    x64_jmp_rel32(a,a.store_finish);
                } else { host_return(a,incoming/8,true,debug_info); }
                return wtype::err_ok();
            }
            a.last_push_end = -1;
            a.vec.end = -1;
            a.code.resize(start,0);
        }
    }

    // Compact only contiguous bodies without recorded code offsets.
    let relax = !a.baseline && !a.recording_layout && !a.splitting && !a.outlining && !debug_info && !a.debug_info &&
        !recording && a.regions.len == 0 && a.leaves.len == 0 && (!store || a.relax_store) &&
        (!a.exceptions || (!store && library_stack_trap < 0)) && !a.native_gc && a.collect < 0 && a.native_collect < 0;
    var code_start = a.code.len;
    let fixup_start = a.fixups.len;
    let label_start = a.labels.len;
    if a.ltail_code.len > 0 || a.ltail_lbl_ids.len > 0 { x64_flush_loop_tail(a); }
    a.ltail_owner = -1;
    if relax {
        a.relax_branches = true;
        a.rx_fixup_start = fixup_start;
        a.rx_bounds_lbl = if a.compress { -1 } else { traps.bounds };
        a.rx_island_lbl = -1;
    }
    a.frame_push = a.code.len;
    let self_fidx = (m.imported_funcs as i64) + body_idx;
    let self_can_throw = a.exceptions && (self_fidx >= a.can_throw.len || a.can_throw[self_fidx]);
    let self_needs_r11_zero = self_can_throw || (a.exceptions && self_fidx < a.tail_target.len && a.tail_target[self_fidx]);
    var save_bytes: i32 = 0;
    var vs_active = false;
    var frameless = false;
    var push_frame = false;
    let v_init = vs;
    if v_init {
        save_bytes = (v_init.saved_regs.len * 8) as! i32;
        vs_active = v_init.active;
        if vs_active && fast_ret_kind != 0 && !controls && !v_init.save_heights && !body.has_deep_return
            && !checked && !store && !a.native_gc && a.collect < 0 && a.native_collect < 0
            && !debug_info && !a.windows_abi && !inline_body && a.store_finish < 0
            && !recording && !a.recording_layout && !a.outlining && !a.splitting
            && sparse_bytes == 0
            && v_init.pinned_locals.len == 0 && v_init.pinned_vlocals.len == 0 && v_init.pinned_flocals.len == 0 {
            var n_s_params: i64 = 0;
            for i in 0..fn_ty.len1 {
                if offsets[i + 1] - offsets[i] == 8 { n_s_params += 1; }
            }
            if n_s_params <= 5 {
                var all_in_regs = true;
                for i in 0..total_locs {
                    if v_init.local_used[i] && !v_init.local_forward[i]
                        && v_init.local_reg[i] < 0 && v_init.vlocal_reg[i] < 0
                        && (i >= v_init.flocal_reg.len || v_init.flocal_reg[i] < 0) {
                        all_in_regs = false;
                        break;
                    }
                    if i < fn_ty.len1 && v_init.param_needs_home[i] {
                        all_in_regs = false;
                        break;
                    }
                }
                if all_in_regs {
                    let cs_fl = cold_stubs;
                    let use_fd_fl = cs_fl && cs_fl.use_fast_dispatch;
                    if v_init.reuse.cached_ip < 0 && (!self_can_throw
                        || x64_throws_at_clean_rsp(m, body, a.can_throw, fast_lbls, use_fd_fl, spectre)) {
                        frameless = true;
                        v_init.frameless = true;
                    } else {
                        push_frame = true;
                        v_init.push_frame = true;
                    }
                }
            }
        }
    }
    var prologue_skip_ip: i64 = 0;
    // Leading identity tail-dispatch prologue bypass: emit pure param-guarded
    // `if (cond(param)) { return_call target(p0..pn-1); }` BEFORE frame setup or callee saves!
    if vs_active && fast_ret_kind != 0 && !checked && !store && !a.native_gc && a.collect < 0
        && !debug_info && !a.windows_abi && !inline_body && a.store_finish < 0
        && !recording && !a.recording_layout && !a.outlining && !a.splitting
        && steps.len == 0 && fast_lbls.len > 0 && fn_ty.len1 > 0 {
        var n_s_p: i64 = 0;
        var n_v_p: i64 = 0;
        var p_slot_map: i8[16] = [-1; 16];
        for i in 0..fn_ty.len1 {
            if offsets[i + 1] - offsets[i] == 16 { n_v_p += 1; }
            else {
                if i < 16 { p_slot_map[i] = n_s_p as! i8; }
                n_s_p += 1;
            }
        }
        if n_s_p <= 5 && n_v_p <= 4 {
            var bp = body.insns_start;
            let bend = body.insns_start + body.insns_len;
            while bp + 4 < bend {
                // Match condition ending right before `0x04 if(void)`:
                //   kind 1: local.get p; i32.const lo; i32.sub|add; i32.const span; i32.le_u|lt_u; if(void)
                //   kind 2: local.get p; i32.const C; i32.cmp(0x46..0x4F); if(void)
                //   kind 3: local.get p; i32.eqz(0x45); if(void)
                var c_kind: u8 = 0;
                var p_idx: i64 = -1;
                var c_lo: u32 = 0;
                var c_span: u32 = 0;
                var c_cc: u8 = 0;
                var if_ip: i64 = -1;
                let i0 = m.insns[bp];
                if i0.opcode == 0x20 && (i0.a as i64) < fn_ty.len1 && (i0.a as i64) < 16 && p_slot_map[i0.a] >= 0 {
                    p_idx = i0.a as i64;
                    let i1 = m.insns[bp + 1];
                    if i1.opcode == 0x45 && bp + 2 < bend && m.insns[bp + 2].opcode == 0x04 {
                        c_kind = 3;
                        if_ip = bp + 2;
                    } else if i1.opcode == 0x41 && bp + 3 < bend
                        && m.insns[bp + 2].opcode >= 0x46 && m.insns[bp + 2].opcode <= 0x4F
                        && m.insns[bp + 3].opcode == 0x04 {
                        c_kind = 2;
                        c_lo = i1.a;
                        c_cc = INTEGER_CC[(m.insns[bp + 2].opcode - 0x46) as i64];
                        if_ip = bp + 3;
                    } else if i1.opcode == 0x41 && bp + 5 < bend
                        && (m.insns[bp + 2].opcode == 0x6B || m.insns[bp + 2].opcode == 0x6A)
                        && m.insns[bp + 3].opcode == 0x41
                        && (m.insns[bp + 4].opcode == 0x4D || m.insns[bp + 4].opcode == 0x49)
                        && m.insns[bp + 5].opcode == 0x04 {
                        let lo_v: u32 = if m.insns[bp + 2].opcode == 0x6B { i1.a } else { (0 as u32) - i1.a };
                        let sp_raw = m.insns[bp + 3].a;
                        let is_lt = m.insns[bp + 4].opcode == 0x49;
                        if (!is_lt || sp_raw > 0) {
                            let sp_inc: u32 = if is_lt { sp_raw - 1 } else { sp_raw };
                            if (lo_v as u64) + (sp_inc as u64) <= 0xFFFFFFFF {
                                c_kind = 1;
                                c_lo = lo_v;
                                c_span = sp_inc;
                                if_ip = bp + 5;
                            }
                        }
                    }
                }
                if c_kind == 0 || if_ip < 0 { break; }
                let ins_if = m.insns[if_ip];
                if (ins_if.u64_val as! i64) != -64 { break; }
                // Verify body is strictly `local.get 0..n-1; (return_call T | call T; return); end`.
                let n = fn_ty.len1;
                if if_ip + 1 + n + 2 > bend { break; }
                var id_ok = true;
                for k in 0..n {
                    let gk = m.insns[if_ip + 1 + k];
                    if gk.opcode != 0x20 || (gk.a as i64) != k { id_ok = false; break; }
                }
                if !id_ok { break; }
                let call_ins = m.insns[if_ip + 1 + n];
                var next_bp: i64 = -1;
                if call_ins.opcode == 0x12 && m.insns[if_ip + 1 + n + 1].opcode == 0x0B {
                    next_bp = if_ip + 1 + n + 2;
                } else if call_ins.opcode == 0x10 && if_ip + 1 + n + 2 < bend
                    && m.insns[if_ip + 1 + n + 1].opcode == 0x0F
                    && m.insns[if_ip + 1 + n + 2].opcode == 0x0B {
                    next_bp = if_ip + 1 + n + 3;
                } else {
                    break;
                }
                let t_fidx = call_ins.a as i64;
                if t_fidx < (m.imported_funcs as i64) || t_fidx >= fast_lbls.len || fast_lbls[t_fidx] < 0 { break; }
                if a.exceptions && self_needs_r11_zero && (t_fidx >= a.can_throw.len || (!a.can_throw[t_fidx] && !a.tail_target[t_fidx])) { break; }
                let t_ty = m.subtypes[m.functions[t_fidx - (m.imported_funcs as i64)]];
                if t_ty.len1 != fn_ty.len1 || t_ty.len2 != fn_ty.len2 { break; }
                var sig_ok = true;
                for k in 0..fn_ty.len1 {
                    if m.val_types[t_ty.start1 + k].kind != m.val_types[fn_ty.start1 + k].kind { sig_ok = false; break; }
                }
                for k in 0..fn_ty.len2 {
                    if m.val_types[t_ty.start2 + k].kind != m.val_types[fn_ty.start2 + k].kind { sig_ok = false; break; }
                }
                if !sig_ok { break; }
                // Emit zero-frame, zero-callee-save, zero-scratch-clobber guard -> direct tail jcc!
                let reg_p = VS_FAST_ARGS[p_slot_map[p_idx] as i64];
                let t_lbl = fast_lbls[t_fidx];
                if c_kind == 3 {
                    x64_test_rr(a, false, reg_p, reg_p);
                    x64_jcc(a, CC_E, t_lbl);
                } else if c_kind == 2 {
                    if c_lo == 0 && (c_cc == CC_E || c_cc == CC_NE) {
                        x64_test_rr(a, false, reg_p, reg_p);
                    } else {
                        x64_cmp_ri(a, false, reg_p, c_lo as! i32);
                    }
                    x64_jcc(a, c_cc, t_lbl);
                } else {
                    if c_lo == 0 {
                        x64_cmp_ri(a, false, reg_p, c_span as! i32);
                        x64_jcc(a, CC_BE, t_lbl);
                    } else if n_s_p <= 3 && c_lo <= 0x7FFFFFFF {
                        x64_lea_disp_w(a, false, RAX, reg_p, (0 - (c_lo as i64)) as! i32);
                        x64_cmp_ri(a, false, RAX, c_span as! i32);
                        x64_jcc(a, CC_BE, t_lbl);
                    } else {
                        let miss = x64_new_label(a);
                        x64_cmp_ri(a, false, reg_p, c_lo as! i32);
                        x64_jcc(a, CC_B, miss);
                        x64_cmp_ri(a, false, reg_p, (c_lo + c_span) as! i32);
                        x64_jcc(a, CC_BE, t_lbl);
                        x64_bind(a, miss);
                    }
                }
                bp = next_bp;
                prologue_skip_ip = bp;
            }
        }
    }
    let alloc_bytes = frame_bytes + save_bytes + sparse_bytes;
    let sparse_slot_base: i32 = 0 - (frame_bytes + save_bytes + 8);
    if frameless {
        let v_fl = vs;
        if v_fl {
            for r in v_fl.saved_regs { x64_push(a, r); }
        }
        a.last_push_end = -1;
        a.vec.end = -1;
    } else if push_frame {
        x64_push(a, RBP);
        x64_mov_rr(a, true, RBP, RSP);
        let v_pf = vs;
        if v_pf {
            for r in v_pf.saved_regs { x64_push(a, r); }
        }
        a.last_push_end = -1;
        a.vec.end = -1;
    } else {
        // Prologue: save RBP, set RBP = RSP, allocate local slots + callee-saved reg slots
        x64_push(a, RBP);
        x64_mov_rr(a, true, RBP, RSP);
        if alloc_bytes > 0 {
            x64_reserve_stack(a,alloc_bytes,a.windows_abi);
        }
        if save_bytes > 0 {
            let v_save = vs;
            if v_save {
                if v_save.local_disp.len == 0 { v_save.save_base_disp = 0 - (frame_bytes + 8); }
                vs_emit_save_callee(a, v_save);
            }
        }
    }
    // Caller and local slots have the same ordering, including vector halves.
    // Expanded leaves save the caller's frame pointer but have no return PC.
    let no_return_pc = inline_body || a.store_finish >= 0;
    let arg_base: i32 = if no_return_pc { 8 } else { 16 };
    let v_pro = vs;
    if v_pro && vs_active && v_pro.local_disp.len > 0 && !inline_body && a.store_finish < 0 {
        // Arguments that arrive on the stack stay there. The callee owns them
        // until it writes results or tail call arguments over them, and by
        // then every value it still needs has left its local.
        var scalars: i64 = 0;
        for i in 0..fn_ty.len1 { if offsets[i + 1] - offsets[i] == 8 { scalars += 1; } }
        var si: i64 = 0;
        for i in 0..fn_ty.len1 {
            if fast_ret_kind == 0 {
                v_pro.local_disp[i] = arg_base + incoming - offsets[i + 1];
            } else if offsets[i + 1] - offsets[i] == 8 {
                if si >= 5 { v_pro.local_disp[i] = (16 + (scalars - 1 - si) * 8) as! i32; }
                si += 1;
            }
        }
    }
    if v_pro && vs_active {
        if fast_ret_kind != 0 {
            var total_s: i64 = 0;
            for i in 0..fn_ty.len1 {
                if offsets[i + 1] - offsets[i] == 8 { total_s += 1; }
            }
            let extra_s = if total_s > 5 { total_s - 5 } else { 0 };
            var si: i64 = 0;
            var vi: i64 = 0;
            var p_rdi_src: i8 = -1;
            var p_rdi_idx: i64 = -1;
            var p_r11_src: i8 = -1;
            var p_r11_idx: i64 = -1;
            for i in 0..fn_ty.len1 {
                let dst_disp = vs_ldisp(v_pro, offsets, i as u32);
                if offsets[i + 1] - offsets[i] == 16 {
                    let arg_x = vi as! u8;
                    vi += 1;
                    if !a.native_gc && a.collect < 0 && !v_pro.param_used[i] { continue; }
                    let xr = v_pro.vlocal_reg[i];
                    if xr >= 0 {
                        x64_sse_op(a, 0x66, 0x6F, xr as! u8, arg_x);
                    } else {
                        x64_movdqu_mr(a, RBP, dst_disp, arg_x);
                    }
                } else {
                    if si < 5 {
                        let arg_r = VS_FAST_ARGS[si];
                        if a.native_gc || a.collect >= 0 || v_pro.param_used[i] {
                            let flr = if i < v_pro.flocal_reg.len { v_pro.flocal_reg[i] } else { -1 };
                            if flr >= 0 {
                                if v_pro.flocal_is64[i] { x64_movq_xmm_gpr(a, flr as! u8, arg_r); }
                                else { x64_movd_xmm_gpr(a, flr as! u8, arg_r); }
                            } else {
                                let lr = v_pro.local_reg[i];
                                if lr >= 0 {
                                    let r = lr as! u8;
                                    if r == RDI {
                                        p_rdi_src = arg_r as! i8;
                                        p_rdi_idx = i;
                                    } else if r == R11 {
                                        p_r11_src = arg_r as! i8;
                                        p_r11_idx = i;
                                    } else {
                                        let w64_p = !v_pro.local_is_32[i];
                                        if r != arg_r { x64_mov_rr(a, w64_p, r, arg_r); }
                                        if v_pro.param_needs_home[i] {
                                            x64_mov_mr(a, true, RBP, dst_disp, r);
                                        }
                                    }
                                } else {
                                    x64_mov_mr(a, true, RBP, dst_disp, arg_r);
                                }
                            }
                        }
                    }
                    si += 1;
                }
            }
            // Phase 2: materialize any param pinned to RDI or R11 after all incoming arg regs were read.
            if p_rdi_idx >= 0 && p_r11_idx >= 0 && (p_rdi_src as! u8) == R11 && (p_r11_src as! u8) == RDI {
                x64_xchg_rr(a, RDI, R11);
                if v_pro.local_is_32[p_rdi_idx] { x64_mov_rr(a, false, RDI, RDI); }
                if v_pro.local_is_32[p_r11_idx] { x64_mov_rr(a, false, R11, R11); }
            } else if p_rdi_idx >= 0 && (p_rdi_src as! u8) == R11 {
                let w64_r = !v_pro.local_is_32[p_rdi_idx];
                x64_mov_rr(a, w64_r, RDI, R11);
                if p_r11_idx >= 0 {
                    let s11 = p_r11_src as! u8;
                    let w64_11 = !v_pro.local_is_32[p_r11_idx];
                    if s11 != R11 { x64_mov_rr(a, w64_11, R11, s11); }
                }
            } else {
                if p_r11_idx >= 0 {
                    let s11 = p_r11_src as! u8;
                    let w64_11 = !v_pro.local_is_32[p_r11_idx];
                    if s11 != R11 { x64_mov_rr(a, w64_11, R11, s11); }
                }
                if p_rdi_idx >= 0 {
                    let sdi = p_rdi_src as! u8;
                    let w64_di = !v_pro.local_is_32[p_rdi_idx];
                    if sdi != RDI { x64_mov_rr(a, w64_di, RDI, sdi); }
                }
            }
            if p_rdi_idx >= 0 && v_pro.param_needs_home[p_rdi_idx] {
                x64_mov_mr(a, true, RBP, vs_ldisp(v_pro, offsets, p_rdi_idx as u32), RDI);
            }
            if p_r11_idx >= 0 && v_pro.param_needs_home[p_r11_idx] {
                x64_mov_mr(a, true, RBP, vs_ldisp(v_pro, offsets, p_r11_idx as u32), R11);
            }
            if extra_s > 0 {
                var si2: i64 = 0;
                for i in 0..fn_ty.len1 {
                    if offsets[i + 1] - offsets[i] == 16 { continue; }
                    if si2 >= 5 {
                        if a.native_gc || a.collect >= 0 || v_pro.param_used[i] {
                            let ei = si2 - 5;
                            let src_disp = (16 + (extra_s - 1 - ei) * 8) as! i32;
                            let dst_disp = vs_ldisp(v_pro, offsets, i as u32);
                            let flr = if i < v_pro.flocal_reg.len { v_pro.flocal_reg[i] } else { -1 };
                            if flr >= 0 {
                                if v_pro.flocal_is64[i] { x64_movsd_rm(a, flr as! u8, RBP, src_disp); }
                                else { x64_movss_rm(a, flr as! u8, RBP, src_disp); }
                            } else {
                                let lr = v_pro.local_reg[i];
                                if lr >= 0 {
                                    let r = lr as! u8;
                                    x64_mov_rm(a, !v_pro.local_is_32[i], r, RBP, src_disp);
                                    if v_pro.param_needs_home[i] && dst_disp != src_disp {
                                        x64_mov_mr(a, true, RBP, dst_disp, r);
                                    }
                                } else if dst_disp != src_disp {
                                    x64_mov_rm(a, true, RAX, RBP, src_disp);
                                    x64_mov_mr(a, true, RBP, dst_disp, RAX);
                                }
                            }
                        }
                    }
                    si2 += 1;
                }
            }
        } else {
            for i in 0..fn_ty.len1 {
                if !a.native_gc && a.collect < 0 && !v_pro.param_used[i] { continue; }
                if offsets[i + 1] - offsets[i] == 16 {
                    let xr = v_pro.vlocal_reg[i];
                    if xr >= 0 {
                        x64_movdqu_rm(a, xr as! u8, RBP, arg_base + incoming - offsets[i + 1]);
                    } else {
                        let d0 = offsets[i] + 8;
                        let d1 = offsets[i + 1];
                        let hd1 = vs_ldisp(v_pro, offsets, i as u32);
                        if hd1 == arg_base + incoming - d1 { continue; }
                        x64_mov_rm(a, true, RAX, RBP, arg_base + incoming - d0);
                        x64_mov_mr(a, true, RBP, hd1 + 8, RAX);
                        x64_mov_rm(a, true, RAX, RBP, arg_base + incoming - d1);
                        x64_mov_mr(a, true, RBP, hd1, RAX);
                    }
                } else {
                    let src_disp = arg_base + incoming - offsets[i + 1];
                    let dst_disp = vs_ldisp(v_pro, offsets, i as u32);
                    let flr = if i < v_pro.flocal_reg.len { v_pro.flocal_reg[i] } else { -1 };
                    if flr >= 0 {
                        if v_pro.flocal_is64[i] { x64_movsd_rm(a, flr as! u8, RBP, src_disp); }
                        else { x64_movss_rm(a, flr as! u8, RBP, src_disp); }
                    } else {
                        let lr = v_pro.local_reg[i];
                        if lr >= 0 {
                            let r = lr as! u8;
                            x64_mov_rm(a, !v_pro.local_is_32[i], r, RBP, src_disp);
                            if v_pro.param_needs_home[i] && dst_disp != src_disp {
                                x64_mov_mr(a, true, RBP, dst_disp, r);
                            }
                        } else if dst_disp != src_disp {
                            x64_mov_rm(a, true, RAX, RBP, src_disp);
                            x64_mov_mr(a, true, RBP, dst_disp, RAX);
                        }
                    }
                }
            }
        }
        var zeroed_rax = false;
        for i in fn_ty.len1..total_locs {
            if !a.native_gc && a.collect < 0 && !v_pro.local_needs_zero[i] { continue; }
            let flr = if i < v_pro.flocal_reg.len { v_pro.flocal_reg[i] } else { -1 };
            let lr = v_pro.local_reg[i];
            let xr = v_pro.vlocal_reg[i];
            if flr >= 0 {
                x64_sse_op(a, 0x66, 0xEF, flr as! u8, flr as! u8);
            } else if lr >= 0 {
                x64_xor_rr(a, false, lr as! u8, lr as! u8);
            } else if xr >= 0 {
                x64_sse_op(a, 0x66, 0xEF, xr as! u8, xr as! u8);
            } else {
                if !zeroed_rax { x64_xor_rr(a, false, RAX, RAX); zeroed_rax = true; }
                let zd = vs_ldisp(v_pro, offsets, i as u32);
                x64_mov_mr(a, true, RBP, zd, RAX);
                if offsets[i + 1] - offsets[i] == 16 {
                    x64_mov_mr(a, true, RBP, zd + 8, RAX);
                }
            }
        }
        // Seed GP scratch cache with unpinned fast-ABI scalar params still live in their arg regs!
        if fast_ret_kind != 0 && !a.windows_abi && !a.native_gc && a.collect < 0 && !store {
            var total_s_c: i64 = 0;
            for i in 0..fn_ty.len1 {
                if offsets[i + 1] - offsets[i] == 8 { total_s_c += 1; }
            }
            let rax_clob = zeroed_rax || total_s_c > 5;
            var si_c: i64 = 0;
            for i in 0..fn_ty.len1 {
                if offsets[i + 1] - offsets[i] == 16 { continue; }
                if si_c < 5 && v_pro.param_used[i] && v_pro.local_reg[i] < 0 && (i >= v_pro.flocal_reg.len || v_pro.flocal_reg[i] < 0) {
                    let arg_r = VS_FAST_ARGS[si_c];
                    if !(arg_r == RAX && rax_clob) && (v_pro.pinned_mask & vs_reg_bit(arg_r)) == 0 {
                        vs_gpcache_set(a, v_pro, offsets, arg_r, i as u32);
                    }
                }
                si_c += 1;
            }
        }
    } else {
        for i in 0..(param_bytes / 8) {
            let src_disp = arg_base + incoming - ((i + 1) * 8) as i32;
            let dst_disp = (0 - (i + 1) * 8) as! i32;
            x64_mov_rm(a, true, RAX, RBP, src_disp);
            x64_mov_mr(a, true, RBP, dst_disp, RAX);
        }
        // Zero-initialize declared locals
        if body.locals_len > 0 {
            x64_xor_rr(a, false, RAX, RAX);
            for i in (param_bytes / 8)..(frame_bytes / 8) {
                let dst_disp = (0 - (i + 1) * 8) as! i32;
                x64_mov_mr(a, true, RBP, dst_disp, RAX);
            }
        }
    }

    if controls { x64_reserve_stack(a,control_bytes as i32,a.windows_abi); }
    let native_slot = -frame_bytes-(control_bytes as i32)-24;
    native_gc_enter(a,native_slot,local_roots);
    let epilogue_lbl = x64_new_label(a);
    let fast_epilogue_lbl = if fast_ret_kind >= 2 { x64_new_label(a) } else { epilogue_lbl };
    let fast_ret_i32 = fast_ret_kind == 2 && fn_ty.len2 == 1 && m.val_types[fn_ty.start2].kind == wtype::ValKind.I32;
    let v_fep = vs;
    if v_fep && vs_active {
        v_fep.fast_ret_kind = fast_ret_kind;
        v_fep.fast_ret_i32 = fast_ret_i32;
        v_fep.fast_epilogue_lbl = fast_epilogue_lbl;
    }
    let unwind = if a.exceptions { x64_new_label(a) } else { -1 };
    var handler = unwind;
    var blocks: X64Block[>..<] = [];
    blocks.push(X64Block {
        opcode: 0x00,
        start_lbl: fn_lbl,
        else_lbl: -1,
        end_lbl: epilogue_lbl,
        arity: fn_ty.len2,
        is_loop: false,
    });

    let cold = store && a.cold.len != 0 && a.cold[body_idx] != 0;
    let outline = store && a.optimize_store && a.collect_nested >= 0 &&
        (cold || many_fixed_sites(m,body_idx,if a.compact_store { 2 } else { 8 }));
    var skip_until: i64 = prologue_skip_ip;
    var last_guard: i64 = -1;
    var fuel_map = wdec::RootMap { -1,0,0,0 };
    var hr = HrPlan {};
    var hr_active = false;
    var hr_base: i64 = 0;
    var hr_end_ip: i64 = 0;
    var hr_fallback: i64 = -1;
    var hr_done_ip: i64 = -1;
    var sw_active = false;
    var sw_cur: i64 = 0;
    var sw_after_lbl: i64 = -1;
    var sw_vals: u32[>..] = [];
    var sw_starts: i64[>..] = [];
    var sw_ends: i64[>..] = [];
    var sw_terms: bool[>..] = [];
    var sw_lbls: i64[>..] = [];
    var sw_order: i64[>..] = [];
    var heap_sort_done_ip: i64 = -1;
    var heap_sort_done_lbl: i64 = -1;
    var unroll_start_ip: i64 = -1;
    var unroll_latch_ip: i64 = -1;
    var unroll_rem: i64 = 0;
    var sums = FloatSums {};
    var pins = LoopPins {};
    var sparse_active: ActiveSparseLoop[>..] = [];
    var saved_blocks: u8[>..] = [];
    let use_saved_map = controls && !store && !a.native_gc && steps.len == 0;
    if use_saved_map {
        x64_mark_saved_blocks(m, body, saved_blocks, !body.needs_stack_restore);
        let v_sb = vs;
        if v_sb && vs_active { v_sb.saved_blocks.append(saved_blocks); }
    }
    var vs_ctx = VsStepCtx {
        ins_end: body.insns_start + body.insns_len,
        offsets: offsets,
        traps: traps,
        memory: 0,
        memory64: primary64,
        extra_off: 0,
        spectre: spectre,
        vector_globals: vector_globals,
        cc_table: INTEGER_CC,
        guard_funcs: guard_funcs,
        func_lbls: func_lbls,
        fast_lbls: fast_lbls,
        library_stack_trap: library_stack_trap,
        handler: handler,
    };
    let count = if steps.len == 0 { body.insns_len } else { steps.len };
    let body_end_ip = body.insns_start + body.insns_len;
    let fast_vs_base = vs_active && steps.len == 0 && !recording && fuel_trap < 0
        && a.native_collect < 0 && sparse_set.plans.len == 0 && !store && m.memories.len <= 1;
    let fast_stop_block = optimize && a.isa >= 3 && !spectre && !controls
        && !a.recording_layout && !a.outlining && !debug_info && !inline_body
        && !primary64 && m.imported_memories == 0 && !first_memory.shared && !a.windows_abi;
    let fast_stop_sw = !a.baseline && !a.recording_layout && !a.splitting && !a.outlining && !debug_info;
    let fast_stop_hs = !a.streaming && optimize && !spectre && !controls
        && !a.recording_layout && !a.outlining && !debug_info && !inline_body
        && !primary64 && m.imported_memories == 0 && !first_memory.shared && !a.windows_abi;
    let fast_stop_float = optimize && library_stack_trap >= 0 && !controls && !spectre && !a.windows_abi;
    let fast_ctrl_base = !a.recording_layout && !a.exceptions && a.collect < 0
        && a.native_collect < 0 && library_stack_trap < 0 && !controls && !store;
    // Long runs of arithmetic get their own register allocation.
    var straight = Straight {};
    let v_run = vs;
    if v_run && optimize && vs_active && steps.len == 0 && !recording && !store && !controls && !spectre && !inline_body && !debug_info
        && !frameless && !push_frame && fuel_trap < 0 && !a.small && !a.baseline && !a.windows_abi && !a.recording_layout
        && !a.outlining && !a.splitting && !a.native_gc && a.collect < 0 && !v_run.save_heights {
        straight_plan(straight, m, body.insns_start, body_end_ip, offsets.len - 1);
        v_run.straight_ip = straight_next(straight, body.insns_start);
    }
    var step: i64 = 0;
    while step < count {
        let cur_step = step;
        step += 1;
        let ip = if steps.len == 0 { body.insns_start+cur_step } else { steps[cur_step] };
        if ip == heap_sort_done_ip {
            x64_bind(a, heap_sort_done_lbl);
            let v_hs = vs;
            if v_hs && vs_active {
                vs_gpcache_clear(v_hs);
                vs_vcache_clear(v_hs);
                vs_bound_reset_all(v_hs);
            }
            heap_sort_done_ip = -1;
            heap_sort_done_lbl = -1;
        }
        if ip < skip_until { continue; }
        var fr_step_failed = false;
        if fast_vs_base && !hr_active && !sw_active && heap_sort_done_ip < 0 && unroll_rem == 0 && !sums.fast_active {
            let v_fr = vs;
            if v_fr {
                var fr_end = body_end_ip;
                if ip < v_fr.reuse.clear_ip && v_fr.reuse.clear_ip < fr_end { fr_end = v_fr.reuse.clear_ip; }
                v_fr.in_hr = false;
                vs_ctx.ins_end = fr_end;
                vs_ctx.memory = 0;
                vs_ctx.memory64 = primary64;
                vs_ctx.extra_off = 0;
                vs_ctx.handler = handler;
                vs_ctx.fast_ctrl = fast_ctrl_base && pins.end < 0 && !v_fr.save_heights && fr_end == body_end_ip;
                let end_ip, failed = vs_step_fast_run(a, v_fr, m, ip, blocks, vs_ctx, cold_stubs,
                    fast_stop_block && !v_fr.save_heights,
                    fast_stop_sw,
                    fast_stop_hs && !v_fr.save_heights,
                    fast_stop_float && !v_fr.save_heights);
                vs_ctx.fast_ctrl = false;
                if end_ip > ip {
                    step = end_ip - body.insns_start;
                    continue;
                }
                fr_step_failed = failed;
            }
        }
        if sparse_active.len > 0 && ip == sparse_set.plans[sparse_active[sparse_active.len - 1].plan_idx].body_end {
            let v_sp = vs;
            if v_sp {
                skip_until = sparse_emit_latch(a, v_sp, offsets, sparse_set, blocks, sparse_active);
                continue;
            }
        }
        if !hr_active && sparse_set.plans.len > 0 && m.insns[ip].opcode == 0x02 {
            let sp_idx = sparse_find_plan(sparse_set, ip);
            if sp_idx >= 0 {
                let v_sp = vs;
                if v_sp {
                    skip_until = sparse_emit_enter(a, v_sp, offsets, sparse_set, sp_idx,
                        sparse_slot_base, sparse_active.len as! i32, traps, blocks, sparse_active);
                    continue;
                }
            }
        }
        if !hr_active && ip != hr_done_ip && vs_active && steps.len == 0 && !spectre && !store && !recording && !controls && roles.len > 1 && m.insns[ip].opcode == 0x03 {
            let v_hr = vs;
            if v_hr && hr_load_pre_plan(a.pre_hr_words, body_idx, ip, hr) && (hr.is_counted || hr.is_direct_limit || hr.head_cond_start >= 0) {
                var span_offs: i32[>..] = [];
                var span_ok = true;
                for sp in hr.spans {
                    let eo = x64_extra_offset(a, sp.key);
                    if eo == 0 { span_ok = false; break; }
                    span_offs.push(eo);
                }
                if span_ok {
                    vs_flush(a, v_hr, offsets, true);
                    vs_vcache_clear(v_hr);
                    vs_gpcache_clear(v_hr);
                    vs_bound_reset_all(v_hr);
                    hr_fallback = x64_new_label(a);
                    vs_emit_hr_entry_check(a, v_hr, offsets, hr, span_offs, hr_fallback);
                    hr_active = true;
                    hr_base = ip;
                    hr_end_ip = ip + hr.end;
                    hr_done_ip = ip;
                }
            }
        }
        if pins.end < 0 && !hr_active && optimize && m.insns[ip].opcode == 0x03 && frame_bytes == total_locs * 8 {
            let v_lp = vs;
            let shared_lp = v_lp && (v_lp.has_shared_regs || v_lp.frameless || v_lp.push_frame || v_lp.flocal_pinned_mask != 0
                || a.free_r13_r14 || a.free_r13 || (v_lp.pinned_mask & (vs_reg_bit(R13) | vs_reg_bit(RDI) | vs_reg_bit(R11))) != 0);
            if !shared_lp {
                if v_lp && vs_active { vs_flush(a, v_lp, offsets); }
                let code_mark = a.code.len;
                if v_lp && vs_active {
                    if v_lp.pinned_mask != 0 { vs_spill_caller(a, v_lp, offsets, true); }
                    x64_push(a, R8); x64_push(a, R9); x64_push(a, R10);
                }
                let packed: const i32[:] = if v_lp && vs_active { v_lp.local_disp[..] } else { offsets[..0] };
                skip_until = x64_try_counted_loop(a, m, ip, body.insns_start + body.insns_len, packed);
                if skip_until > ip {
                    if v_lp && vs_active {
                        x64_pop(a, R10); x64_pop(a, R9); x64_pop(a, R8);
                        if v_lp.pinned_mask != 0 { vs_reload_caller(a, v_lp, offsets, true); }
                        vs_bound_reset_all(v_lp);
                        vs_vcache_clear(v_lp);
                        vs_gpcache_clear(v_lp);
                    }
                    continue;
                }
                if vs_active { a.last_push_end = -1; a.vec.end = -1; a.code.resize(code_mark, 0); }
            }
        }
        if count_heads.len != 0 && count_heads[cur_step] { x64_count_block(a, ip); }
        var ins = m.insns[ip];
        if steps.len > 0 && ins.opcode == 0x0d && cur_step+1 < steps.len && steps[cur_step+1] != ip+1 { ins.opcode = 0x1a; }
        let fixed = fuel_trap >= 0 && ins.opcode == 0x11 && ip < a.fixed_calls.len && a.fixed_calls[ip] >= 0;
        if fixed {
            ins.opcode = 0x10;
            ins.a = a.fixed_calls[ip] as u32;
        }
        let op = ins.opcode;
        if a.native_collect >= 0 && !native_gc_map(a,m,ip,native_slot) {
            return wtype::err_new(wtype::ErrorKind.ResourceLimit,"missing native GC root map");
        }
        if recording {
            let pg = pgo;
            let fl = flow;
            if pg && fl { profile_control(pg,fl,body_idx,op,ins.a); }
        }
        var call_padding: i32 = 0;
        var replaced: u32 = 0;

        if fuel_trap >= 0 {
            let pc = store_debit(a,costs[ip],fuel_trap,interrupt_exit);
            if pc >= 0 {
                let base = (frame_bytes as u32)+(control_bytes as u32)+8*fuel_map.words;
                let start = a.roots.len;
                for word in m.root_words[fuel_map.start..fuel_map.end] { a.roots.push(8*word); }
                for j in local_roots.len { a.roots.push(base-local_roots[local_roots.len-1-j]); }
                store_safepoint(a,pc,base+8,start);
            }
            // A loop debit follows its header or the initial exit test.
            // Both paths retain the header's operand stack on fallthrough.
            if op == 3 && a.refill >= 0 {
                if a.next_map >= m.root_maps.len || m.root_maps[a.next_map].instruction != ip {
                    return wtype::err_new(wtype::ErrorKind.ResourceLimit,"missing fuel root map");
                }
                fuel_map = m.root_maps[a.next_map];
                a.next_map += 1;
            }
        }

        var memory: u32 = 0;
        var memory64 = primary64;
        var extra_off: i32 = 0;
        if ins.imm_kind == wdec::IMM_MEMARG || ins.imm_kind == wdec::IMM_MEMLANE || op == 0xfc08 {
            memory = ins.b;
        } else if op == 0x3f || op == 0x40 || op == 0xfc0a || op == 0xfc0b {
            memory = ins.a;
        }
        if memory != 0 {
            let mt,_ = wdec::mod_memory_type(m,memory);
            memory64 = mt.index_type == wtype::IndexType.I64;
            if !store { extra_off = x64_extra_offset(a, memory); }
        }
        var vs_reloaded = false;
        var vs_reloaded_xmm = false;
        var check_call_exception = false;
        let v_st = vs;
        if v_st && vs_active && steps.len == 0 {
            // Contiguous switch-chain dispatch: transform `K >= 4` consecutive
            // `if (L == C_i) { body_i } end` tests into a compact binary-search / jump-table dispatch!
            if !a.baseline && !sw_active && !hr_active && sparse_active.len == 0
                && !recording && !a.recording_layout && !a.splitting && !a.outlining && !debug_info
                && !store && a.cold_depth == 0 && v_st.stack.len == 0
                && op == 0x20 && vs_is_sw_cand(v_st.sw_cand_ips, ip)
                && vs_is_scalar_local(offsets, ins.a) && v_st.local_is_32[ins.a]
                && ip + 5 < body.insns_start + body.insns_len
                && m.insns[ip + 1].opcode == 0x41 && m.insns[ip + 2].opcode == 0x46
                && m.insns[ip + 3].opcode == 0x04 && (m.insns[ip + 3].u64_val as! i64) == -64
                && !vs_block_saves_height(v_st, ip + 3) {
                let sw_loc = ins.a;
                let bend_sw = body.insns_start + body.insns_len;
                sw_vals.clear();
                sw_starts.clear();
                sw_ends.clear();
                sw_terms.clear();
                var sp = ip;
                while sp + 4 < bend_sw && sw_vals.len < 256 {
                    let s0 = m.insns[sp];
                    let s1 = m.insns[sp + 1];
                    let s2 = m.insns[sp + 2];
                    let s3 = m.insns[sp + 3];
                    if s0.opcode != 0x20 || s0.a != sw_loc || s1.opcode != 0x41
                        || s2.opcode != 0x46 || s3.opcode != 0x04
                        || (s3.u64_val as! i64) != -64
                        || vs_block_saves_height(v_st, sp + 3) { break; }
                    let cv = s1.a;
                    var dup = false;
                    for ev in sw_vals { if ev == cv { dup = true; break; } }
                    if dup { break; }
                    var d_sw: i64 = 0;
                    var mod_l = false;
                    var has_else_sw = false;
                    var br0_sw = false;
                    var ep_sw: i64 = -1;
                    var q = sp + 4;
                    while q < bend_sw {
                        let qi = m.insns[q];
                        let qop = qi.opcode;
                        if q == heap_sort_done_ip || q == sums.exit_ip { has_else_sw = true; break; }
                        if qop == 0x02 || qop == 0x03 || qop == 0x04 || qop == 0x1F { d_sw += 1; }
                        else if qop == 0x05 { if d_sw == 0 { has_else_sw = true; break; } }
                        else if qop == 0x0B {
                            if d_sw == 0 { ep_sw = q; break; }
                            d_sw -= 1;
                        } else if (qop == 0x21 || qop == 0x22) && qi.a == sw_loc {
                            mod_l = true;
                        } else if qop == 0x0C || qop == 0x0D || qop == 0xD5 || qop == 0xD6
                            || qop == 0xFB18 || qop == 0xFB19 || qop == 0xFB25 || qop == 0xFB26 {
                            if (qi.a as i64) == d_sw { br0_sw = true; }
                        } else if qop == 0x0E {
                            if (qi.b as i64) == d_sw { br0_sw = true; }
                            let npl = wdec::pool_len(qi);
                            for kk in 0..npl {
                                if (m.u32_pool[wdec::pool_start(qi) + kk] as i64) == d_sw { br0_sw = true; break; }
                            }
                        }
                        q += 1;
                    }
                    if ep_sw < 0 || has_else_sw { break; }
                    var is_t = false;
                    if !br0_sw && ep_sw > sp + 4 {
                        let pl = m.insns[ep_sw - 1];
                        let pop = pl.opcode;
                        if pop == 0x00 || pop == 0x08 || pop == 0x0A || pop == 0x0F
                            || pop == 0x12 || pop == 0x13 || pop == 0x15
                            || (pop == 0x0C && pl.a > 0) {
                            is_t = true;
                        }
                    }
                    if mod_l && !is_t { break; }
                    sw_vals.push(cv);
                    sw_starts.push(sp + 4);
                    sw_ends.push(ep_sw);
                    sw_terms.push(is_t);
                    sp = ep_sw + 1;
                }
                if sw_vals.len >= 4 {
                    vs_flush(a, v_st, offsets, true);
                    let slr = v_st.local_reg[sw_loc];
                    let nk = sw_vals.len;
                    sw_after_lbl = x64_new_label(a);
                    sw_lbls.clear();
                    for _ in 0..nk { sw_lbls.push(x64_new_label(a)); }
                    if nk <= 7 {
                        var cmp_r = RAX;
                        if slr >= 0 {
                            cmp_r = slr as! u8;
                        } else {
                            let cr = vs_gpcache_find(v_st, sw_loc);
                            if cr >= 0 { cmp_r = cr as! u8; }
                            else { x64_mov_rm(a, false, RAX, RBP, vs_ldisp(v_st, offsets, sw_loc)); }
                        }
                        vs_gpcache_clear(v_st);
                        vs_vcache_clear(v_st);
                        for k in 0..nk {
                            x64_cmp_ri(a, false, cmp_r, sw_vals[k] as! i32);
                            x64_jcc(a, CC_E, sw_lbls[k]);
                        }
                        x64_jmp(a, sw_after_lbl);
                    } else {
                        if slr >= 0 {
                            x64_mov_rr(a, false, RAX, slr as! u8);
                        } else {
                            let cr = vs_gpcache_find(v_st, sw_loc);
                            if cr >= 0 {
                                if (cr as! u8) != RAX { x64_mov_rr(a, false, RAX, cr as! u8); }
                            } else {
                                x64_mov_rm(a, false, RAX, RBP, vs_ldisp(v_st, offsets, sw_loc));
                            }
                        }
                        vs_gpcache_clear(v_st);
                        vs_vcache_clear(v_st);
                        sw_order.clear();
                        for k in 0..nk { sw_order.push(k); }
                        for i in 1..nk {
                            let key = sw_order[i];
                            let kv = sw_vals[key];
                            var j = i - 1;
                            while j >= 0 && sw_vals[sw_order[j]] > kv {
                                sw_order[j + 1] = sw_order[j];
                                j -= 1;
                            }
                            sw_order[j + 1] = key;
                        }
                        x64_emit_switch_tree(a, sw_vals, sw_lbls, sw_order, 0, nk, sw_after_lbl);
                    }
                    sw_active = true;
                    sw_cur = 0;
                    x64_bind(a, sw_lbls[0]);
                    vs_enter_block(v_st, false);
                    blocks.push(X64Block { opcode: 0x04, start_lbl: -1, else_lbl: -1, end_lbl: sw_after_lbl, arity: 0, is_loop: false, save_height: false, is_switch_case: true, .. });
                    step = sw_starts[0] - body.insns_start;
                    continue;
                }
            }
            if hr_active {
                let rel = ip - hr_base;
                if !hr.is_counted && !hr.is_direct_limit && hr.head_cond_start >= 0 && rel == hr.head_cond_start {
                    vs_emit_hr_head_if(a, v_st, offsets, hr, blocks);
                    skip_until = hr_base + hr.head + 1;
                    continue;
                }
                let gidx = hr_find_guard(hr, rel);
                if gidx >= 0 {
                    if hr.guards[gidx].pops_cond {
                        let c = vs_pop_raw(a, v_st, offsets);
                        if c.kind == VK_REG { vs_free_reg(v_st, c.reg); }
                    }
                    skip_until = hr_base + hr.guards[gidx].end + 1;
                    continue;
                }
                if op == 0x21 && vs_is_scalar_local(offsets, ins.a) && v_st.local_two_use[ins.a] {
                    let gnext = hr_find_guard(hr, rel + 1);
                    if gnext >= 0 && !hr.guards[gnext].pops_cond {
                        let after = hr_base + hr.guards[gnext].end + 1;
                        if after + 1 < hr_end_ip && m.insns[after].opcode == 0x20 && m.insns[after].a != ins.a
                            && m.insns[after + 1].opcode == 0x20 && m.insns[after + 1].a == ins.a {
                            var used_in_g = false;
                            for gk in hr.guards[gnext].start..hr.guards[gnext].end {
                                let gi = m.insns[hr_base + gk];
                                if gi.opcode == 0x20 && gi.a == ins.a { used_in_g = true; break; }
                            }
                            if used_in_g {
                                let val = vs_pop_raw(a, v_st, offsets);
                                let next_a = m.insns[after].a;
                                if vs_is_v128_local(offsets, next_a) {
                                    vs_vpair_materialize_if(a, v_st, offsets, next_a);
                                    v_st.stack.push(VVal { kind: VK_VLOCAL, local_idx: next_a, .. });
                                } else {
                                    v_st.stack.push(VVal { kind: VK_LOCAL, local_idx: next_a, .. });
                                }
                                v_st.stack.push(val);
                                skip_until = after + 2;
                                continue;
                            }
                        }
                    }
                }
                let ridx = hr_find_read(hr, rel);
                if ridx >= 0 {
                    let prev_add = ip > hr_base && m.insns[ip - 1].opcode == 0x6A && v_st.stack.len > 0;
                    var hr_dst_lid: i32 = -1;
                    var hr_tee = false;
                    if ins.opcode == 0xfd00 && ip + 1 < hr_end_ip {
                        let n1 = m.insns[ip + 1];
                        if (n1.opcode == 0x21 || n1.opcode == 0x22)
                            && vs_is_v128_local(offsets, n1.a) && !v_st.local_forward[n1.a]
                            && v_st.vlocal_reg[n1.a] >= 0 && (vs_insn_live(v_st, ip + 1) & IL_DEAD_DEF) == 0 {
                            hr_dst_lid = n1.a as i32;
                            hr_tee = n1.opcode == 0x22;
                        }
                    }
                    vs_emit_hr_load(a, v_st, offsets, ins, x64_extra_offset(a, hr.reads[ridx].memory), memory64, prev_add, hr_dst_lid, hr_tee);
                    if hr_dst_lid >= 0 { skip_until = ip + 2; }
                    continue;
                }
            }
            var vs_end = body.insns_start + body.insns_len;
            if hr_active {
                vs_end = hr_end_ip;
                let g1 = hr_find_guard(hr, ip - hr_base + 1);
                if g1 >= 0 && hr.guards[g1].pops_cond { vs_end = ip + 1; }
            }
            // An outlined then arm must not absorb the cache invalidation
            // at its end. Stop instruction fusion before that boundary.
            if ip < v_st.reuse.clear_ip && v_st.reuse.clear_ip < vs_end { vs_end = v_st.reuse.clear_ip; }
            if unroll_rem > 0 && unroll_latch_ip < vs_end { vs_end = unroll_latch_ip; }
            if unroll_rem > 0 && ip == unroll_latch_ip && v_st && vs_active {
                vs_flush(a, v_st, offsets, true);
                vs_gpcache_clear(v_st);
                vs_vcache_clear(v_st);
                vs_on_end(v_st);
                vs_enter_block(v_st, true, unroll_start_ip - 1);
                unroll_rem -= 1;
                skip_until = -1;
                step = unroll_start_ip - body.insns_start;
                continue;
            }
            v_st.in_hr = hr_active;
            let no_extra_pin = !a.free_r13_r14 && !a.free_r13 && (v_st.pinned_mask & (vs_reg_bit(R13) | vs_reg_bit(RDI) | vs_reg_bit(R11))) == 0;
            if op == 0x20 && !a.streaming && no_extra_pin && heap_sort_done_ip < 0 && optimize && !store && !spectre && !controls && !hr_active &&
                !recording && !a.recording_layout && !a.outlining && !debug_info && !inline_body &&
                !primary64 && m.imported_memories == 0 && !first_memory.shared && fuel_trap < 0 &&
                !a.windows_abi && v_st.stack.len == 0 && v_st.live_mask == 0 && v_st.xmm_live_mask == 0 &&
                v_st.xmm_pinned_mask == 0 && !v_st.save_heights {
                heap_sort_region(a, v_st, m, ip, vs_end, offsets, library_stack_trap >= 0, heap_sort_done_ip, heap_sort_done_lbl);
            }
            if op == 0x02 && no_extra_pin && heap_sort_done_ip < 0 && a.isa >= 3 && optimize && !store && !spectre && !controls && !hr_active &&
                !recording && !a.recording_layout && !a.outlining && !debug_info && !inline_body &&
                !primary64 && m.imported_memories == 0 && !first_memory.shared && fuel_trap < 0 &&
                !a.windows_abi && v_st.stack.len == 0 && v_st.live_mask == 0 && v_st.xmm_live_mask == 0 &&
                v_st.xmm_pinned_mask == 0 && !v_st.save_heights {
                byte_filter_reduce_region(a, v_st, m, ip, vs_end, offsets, heap_sort_done_ip, heap_sort_done_lbl);
            }
            if sums.fast_active && ip == sums.fast_latch_ip && v_st && vs_active {
                vs_flush(a, v_st, offsets, true);
                vs_gpcache_clear(v_st);
                x64_add_ri(a, false, sums.fast_idx_reg, 1);
                x64_cmp_rr(a, false, sums.fast_idx_reg, sums.fast_lim_reg);
                x64_jcc(a, CC_B, sums.fast_loop_lbl);
                x64_jmp(a, sums.fast_exit_lbl);
                x64_bind(a, sums.fast_slow_lbl);
                if !relax || (!a.small && library_stack_trap >= 0) {
                    x64_align16(a);
                    code_start = a.code.len;
                }
                x64_bind(a, blocks[blocks.len - 1].start_lbl);
                sums.fast_active = false;
                sums.unchecked_base = -1;
                sums.loop_checked_reserve = 0;
                sums.checked_reserve = 0;
                sums.cached_call = -1;
                sums.next_ip = -1;
                v_st.inline_budget = sums.fast_saved_budget;
                vs_enter_block(v_st, true, sums.fast_body_ip - 5);
                skip_until = -1;
                step = (sums.fast_body_ip - 4) - body.insns_start;
                continue;
            }
            if ip >= v_st.straight_ip && v_st.stack.len == 0 && (op == 0x20 || op == 0x41 || op == 0x42) {
                let run_end = min(straight.runs[straight.run + 1], vs_end);
                if ip < run_end && !hr_active && !sw_active && pins.end < 0 && !sums.fast_active && heap_sort_done_ip < 0
                    && v_st.live_mask == 0 && v_st.vpair_loc < 0 && v_st.reuse.repeat_ip < ip {
                    let next = x64_straight(a, v_st, straight, m, body_idx, ip, run_end, offsets);
                    v_st.straight_ip = straight_next(straight, if next > ip { next } else { run_end });
                    if next > ip { vs_cmp_clear_active(v_st); skip_until = next; continue; }
                } else { v_st.straight_ip = straight_next(straight, ip + 1); }
            }
            if optimize && (op == 0x20 || op == 0x2B) && library_stack_trap >= 0 && fuel_trap < 0 && !controls && !spectre && !hr_active &&
                !recording && !a.windows_abi && blocks.len > 0 && blocks[blocks.len-1].is_loop &&
                v_st.live_mask == 0 && v_st.xmm_live_mask == 0 &&
                v_st.xmm_pinned_mask == 0 && !v_st.save_heights {
                var next = ip;
                if op == 0x20 && v_st.stack.len == 0 {
                    next = x64_float_expr(a, v_st, m, body_idx, ip, vs_end, offsets, library_stack_trap, sums);
                } else if op == 0x2B && memory == 0 {
                    next = x64_float_fields(a, v_st, m, body_idx, ip, vs_end, offsets, library_stack_trap, traps.bounds, memory64, sums);
                }
                if next > ip { vs_cmp_clear_active(v_st); skip_until = next; continue; }
            }
            if !fr_step_failed {
                vs_ctx.ins_end = vs_end;
                vs_ctx.memory = memory;
                vs_ctx.memory64 = memory64;
                vs_ctx.extra_off = extra_off;
                vs_ctx.handler = handler;
                let handled, next_ip = vs_step(a, v_st, m, ip, blocks, vs_ctx, cold_stubs);
                if handled {
                    if next_ip > ip + 1 { skip_until = next_ip; }
                    continue;
                }
            }
            if op == 0x02 || op == 0x03 || op == 0x04 || op == 0x0C || op == 0x0D || op == 0x0E
                || op == 0x1F || op == 0x0B || op == 0xD5 || op == 0xD6
                || op == 0xFB18 || op == 0xFB19 || op == 0xFB25 || op == 0xFB26 {
                vs_seal_block_dom(v_st, blocks);
            }
            if op == 0x02 && !controls && !v_st.save_heights {
                if v_st.vpair_loc >= 0 { vs_vpair_materialize(a, v_st, offsets); }
                if v_st.stack.len > 0 { vs_spill_prefix(a, v_st, offsets, v_st.stack.len); }
            } else {
                let is_gf = op == 0x10 && (ins.a as i64) < guard_funcs.len && guard_funcs[ins.a].global_idx >= 0;
                let flush_cf = !is_gf && (op == 0x03 || op == 0x04 || op == 0x05 || op == 0x0B
                    || op == 0x0C || op == 0x0D || op == 0x0E || op == 0x10 || op == 0x11 || op == 0x1F || op == 0x08 || op == 0x0A);
                vs_flush(a, v_st, offsets, flush_cf);
                vs_gpcache_clear(v_st);
            }
            let dead_after_call = !a.exceptions && handler < 0 && (op == 0x10 || op == 0x11)
                && ip + 1 < vs_end
                && (m.insns[ip + 1].opcode == 0x00 || m.insns[ip + 1].opcode == 0x0F
                    || (m.insns[ip + 1].opcode == 0x0B && blocks.len == 1));
            if v_st.pinned_locals.len > 0 && !dead_after_call && vs_clobbers(ins, m.imported_funcs, v_st.callee_saved_calls, !store, v_st.indirect_safe, a.isa) {
                vs_spill_caller(a, v_st, offsets, false);
                vs_reloaded = true;
            }
            if vs_clobbers_xmm(ins, a.isa) {
                vs_vcache_clear(v_st);
                if (v_st.pinned_vlocals.len > 0 || v_st.pinned_flocals.len > 0) && !dead_after_call {
                    vs_spill_xmm_caller(a, v_st, offsets, ip);
                    vs_reloaded_xmm = true;
                }
            }
            if op == 0x21 || op == 0x22 {
                vs_bound_kill(v_st, ins.a);
                vs_vcache_kill(v_st, ins.a);
            }
        }
        if memory != 0 {
            if store { store_select_memory(a,memory); }
            else {
                x64_mov_rm(a,true,R12,R15,extra_off);
                x64_mov_rm(a,true,R13,R15,extra_off+8);
            }
        } else if store && first_memory.shared && (ins.imm_kind == wdec::IMM_MEMARG ||
            ins.imm_kind == wdec::IMM_MEMLANE || op == 0x3f || op == 0xfc08 || op == 0xfc0a || op == 0xfc0b) {
            // A different Store may grow the memory while we are running.
            store_mem_regs(a);
        }
        let save_slot = -alloc_bytes - (blocks.len * 8) as i32;
        var arity: i64 = 0;
        var params: i64 = 0;
        if controls && ((op >= 2 && op <= 4) || op == 0x1f) {
            let bt = ins.u64_val as! i64;
            if ins.imm_kind == wdec::IMM_BLOCK_TYPE || (op == 0x1f && ins.aux == 1) || bt < 0 {
                if bt != -64 { arity = if bt == -5 { 2 } else { 1 }; }
            } else {
                let ty = m.subtypes[bt];
                params = x64_value_slots(m,ty.start1,ty.len1);
                arity = x64_value_slots(m,ty.start2,ty.len2);
            }
        }
        if op == 0x00 {
            x64_jmp(a, traps.unreachable);
        } else if op >= 0xfe00 && op <= 0xfe4e {
            store_atomic(a,m,ins,memory64,traps.bounds,traps.unaligned,traps.unreachable,spectre,store);
        } else if op >= 0xfa00 && op <= 0xfa13 {
            vec_relaxed(a,ins);
        } else if op >= 0xfd00 && op <= 0xfdff {
            if !x64_vector(a, ins, memory64, trap_lbl,spectre) {
                return wtype::err_new(wtype::ErrorKind.DisabledFeature, "unsupported x64 SIMD operation");
            }
        } else if op == 0x01 {
            // nop
        } else if op >= 0xe0 && op <= 0xe6 {
            if !store || a.cont_op < 0 {
                return wtype::err_new(wtype::ErrorKind.DisabledFeature,"stack switching requires a Store");
            }
            var targets: i64[>..] = [];
            if op >= 0xe3 && op <= 0xe5 {
                for h in m.resume_handlers[wdec::pool_start(ins)..wdec::pool_start(ins)+wdec::pool_len(ins)] {
                    if h.is_switch { targets.push(-1); continue; }
                    let target = blocks[blocks.len-1-(h.label as i64)];
                    targets.push(if target.is_loop { target.start_lbl } else { target.end_lbl });
                }
            }
            call_padding = store_cont_call(a,m,ins,targets,handler,interrupt_exit,store_stack_trap);
        } else if store && (op == 8 || op == 10) {
            store_throw(a,m,ins,traps.bad_call,alloc_fail,handler);
        } else if op == 8 || op == 10 {
            x64_native_throw(a,m,ins,handler,traps.bad_call);
        } else if op == 0x1f {
            let sl = x64_new_label(a);
            let el = x64_new_label(a);
            let outer = handler;
            let save_h = !use_saved_map || saved_blocks[ip - body.insns_start] != 0;
            if controls && save_h { store_save_height(a,save_slot,params); }
            if a.exceptions && wdec::pool_len(ins) > 0 {
                x64_jmp(a,sl);
                handler = x64_new_label(a);
                x64_bind(a,handler);
                for i in wdec::pool_start(ins)..wdec::pool_start(ins)+wdec::pool_len(ins) {
                    let c = m.catches[i];
                    let target = blocks[blocks.len-1-(c.label as i64)];
                    let dest = if target.is_loop { target.start_lbl } else { target.end_lbl };
                    if store { store_catch(a,m,c,save_slot,dest,spectre); }
                    else { x64_native_catch(a,m,c,save_slot,dest,spectre,traps.bad_call); }
                    if !c.has_tag { break; }
                }
                x64_jmp(a,outer);
            }
            x64_bind(a,sl);
            if v_st && vs_active { vs_enter_block(v_st, true); }
            blocks.push(X64Block { opcode: op, start_lbl: sl, end_lbl: el, arity: arity, save_height: save_h, outer_handler: outer, .. });
        } else if op == 0x02 || op == 0x03 {
            let sl = x64_new_label(a);
            let el = x64_new_label(a);
            let save_h = !use_saved_map || saved_blocks[ip - body.insns_start] != 0;
            if controls && save_h { store_save_height(a,save_slot,params); }
            if pins.end < 0 && optimize && op == 3 && library_stack_trap >= 0 && !spectre && !controls && !hr_active &&
                !recording && !a.recording_layout && !a.outlining && !debug_info && !inline_body &&
                steps.len == 0 && v_st && vs_active && v_st.callee_saved_calls {
                vs_plan_checked_loop(a,v_st.reuse,m.insns[ip..body.insns_start+body.insns_len],ip);
                if !a.windows_abi && !v_st.save_heights && v_st.xmm_pinned_mask == 0 &&
                    v_st.stack.len == 0 && sparse_active.len == 0 && fuel_trap < 0 {
                    let outer_end = if blocks.len > 0 && blocks[blocks.len - 1].opcode == 2 { blocks[blocks.len - 1].end_lbl } else { -1 };
                    float_sums_enter(a, v_st, m, body_idx, ip, offsets, vector_globals, outer_end, library_stack_trap, primary64, sums);
                }
            }
            if pins.end < 0 && op == 3 && optimize && !store && !spectre && !controls && !hr_active &&
                !recording && !a.recording_layout && !a.outlining && !debug_info && !inline_body &&
                m.memories.len > 0 && m.imported_memories == 0 && !first_memory.shared && steps.len == 0 && v_st && vs_active &&
                a.isa >= 3 && !a.windows_abi && !a.small && fuel_trap < 0 &&
                (a.free_r13_r14 || a.free_r13 || (v_st.pinned_mask & vs_reg_bit(R13)) == 0) &&
                (v_st.pinned_mask & vs_reg_bit(R15)) == 0 &&
                v_st.stack.len == 0 && v_st.live_mask == 0 && v_st.xmm_live_mask == 0 && sums.count == 0 {
                vs_vcache_flush(a, v_st, offsets, true);
                vs_gpcache_flush(a, v_st, offsets, true);
                let rest_pre = m.insns[ip..body.insns_start+body.insns_len];
                x64_vec_loop(a, v_st, offsets, m, body_idx, rest_pre, primary64, el);
            }
            if pins.end < 0 && op == 3 && optimize && !store && !spectre && !controls && !hr_active &&
                !recording && !a.recording_layout && !a.outlining && !debug_info && !inline_body &&
                m.memories.len > 0 && m.imported_memories == 0 && !first_memory.shared && steps.len == 0 && v_st && vs_active &&
                a.has_hw_caps && !a.windows_abi && !a.small && fuel_trap < 0 &&
                (a.free_r13_r14 || a.free_r13 || (v_st.pinned_mask & vs_reg_bit(R13)) == 0) &&
                (v_st.pinned_mask & vs_reg_bit(R15)) == 0 &&
                v_st.stack.len == 0 && v_st.live_mask == 0 && v_st.xmm_live_mask == 0 && sums.count == 0 {
                let rest_crc = m.insns[ip..body.insns_start+body.insns_len];
                if x64_crc32_loop(a, v_st, offsets, rest_crc, primary64) {
                    vs_vcache_clear(v_st);
                    vs_gpcache_clear(v_st);
                }
            }
            // The vector fast path jumps to el, bypassing both swaps.
            if op == 3 && pins.end < 0 && fast_vs_base && optimize && !a.baseline &&
                !spectre && !controls && !hr_active && !sw_active && !a.exceptions &&
                !a.recording_layout && !a.outlining && !debug_info && !inline_body &&
                !a.windows_abi && !a.small && sums.count == 0 && v_st && vs_active {
                let kernels = !store && !recording && m.memories.len > 0 && m.imported_memories == 0 && !first_memory.shared
                    && steps.len == 0 && !primary64 && !a.free_r13_r14 && !a.free_r13;
                vs_pin_loop(a, v_st, pins, m, body_idx, ip, body_end_ip, offsets, kernels);
            }
            if op == 0x03 && optimize && !store && !recording && !a.outlining && !a.recording_layout {
                // In library functions, preserve the loop alignment
                // by compacting only the code following the last alignment.
                if !relax || (!a.small && library_stack_trap >= 0) {
                    x64_align16(a);
                    code_start = a.code.len;
                }
            }
            if sums.fast_active && op == 0x03 {
                x64_bind(a, sums.fast_loop_lbl);
                if v_st && vs_active {
                    vs_enter_block(v_st, true, ip);
                    v_st.checked_inline_reserve = sums.loop_checked_reserve as i32;
                }
                blocks.push(X64Block { opcode: op, start_lbl: sl, else_lbl: -1, end_lbl: el, arity: arity, is_loop: true, save_height: save_h });
                skip_until = sums.fast_body_ip;
                continue;
            }
            x64_bind(a, sl);
            if v_st && vs_active { vs_enter_block(v_st, op == 0x03, ip); }
            // Unroll tight single-latch nested search/probe loops 4x so each probe depth gets
            // dedicated branch predictor state and avoids a backward jmp on early collisions.
            if op == 0x03 && unroll_rem == 0 && !a.baseline && optimize && !store && !spectre
                && !controls && !hr_active && !recording && !a.recording_layout && !a.outlining
                && !debug_info && !inline_body && !a.exceptions && !a.small && !a.compress
                && steps.len == 0 && !sums.fast_active && v_st && vs_active {
                var outer_loop = false;
                for bk in blocks { if bk.is_loop { outer_loop = true; break; } }
                if outer_loop {
                    let ulim = if ip + 96 < body.insns_start + body.insns_len { ip + 96 } else { body.insns_start + body.insns_len };
                    var ud: i64 = 0;
                    var uend: i64 = -1;
                    var uok = true;
                    var has_load = false;
                    var has_exit = false;
                    for p in (ip + 1)..ulim {
                        let uop = m.insns[p].opcode;
                        if uop == 0x02 || uop == 0x04 { ud += 1; }
                        else if uop == 0x03 || uop == 0x1F || uop == 0x0E || uop == 0x0F
                            || (uop >= 0x11 && uop <= 0x15) || uop == 0x08 || uop == 0x0A {
                            uok = false; break;
                        } else if uop == 0x10 {
                            if !(p + 1 < ulim && m.insns[p + 1].opcode == 0x00) { uok = false; break; }
                        } else if uop == 0x0B {
                            if ud == 0 { uend = p; break; }
                            ud -= 1;
                        } else if uop == 0x0C {
                            let td = m.insns[p].a as i64;
                            if td == ud {
                                if !(ud == 0 && p + 1 < ulim && m.insns[p + 1].opcode == 0x0B) { uok = false; break; }
                            } else if td > ud { has_exit = true; }
                        } else if uop == 0x0D || uop == 0xD5 || uop == 0xD6
                            || uop == 0xFB18 || uop == 0xFB19 || uop == 0xFB25 || uop == 0xFB26 {
                            let td = m.insns[p].a as i64;
                            if td == ud { uok = false; break; }
                            if td > ud { has_exit = true; }
                        } else if (uop >= 0x28 && uop <= 0x35) || uop == 0xFD00 {
                            has_load = true;
                        }
                    }
                    if uok && uend > ip + 8 && uend - ip <= 80 && has_load && has_exit
                        && m.insns[uend - 1].opcode == 0x0C && m.insns[uend - 1].a == 0 {
                        x64_align16(a);
                        code_start = a.code.len;
                        x64_bind(a, sl);
                        unroll_start_ip = ip + 1;
                        unroll_latch_ip = uend - 1;
                        unroll_rem = 3;
                    }
                }
            }
            if pins.end < 0 && op == 3 && optimize && !store && !spectre && !controls && !hr_active &&
                !recording && !a.recording_layout && !a.outlining && !debug_info && !inline_body &&
                m.memories.len > 0 && m.imported_memories == 0 && !first_memory.shared && steps.len == 0 && v_st && vs_active {
                let rest = m.insns[ip..body.insns_start+body.insns_len];
                if !primary64 && !a.free_r13_r14 && !a.free_r13 && (v_st.pinned_mask & (vs_reg_bit(R13) | vs_reg_bit(RDI) | vs_reg_bit(R11))) == 0 {
                    if v_st.stack.len == 0 {
                        if a.isa >= 3 && !a.windows_abi && fuel_trap < 0 && v_st.xmm_pinned_mask == 0 &&
                           (library_stack_trap < 0 || (v_st.pinned_mask & vs_reg_bit(R15)) == 0) {
                            x64_gemm_loop(a, v_st, offsets, rest, library_stack_trap >= 0);
                        }
                        if !a.windows_abi && fuel_trap < 0 { x64_word_hash_loop(a, v_st, offsets, rest); }
                        x64_axpy_loop(a,v_st,offsets,rest);
                    }
                    if a.isa >= 3 && !a.windows_abi && fuel_trap < 0 && v_st.stack.len == 0 && v_st.xmm_pinned_mask == 0 {
                        x64_byte_loop(a,v_st,offsets,rest,library_stack_trap >= 0);
                    }
                    if a.isa >= 3 && fuel_trap < 0 && !a.windows_abi && !a.small && blocks.len == 1 &&
                        v_st.stack.len == 0 && v_st.xmm_pinned_mask == 0 && v_st.xmm_live_mask == 0 && sums.count == 0 {
                        x64_escape_loop(a,v_st,offsets,m,body_idx,rest);
                    }
                    if blocks.len == 2 && blocks[1].opcode == 2 && fn_ty.len2 == 0 && ip > body.insns_start &&
                        (m.insns[ip-1].u64_val as! i64) == -64 && m.insns[ip-1].opcode == 2 && v_st.stack.len == 0 {
                        heap_walk(a,v_st,offsets,rest,blocks[1].end_lbl);
                    }
                }
            }
            if a.recording_layout && op == 3 { x64_region(a,body_idx,true,last_guard); }
            if op == 0x03 {
                if controls && save_h { store_restore_height(a,save_slot,params); }
                if store { store_poll_interrupt(a,interrupt_exit); }
            }
            blocks.push(X64Block { opcode: op, start_lbl: sl, else_lbl: -1, end_lbl: el, arity: arity, is_loop: op == 0x03, save_height: save_h });
        } else if op == 0x04 {
            let el = x64_new_label(a);
            let els = x64_new_label(a);
            let save_h = !use_saved_map || saved_blocks[ip - body.insns_start] != 0;
            x64_pop(a, RAX);
            if controls && save_h { store_save_height(a,save_slot,params); }
            x64_test_rr(a, false, RAX, RAX);
            if recording {
                let fl = flow;
                if fl {
                    let yes = x64_new_label(a);
                    x64_jcc(a,CC_NE,yes);
                    x64_count(a,fl.skipped);
                    x64_jmp(a,els);
                    x64_bind(a,yes);
                    x64_count(a,fl.taken);
                } else { x64_jcc(a, CC_E, els); }
            } else { x64_jcc(a, CC_E, els); }
            if v_st && vs_active { vs_enter_block(v_st, false); }
            blocks.push(X64Block { opcode: 0x04, start_lbl: -1, else_lbl: els, end_lbl: el, arity: arity, is_loop: false, save_height: save_h });
        } else if op == 0x05 {
            let bidx = blocks.len - 1;
            let empty_else = ip + 1 < body.insns_start + body.insns_len && m.insns[ip + 1].opcode == 0x0B;
            if !empty_else { x64_jmp(a, blocks[bidx].end_lbl); x64_flush_bounds_island(a); }
            x64_bind(a, blocks[bidx].else_lbl);
            if v_st && vs_active { vs_on_else(v_st, blocks[blocks.len - 1]); }
            if a.recording_layout { x64_region(a,body_idx,false,last_guard); }
            blocks[bidx].else_lbl = -1;
        } else if op == 0x0B {
            if v_st && ip == v_st.reuse.clear_ip { x64_mov_mi32(a,true,RBP,v_st.reuse.spare_disp,0); }
            let blk = blocks.pop();
            if blk.is_switch_case && sw_active && v_st && vs_active {
                vs_flush(a, v_st, offsets, true);
                vs_on_end(v_st);
                if !sw_terms[sw_cur] {
                    x64_jmp(a, sw_after_lbl);
                    x64_flush_bounds_island(a);
                }
                sw_cur += 1;
                if sw_cur < sw_lbls.len {
                    x64_bind(a, sw_lbls[sw_cur]);
                    vs_enter_block(v_st, false);
                    blocks.push(X64Block { opcode: 0x04, start_lbl: -1, else_lbl: -1, end_lbl: sw_after_lbl, arity: 0, is_loop: false, save_height: false, is_switch_case: true, .. });
                    step = sw_starts[sw_cur] - body.insns_start;
                } else {
                    x64_bind(a, sw_after_lbl);
                    sw_active = false;
                }
                continue;
            }
            if blk.is_cold_outlined {
                if v_st && vs_active {
                    if !blk.cold_terminates { vs_flush(a, v_st, offsets, true); }
                    vs_on_end(v_st);
                }
                if !blk.cold_terminates {
                    x64_jmp_rel32(a, blk.end_lbl);
                }
                if blk.is_loop_tail {
                    x64_splice_to_loop_tail(a, blk.cold_lbl, blk.cold_code_start, blk.cold_fx_start, blk.cold_lbl_start, blk.cold_saved_first_lbl, blk.cold_saved_relax);
                } else {
                    x64_splice_to_cold(a, blk.cold_lbl, blk.cold_code_start, blk.cold_fx_start, blk.cold_lbl_start);
                }
                a.relax_branches = blk.cold_saved_relax;
                a.first_local_label = blk.cold_saved_first_lbl;
                a.cold_depth -= 1;
                x64_bind(a, blk.end_lbl);
                if ip == sums.exit_ip && v_st { float_sums_exit(a, v_st, offsets, sums); }
                if v_st && vs_active && blk.cold_keep_vpair {
                    vs_restore_cold_vpair(v_st, blk);
                }
                if v_st && vs_active && blk.restore_end_cache && !blk.save_height && !a.recording_layout {
                    vs_restore_block_cache(v_st, blk);
                }
                if v_st && vs_active && blk.if_exits_always && blk.has_if_cmp && !blk.save_height && !a.recording_layout {
                    vs_cmp_record(v_st, blk.if_cmp);
                }
                continue;
            }
            if blk.opcode == 0x1f { handler = blk.outer_handler; }
            if blk.else_lbl >= 0 {
                x64_bind(a, blk.else_lbl);
            }
            if blocks.len > 0 {
                if a.ltail_owner == blocks.len {
                    var dead_lt = false;
                    if ip > body.insns_start {
                        let pop_lt = m.insns[ip - 1].opcode;
                        dead_lt = pop_lt == 0x00 || pop_lt == 0x0C || pop_lt == 0x0E
                            || pop_lt == 0x0F || pop_lt == 0x08 || pop_lt == 0x0A;
                    }
                    let defer_to_outer = dead_lt && blocks.len >= 2
                        && blocks[blocks.len - 1].opcode == 0x02 && !blocks[blocks.len - 1].is_loop
                        && blocks[blocks.len - 1].else_lbl < 0 && !blocks[blocks.len - 1].is_noop_block
                        && ip + 2 < body.insns_start + body.insns_len
                        && m.insns[ip + 1].opcode == 0x00 && m.insns[ip + 2].opcode == 0x0B;
                    if defer_to_outer {
                        a.ltail_owner = blocks.len - 1;
                    } else {
                        if !dead_lt { x64_jmp(a, blk.end_lbl); }
                        x64_flush_loop_tail(a, blk.end_lbl);
                    }
                }
                if ip == pins.end && !pins.at_label && v_st { vs_unpin_loop(a, v_st, pins, offsets); }
                x64_bind(a, blk.end_lbl);
                if ip == pins.end && v_st { vs_unpin_loop(a, v_st, pins, offsets); }
                if ip == sums.exit_ip && v_st { float_sums_exit(a, v_st, offsets, sums); }
                if v_st && vs_active {
                    vs_on_end(v_st);
                    if blk.restore_end_cache && !blk.save_height && !a.recording_layout {
                        vs_restore_block_cache(v_st, blk);
                    }
                    if blk.if_exits_always && blk.has_if_cmp && !blk.save_height && !a.recording_layout {
                        vs_cmp_record(v_st, blk.if_cmp);
                    }
                    for ki in 0..(blk.kept_len as i64) {
                        v_st.stack.push(VVal { kind: blk.kept_kind[ki], is64: blk.kept_is64[ki], local_idx: blk.kept_loc[ki], imm: blk.kept_imm[ki], .. });
                    }
                }
                if a.recording_layout { x64_region(a,body_idx,true,last_guard); }
                if controls && blk.save_height && !(use_saved_map && blk.is_loop) { store_restore_height(a,save_slot+8,blk.arity); }
            }
        } else if op == 0x0C {
            let target = blocks[blocks.len - 1 - (ins.a as i64)];
            if !target.is_loop && ins.a == 0 && !controls && ip + 1 < body.insns_start + body.insns_len
                && m.insns[ip + 1].opcode == 0x0B {
                // Fall straight into the immediately following `end` without a dead `jmp +0`.
            } else {
                x64_jmp(a, if target.is_loop { target.start_lbl } else { target.end_lbl });
                x64_flush_bounds_island(a);
            }
        } else if op == 0x0D {
            let target = blocks[blocks.len - 1 - (ins.a as i64)];
            x64_pop(a, RAX);
            x64_test_rr(a, false, RAX, RAX);
            if recording {
                let fl = flow;
                if fl {
                    let fallthrough = x64_new_label(a);
                    x64_jcc(a, CC_E, fallthrough);
                    x64_count(a,fl.taken);
                    x64_jmp(a, if target.is_loop { target.start_lbl } else { target.end_lbl });
                    x64_bind(a, fallthrough);
                    x64_count(a,fl.skipped);
                } else { x64_jcc(a, CC_NE, if target.is_loop { target.start_lbl } else { target.end_lbl }); }
            } else { x64_jcc(a, CC_NE, if target.is_loop { target.start_lbl } else { target.end_lbl }); }
        } else if op == 0x0E {
            x64_pop(a, RAX);
            let n_tbl = wdec::pool_len(ins);
            let def_t = blocks[blocks.len - 1 - (ins.b as i64)];
            let def_lbl = if def_t.is_loop { def_t.start_lbl } else { def_t.end_lbl };
            if n_tbl >= 6 || (store && n_tbl == 5) {
                var targets: i64[>..] = [];
                for k in 0..n_tbl {
                    let lbl_d = m.u32_pool[wdec::pool_start(ins) + k];
                    let target = blocks[blocks.len - 1 - (lbl_d as i64)];
                    targets.push(if target.is_loop { target.start_lbl } else { target.end_lbl });
                }
                x64_emit_br_table_pic(a, targets, def_lbl, spectre, store);
            } else {
                for k in 0..n_tbl {
                    let lbl_d = m.u32_pool[wdec::pool_start(ins) + k];
                    let target = blocks[blocks.len - 1 - (lbl_d as i64)];
                    x64_cmp_ri(a, false, RAX, k as! i32);
                    x64_jcc(a, CC_E, if target.is_loop { target.start_lbl } else { target.end_lbl });
                }
                x64_jmp(a, def_lbl);
            }
        } else if op == 0x0F {
            if fast_ret_kind == 2 {
                x64_pop(a, RAX);
                if fast_ret_i32 { x64_mov_rr(a, false, RAX, RAX); }
                x64_jmp(a, fast_epilogue_lbl);
            } else if fast_ret_kind == 3 {
                x64_movdqu_rm(a, 0, RSP, 0);
                x64_add_ri(a, true, RSP, 16);
                x64_jmp(a, fast_epilogue_lbl);
            } else if fast_ret_kind == 4 {
                x64_pop(a, RDX);
                x64_pop(a, RAX);
                x64_jmp(a, fast_epilogue_lbl);
            } else {
                x64_jmp(a, epilogue_lbl);
            }
            x64_flush_bounds_island(a);
        } else if (op == 0x10 || op == 0x12) && ins.a < a.leaves.len && a.leaves[ins.a].end != 0 {
            x64_expand_leaf(a,a.leaves[ins.a]);
            // A pure leaf has no calls or allocations. Skip the original
            // direct call's map without emitting a fictitious return PC.
            if op == 0x10 && a.collect >= 0 {
                if a.next_map >= m.root_maps.len || m.root_maps[a.next_map].instruction != ip {
                    return wtype::err_new(wtype::ErrorKind.ResourceLimit,"missing inline root map");
                }
                a.next_map += 1;
            }
            if op == 0x12 { x64_jmp(a,epilogue_lbl); }
        } else if op == 0x12 {
            let target, _ = wdec::mod_func_type_idx(m,ins.a);
            if store && ins.a < m.imported_funcs {
                store_ref(a,ins.a);
                store_tail_transfer(a,m,m.subtypes[target],incoming);
                let v_ts = vs;
                if v_ts && v_ts.saved_regs.len > 0 {
                    // The host can change registers in which a direct caller
                    // keeps locals. Return through this body's epilogue.
                    x64_call(a,func_lbls[ins.a]);
                    x64_jmp(a,epilogue_lbl);
                    continue;
                }
            }
            let argc = x64_value_slots(m,m.subtypes[target].start1,m.subtypes[target].len1);
            native_gc_leave(a,native_slot);
            let v_tc = vs;
            if v_tc && v_tc.saved_regs.len > 0 { vs_emit_restore_callee(a, v_tc); }
            x64_tail_frame(a,argc,incoming);
            x64_jmp(a,func_lbls[ins.a]);
        } else if op == 0x10 {
            if fixed { x64_pop(a,RAX); }
            if a.tail_args > 0 {
                let target,_ = wdec::mod_func_type_idx(m,ins.a);
                let ty = m.subtypes[target];
                let words = x64_value_slots(m,ty.start1,ty.len1);
                call_padding = a.tail_args-(8*words) as i32;
                if call_padding > 0 { x64_sub_ri(a,true,RSP,call_padding); }
                // A defined callee traces its own parameters. These
                // original copies can be reused by its tail callees.
                if ins.a >= m.imported_funcs { replaced = words as u32; }
            }
            let v_c14 = vs;
            if v_c14 && !a.free_r13_r14 && !a.free_r14 && !a.exceptions && a.native_program
                && (v_c14.pinned_mask & vs_reg_bit(R14)) != 0
                && (((ins.a as i64) < a.always_throws.len && a.always_throws[ins.a])
                    || (ip + 1 < body.insns_start + body.insns_len && m.insns[ip + 1].opcode == 0x00)) {
                x64_reset_r14(a, CTX_BYTES);
            }
            x64_call(a, func_lbls[ins.a]);
            if a.collect >= 0 { a.collect_return = a.code.len; }
            if a.caller_guards && ins.a < m.imported_funcs {
                store_import_guard(a,interrupt_exit,last_guard);
            } else if a.exceptions && ((ins.a as i64) >= a.can_throw.len || a.can_throw[ins.a]) {
                check_call_exception = true;
            }
        } else if store && (op == 0x11 || (op >= 0x13 && op <= 0x15)) {
            let tail = op == 0x13 || op == 0x15;
            if op == 0x11 || op == 0x13 { store_table_access(a,m,ins.b,false,traps.table_bounds,spectre); }
            else { x64_pop(a,RAX); }
            store_check_ref(a,m,ins.a,store_slots[ins.a],traps.bad_call,spectre);
            if tail { store_tail_transfer(a,m,m.subtypes[ins.a],incoming); }
            if dispatch.len == 0 { dispatch.resize(m.subtypes.len,-1); }
            if dispatch[ins.a] < 0 { dispatch[ins.a] = x64_new_label(a); }
            x64_call(a,dispatch[ins.a]);
            if a.collect >= 0 { a.collect_return = a.code.len; }
            store_check_exception(a,if tail { unwind } else { handler });
            if tail { x64_jmp(a,epilogue_lbl); }
        } else if op == 0x11 || (op >= 0x13 && op <= 0x15) {
            if op == 0x11 || op == 0x13 { x64_table_access(a, m, ins.b, false, traps.table_bounds); }
            else { x64_pop(a, RAX); }
            if dispatch.len == 0 { dispatch.resize(m.subtypes.len, -1); }
            if dispatch[ins.a] < 0 { dispatch[ins.a] = x64_new_label(a); }
            if op == 0x13 || op == 0x15 {
                x64_mov_rr(a,true,RDI,RAX);
                let ty = m.subtypes[ins.a];
                native_gc_leave(a,native_slot);
                let v_ti = vs;
                if v_ti && v_ti.saved_regs.len > 0 { vs_emit_restore_callee(a, v_ti); }
                x64_tail_frame(a,x64_value_slots(m,ty.start1,ty.len1),incoming);
                x64_mov_rr(a,true,RAX,RDI);
                x64_jmp(a,dispatch[ins.a]);
                continue;
            }
            var choices = ProfileTargets {};
            if op == 0x11 || op == 0x14 {
                let pg = pgo;
                if pg {
                    let site = pg.next_site;
                    pg.next_site += 1;
                    if recording { x64_count_target(a, pg.sites_offset + 64 * site); }
                    if site < pg.preferred.len && (!pg.mixed || pg.hot[body_idx]) { choices = pg.preferred[site]; }
                }
            }
            var done: i64 = -1;
            for k in choices.count {
                let likely = choices.ids[k];
                let tid, ok = wdec::mod_func_type_idx(m,likely);
                if !ok || !wval::defined_subtype(m,0,tid,0,ins.a) { continue; }
                if done < 0 { done = x64_new_label(a); }
                let miss = x64_new_label(a);
                x64_cmp_ri(a,true,RAX,(likely+1) as i32);
                x64_jcc(a,CC_NE,miss);
                x64_call(a,func_lbls[likely]);
                x64_jmp(a,done);
                x64_bind(a,miss);
            }
            x64_call(a,dispatch[ins.a]);
            if done >= 0 { x64_bind(a,done); }
            check_call_exception = a.exceptions;
        } else if op == 0x25 || op == 0x26 {
            if store { store_table_access(a,m,ins.a,op == 0x26,traps.table_bounds,spectre); }
            else { x64_table_access(a, m, ins.a, op == 0x26, traps.table_bounds); }
            if op == 0x25 { x64_push(a, RAX); }
        } else if op == 0xFC13 || op == 0xFC14 {
            // Stack order is a.lo, a.hi, b.lo, b.hi. Keep carry live across limbs.
            x64_pop(a, RSI);
            x64_pop(a, RCX);
            x64_pop(a, RDX);
            x64_pop(a, RAX);
            if op == 0xFC13 {
                x64_add_rr(a, true, RAX, RCX);
                x64_alu_rr(a, true, 0x11, RDX, RSI); // adc
            } else {
                x64_sub_rr(a, true, RAX, RCX);
                x64_alu_rr(a, true, 0x19, RDX, RSI); // sbb
            }
            x64_push(a, RAX);
            x64_push(a, RDX);
        } else if op == 0xFC15 || op == 0xFC16 {
            x64_pop(a, RCX);
            x64_pop(a, RAX);
            // One-operand imul/mul rcx produces the full product in RDX:RAX.
            a.code.append("\x48\xf7");
            a.code.push(if op == 0xFC15 { 0xe9 } else { 0xe1 });
            x64_push(a, RAX);
            x64_push(a, RDX);
        } else if op == 0xFC10 {
            if store {
                store_table_desc(a,ins.a,RDX);
                x64_mov_rm(a,false,RAX,RDX,8);
            } else { x64_table_len(a,ins.a,RAX); }
            x64_push(a, RAX);
        } else if op == 0xFC0C {
            store_table_init(a,m,ins.a,ins.b,segments[ins.a],traps.table_bounds,spectre,!store);
        } else if op == 0xFC08 {
            store_memory_init(a,m,ins.a,segments,memory64,traps.bounds,spectre);
        } else if op == 0xFC09 {
            store_segment_drop(a,m,(m.elements.len as u32)+ins.a);
        } else if op == 0xFC0D {
            store_segment_drop(a,m,ins.a);
        } else if op == 0xFC0E || op == 0xFC11 {
            store_table_bulk(a,m,ins.a,ins.b,op == 0xFC11,traps.table_bounds,spectre,!store);
        } else if op == 0xFC0F {
            if store { store_table_grow(a,m,ins.a); }
            else { x64_table_grow(a,m,ins.a); }
        } else if (op == 0xfb00 || op == 0xfb01 || op == 0xfb20 || op == 0xfb21) {
            var share = outline && op <= 0xfb01 && !m.subtypes[ins.a].has_descriptor;
            if share && !cold {
                for ctrl in blocks { if ctrl.is_loop { share = false; break; } }
            }
            let hl = helpers;
            if share && hl {
                if hl.len == 0 { hl.resize(2*m.subtypes.len,-1); }
                let key = 2*(ins.a as i64)+(op&1);
                if hl[key] < 0 { hl[key] = x64_new_label(a); }
                x64_mov_ri32(a,R10,struct_bytes(m,m.subtypes[ins.a],field_offsets));
                x64_call(a,hl[key]);
                a.collect_return = a.code.len;
            } else {
                store_struct_new(a,m,ins,field_offsets,store_slots[ins.a],canon_count,alloc_fail,traps.bad_call,spectre);
            }
            x64_push(a,RAX);
        } else if op >= 0xfb02 && op <= 0xfb05 {
            store_struct_access(a,m,ins,field_offsets,traps.bad_call,spectre);
        } else if op >= 0xfb06 && op <= 0xfb08 {
            store_array_new(a,m,ins,store_slots[ins.a],canon_count,alloc_fail,spectre);
            x64_push(a,RAX);
        } else if op >= 0xfb0b && op <= 0xfb0f {
            store_array_access(a,m,ins,traps.bad_call,traps.bounds,spectre);
        } else if (op == 0xfb10 || op == 0xfb11) {
            store_array_bulk(a,m,ins,traps.bad_call,traps.bounds,spectre);
        } else if (op == 0xfb09 || op == 0xfb0a || op == 0xfb12 || op == 0xfb13) {
            store_array_segment(a,m,ins,segments,store_slots[ins.a],canon_count,alloc_fail,traps.bad_call,traps.bounds,spectre);
        } else if (op == 0xfb14 || op == 0xfb15) {
            let hit = x64_new_label(a);
            let miss = x64_new_label(a);
            let done = x64_new_label(a);
            store_ref_check(a,m,store_slots,wdec::heap_immediate(ins),op == 0xfb15,hit,miss,spectre);
            x64_bind(a,hit);
            x64_mov_ri32(a,RAX,1);
            x64_jmp(a,done);
            x64_bind(a,miss);
            x64_xor_rr(a,false,RAX,RAX);
            x64_bind(a,done);
            x64_mov_mr(a,true,RSP,0,RAX);
        } else if op == 0xfb22 {
            x64_pop(a,RAX);
            x64_test_rr(a,true,RAX,RAX);
            x64_jcc(a,CC_E,traps.bad_call);
            if spectre { store_fence(a); }
            x64_mov_rm(a,false,RAX,RAX,8);
            gc_expand(a,false);
            x64_push(a,RAX);
        } else if (op == 0xfb16 || op == 0xfb17 || op == 0xfb23 || op == 0xfb24) {
            let hit = x64_new_label(a);
            store_ref_check(a,m,store_slots,wdec::heap_immediate(ins),op == 0xfb17 || op == 0xfb24,
                hit,traps.bad_call,spectre,if op >= 0xfb23 { traps.bad_call } else { -1 });
            x64_bind(a,hit);
        } else if (op == 0xfb18 || op == 0xfb19 || op == 0xfb25 || op == 0xfb26) {
            let target = blocks[blocks.len-1-(ins.a as i64)];
            let taken = if target.is_loop { target.start_lbl } else { target.end_lbl };
            let next = x64_new_label(a);
            let success = op == 0xfb18 || op == 0xfb25;
            store_ref_check(a,m,store_slots,wdec::cast_target(ins),(ins.aux&2) != 0,
                if success { taken } else { next },if success { next } else { taken },
                spectre,if op >= 0xfb25 { traps.bad_call } else { -1 });
            x64_bind(a,next);
        } else if (op == 0xfb1a || op == 0xfb1b) {
            store_convert_ref(a,op == 0xfb1a,alloc_fail,spectre);
            x64_push(a,RAX);
        } else if op >= 0xfb1c && op <= 0xfb1e {
            store_i31(a,op,traps.bad_call);
        } else if op == 0xd4 {
            x64_mov_rm(a,true,RAX,RSP,0);
            x64_test_rr(a,true,RAX,RAX);
            x64_jcc(a,CC_E,traps.bad_call);
        } else if op == 0xd5 || op == 0xd6 {
            let target = blocks[blocks.len-1-(ins.a as i64)];
            let taken = if target.is_loop { target.start_lbl } else { target.end_lbl };
            if op == 0xd5 { x64_pop(a,RAX); } else { x64_mov_rm(a,true,RAX,RSP,0); }
            x64_test_rr(a,true,RAX,RAX);
            x64_jcc(a,if op == 0xd5 { CC_E } else { CC_NE },taken);
            if op == 0xd5 { x64_push(a,RAX); } else { x64_add_ri(a,true,RSP,8); }
        } else if op == 0xd3 {
            x64_pop(a,RCX);
            x64_pop(a,RAX);
            x64_cmp_rr(a,true,RAX,RCX);
            x64_setcc(a,CC_E,RAX);
            x64_movzx_r8(a,RAX,RAX);
            x64_push(a,RAX);
        } else if op == 0xD0 {
            a.code.append("\x6a\x00"); // push 0
        } else if op == 0xD2 {
            if store { store_ref(a,ins.a); }
            else { x64_mov_ri64(a, RAX, (ins.a as u64) + 1); }
            x64_push(a, RAX);
        } else if op == 0xD1 {
            x64_pop(a, RAX);
            x64_test_rr(a, true, RAX, RAX);
            x64_setcc(a, CC_E, RAX);
            x64_movzx_r8(a, RAX, RAX);
            x64_push(a, RAX);
        } else if op == 0x1A {
            x64_add_ri(a, true, RSP, if ins.aux == 1 { 16 } else { 8 });
        } else if (op == 0x1B && ins.aux == 1) ||
            (op == 0x1C && m.val_types[wdec::pool_start(ins)].kind == wtype::ValKind.V128) {
            x64_pop(a,RAX);
            x64_vec_stack(a,false,0,0);
            x64_add_ri(a,true,RSP,16);
            let keep = x64_new_label(a);
            x64_test_rr(a,false,RAX,RAX);
            x64_jcc(a,CC_NE,keep);
            x64_vec_stack(a,true,0,0);
            x64_bind(a,keep);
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
        } else if op >= 0x20 && op <= 0x22 {
            let disp = if v_st && vs_active { vs_ldisp(v_st, offsets, ins.a) } else { 0 - offsets[ins.a + 1] };
            let vector = offsets[ins.a + 1] - offsets[ins.a] == 16;
            if !vector && op != 0x22 {
                x64_stack_slot(a,RBP,disp,op == 0x20);
            } else if op == 0x20 {
                if vector {
                    x64_mov_rm(a, true, RAX, RBP, disp + 8);
                    x64_push(a, RAX);
                }
                x64_mov_rm(a, true, RAX, RBP, disp);
                x64_push(a, RAX);
            } else {
                x64_mov_rm(a, true, RAX, RSP, 0);
                x64_mov_mr(a, true, RBP, disp, RAX);
                if vector {
                    x64_mov_rm(a, true, RAX, RSP, 8);
                    x64_mov_mr(a, true, RBP, disp + 8, RAX);
                }
                if op == 0x21 { x64_add_ri(a, true, RSP, if vector { 16 } else { 8 }); }
            }
        } else if (op == 0x23 || op == 0x24) && ins.a < vector_globals.len && vector_globals[ins.a] != 0 {
            if op == 0x24 { x64_vec_stack(a,false,0,0); x64_add_ri(a,true,RSP,16); }
            store_vector_global(a,vector_globals[ins.a],ins.a < m.imported_globals,op == 0x24);
            if op == 0x23 { x64_sub_ri(a,true,RSP,16); x64_vec_stack(a,true,0,0); }
        } else if op == 0x23 || op == 0x24 {
            let disp = ((ins.a as i64) * 8) as! i32;
            if store && ins.a < m.imported_globals {
                x64_mov_rm(a,true,RDX,R14,disp);
                x64_stack_slot(a,RDX,0,op == 0x23);
            } else if a.free_r13_r14 || a.free_r14 || a.view != 0 {
                x64_stack_slot(a,R15,a.globals_offset+disp,op == 0x23);
            } else { x64_stack_slot(a,R14,disp,op == 0x23); }
        } else if op >= 0x28 && op <= 0x35 {
            x64_pop(a, RAX);
            var w: u64 = 4;
            if op == 0x29 || op == 0x2B { w = 8; }
            else if op == 0x2C || op == 0x2D || op == 0x30 || op == 0x31 { w = 1; }
            else if op == 0x2E || op == 0x2F || op == 0x32 || op == 0x33 { w = 2; }
            x64_scalar_bounds(a,memory64,ins.u64_val,w,trap_lbl,spectre,clamp_primary && memory == 0,memory == 0);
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
            x64_scalar_bounds(a,memory64,ins.u64_val,w,trap_lbl,spectre,clamp_primary && memory == 0,memory == 0);
            if op == 0x36 || op == 0x38 || op == 0x3E { x64_store_idx32(a, R12, RAX, RCX); }
            else if op == 0x37 || op == 0x39 { x64_store_idx64(a, R12, RAX, RCX); }
            else if op == 0x3A || op == 0x3C { x64_store_idx8(a, R12, RAX, RCX); }
            else { x64_store_idx16(a, R12, RAX, RCX); }
        } else if store && op == 0x3F {
            x64_mov_rr(a,true,RAX,R13);
            let mt,_ = wdec::mod_memory_type(m,memory);
            if mt.page_size_log2 != 0 { x64_shift_imm(a,true,5,RAX,mt.page_size_log2); }
            x64_push(a,RAX);
        } else if store && op == 0x40 {
            store_grow(a,memory64,memory);
        } else if (op == 0x3F || op == 0x40) && memory != 0 {
            x64_extra_pages(a,m,memory,op == 0x40);
        } else if op == 0x3F {
            x64_mov_rm(a, true, RAX, R15, 0);
            x64_push(a, RAX);
        } else if op == 0x40 {
            x64_pop(a, RCX);
            let cs_mg = cold_stubs;
            if cs_mg && cs_mg.mem_grow_lbl >= 0 {
                cs_mg.mem_grow_used = true;
                x64_call(a, cs_mg.mem_grow_lbl);
            } else {
                let update = library_stack_trap >= 0 || (a.native_program && m.memories.len > 1);
                vs_emit_mem0_grow_helper(a, -1, memory64, guards, first_memory.page_size_log2, update, x64_extra_offset(a, 0) + 8);
            }
            x64_push(a, RAX);
        } else if op == 0x41 || op == 0x43 {
            x64_mov_ri32(a, RAX, ins.a);
            x64_push(a, RAX);
        } else if op == 0x42 || op == 0x44 {
            x64_mov_ri_opt(a, true, RAX, ins.u64_val);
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
            x64_setcc(a, INTEGER_CC[k], RAX);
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
        } else if op == 0x67 || op == 0x79 || op == 0x68 || op == 0x7A {
            x64_pop(a, RAX);
            x64_count_zeros(a, op >= 0x79, op == 0x67 || op == 0x79, RAX, RCX);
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
                x64_jcc(a, CC_E, traps.divide);
                let l_go = x64_new_label(a);
                let l_done = x64_new_label(a);
                x64_cmp_ri(a, w64, RCX, -1);
                x64_jcc(a, CC_NE, l_go);
                if w64 { x64_mov_ri64(a, RDX, 0x8000000000000000); }
                else { x64_mov_ri32(a, RDX, 0x80000000); }
                x64_cmp_rr(a, w64, RAX, RDX);
                x64_jcc(a, CC_NE, l_go);
                if k == 3 { x64_jmp(a, traps.overflow); }
                else { x64_xor_rr(a, false, RAX, RAX); x64_jmp(a, l_done); }
                x64_bind(a, l_go);
                if w64 { x64_cqo(a); } else { x64_cdq(a); }
                x64_idiv(a, w64, RCX);
                if k == 5 { x64_mov_rr(a, w64, RAX, RDX); }
                x64_bind(a, l_done);
            } else if k == 4 || k == 6 {
                // div_u / rem_u
                x64_test_rr(a, w64, RCX, RCX);
                x64_jcc(a, CC_E, traps.divide);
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
        } else if (op >= 0x8D && op <= 0x90) || (op >= 0x9B && op <= 0x9E) {
            x64_pop(a,RAX);
            x64_fp_round(a,op >= 0x9B,if op >= 0x9B { op-0x9B } else { op-0x8D });
            x64_push(a,RAX);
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
            if k == 4 || k == 5 {
                x64_fp_minmax(a,is64,k == 4);
            } else if k == 6 {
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
                x64_sse_op(a, pfx, sse_op, 0, 1);
                x64_movq_gpr_xmm(a, RAX, 0);
            }
            x64_push(a, RAX);
        } else if (op >= 0xA8 && op <= 0xAB) || (op >= 0xAE && op <= 0xB1) ||
            (op >= 0xFC00 && op <= 0xFC07) {
            let kind = if op >= 0xFC00 { op-0xFC00 } else if op >= 0xAE { op-0xAA } else { op-0xA8 };
            x64_pop(a,RAX);
            x64_fp_to_int(a,kind,op >= 0xFC00,traps.overflow,traps.invalid_conversion);
            x64_push(a,RAX);
        } else if op >= 0xA7 && op <= 0xC4 {
            x64_pop(a, RAX);
            if op == 0xA7 || op == 0xAD { x64_mov_rr(a, false, RAX, RAX); }
            else if op == 0xAC { x64_movsx_r32(a, RAX, RAX); }
            else if op == 0xB5 || op == 0xBA {
                x64_u64_to_fp(a,op == 0xBA);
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
                // Uses only RAX, RCX, RDX, RDI, R11 (preserves callee-saved RSI).
                x64_pop(a, RCX); // n
                x64_pop(a, RAX); // val (al)
                x64_pop(a, RDI); // dst
                if !memory64 { x64_mov_rr(a, false, RCX, RCX); x64_mov_rr(a, false, RDI, RDI); }
                let cs_mf = cold_stubs;
                if cs_mf && cs_mf.memset_lbl >= 0 && ins.a == 0 && !spectre && (!store || !first_memory.shared) {
                    cs_mf.memset_used = true;
                    x64_call(a, cs_mf.memset_lbl);
                } else {
                    x64_mov_rr(a, true, R11, RDI);
                    x64_add_rr(a, true, R11, RCX);
                    x64_jcc(a, CC_B, trap_lbl);
                    if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, R11, R15, a.mem0_len_slot); }
                    else { x64_cmp_rr(a, true, R11, R13); }
                    x64_jcc(a, CC_A, trap_lbl);
                    if spectre { store_fence(a); }
                    x64_add_rr(a, true, RDI, R12);
                    if a.isa >= 3 && !spectre {
                        let fill_small = x64_new_label(a);
                        let fill_vec = x64_new_label(a);
                        x64_cmp_ri(a, true, RCX, 64);
                        x64_jcc(a, CC_B, fill_small);
                        x64_movd_xmm_gpr(a, 0, RAX);
                        a.code.append([0xc4, 0xe2, 0x7d, 0x78, 0xc0]); // vpbroadcastb ymm0, xmm0
                        x64_bind(a, fill_vec);
                        a.code.append([0xc5, 0xfe, 0x7f, 0x07]);       // vmovdqu [rdi], ymm0
                        a.code.append([0xc5, 0xfe, 0x7f, 0x47, 0x20]); // vmovdqu [rdi+32], ymm0
                        x64_add_ri(a, true, RDI, 64);
                        x64_sub_ri(a, true, RCX, 64);
                        x64_cmp_ri(a, true, RCX, 64);
                        x64_jcc(a, CC_AE, fill_vec);
                        a.code.append([0xc5, 0xf8, 0x77]); // vzeroupper
                        x64_bind(a, fill_small);
                    } else if !spectre {
                        let fill_small = x64_new_label(a);
                        let fill_vec = x64_new_label(a);
                        let fill_tail = x64_new_label(a);
                        x64_cmp_ri(a, true, RCX, 16);
                        x64_jcc(a, CC_B, fill_small);
                        a.code.append([0x0f, 0xb6, 0xc0]); // movzx eax, al
                        x64_mov_ri64(a, R11, 0x0101010101010101);
                        a.code.append([0x49, 0x0f, 0xaf, 0xc3]); // imul rax, r11
                        x64_movq_xmm_gpr(a, 0, RAX);
                        a.code.append([0x66, 0x0f, 0x6c, 0xc0]); // punpcklqdq xmm0, xmm0
                        x64_cmp_ri(a, true, RCX, 64);
                        x64_jcc(a, CC_B, fill_tail);
                        x64_bind(a, fill_vec);
                        a.code.append([0xf3, 0x0f, 0x7f, 0x07]);       // movdqu [rdi], xmm0
                        a.code.append([0xf3, 0x0f, 0x7f, 0x47, 0x10]); // movdqu [rdi+16], xmm0
                        a.code.append([0xf3, 0x0f, 0x7f, 0x47, 0x20]); // movdqu [rdi+32], xmm0
                        a.code.append([0xf3, 0x0f, 0x7f, 0x47, 0x30]); // movdqu [rdi+48], xmm0
                        x64_add_ri(a, true, RDI, 64);
                        x64_sub_ri(a, true, RCX, 64);
                        x64_cmp_ri(a, true, RCX, 64);
                        x64_jcc(a, CC_AE, fill_vec);
                        x64_bind(a, fill_tail);
                        x64_cmp_ri(a, true, RCX, 16);
                        x64_jcc(a, CC_B, fill_small);
                        a.code.append([0xf3, 0x0f, 0x7f, 0x07]); // movdqu [rdi], xmm0
                        x64_add_ri(a, true, RDI, 16);
                        x64_sub_ri(a, true, RCX, 16);
                        x64_jmp(a, fill_tail);
                        x64_bind(a, fill_small);
                    }
                    a.code.append("\xf3\xaa"); // rep stosb
                }
            } else if ins.a == ins.b {
                // Same-memory copy preserves RSI and uses scratch GP and XMM registers.
                x64_pop(a, RCX); // n
                x64_pop(a, R11); // src
                x64_pop(a, RDI); // dst
                if !memory64 {
                    x64_mov_rr(a, false, RCX, RCX);
                    x64_mov_rr(a, false, R11, R11);
                    x64_mov_rr(a, false, RDI, RDI);
                }
                let cs_mc = cold_stubs;
                if cs_mc && cs_mc.memcpy_lbl >= 0 && ins.a == 0 && !spectre && (!store || !first_memory.shared) {
                    cs_mc.memcpy_used = true;
                    x64_call(a, cs_mc.memcpy_lbl);
                } else {
                    x64_mov_rr(a, true, RAX, R11);
                    x64_add_rr(a, true, RAX, RCX);
                    x64_jcc(a, CC_B, trap_lbl);
                    if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, RAX, R15, a.mem0_len_slot); }
                    else { x64_cmp_rr(a, true, RAX, R13); }
                    x64_jcc(a, CC_A, trap_lbl);
                    x64_mov_rr(a, true, RAX, RDI);
                    x64_add_rr(a, true, RAX, RCX);
                    x64_jcc(a, CC_B, trap_lbl);
                    if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, RAX, R15, a.mem0_len_slot); }
                    else { x64_cmp_rr(a, true, RAX, R13); }
                    x64_jcc(a, CC_A, trap_lbl);
                    if spectre { store_fence(a); }
                    x64_push(a, RSI);
                    x64_mov_rr(a, true, RSI, R11);
                    x64_add_rr(a, true, RSI, R12);
                    x64_add_rr(a, true, RDI, R12);
                    x64_memmove(a);
                    x64_pop(a, RSI);
                }
            } else {
                x64_pop(a, RCX); // n
                x64_pop(a, RSI); // src
                x64_pop(a, RDI); // dst
                let src,_ = wdec::mod_memory_type(m,ins.b);
                let src64 = src.index_type == wtype::IndexType.I64;
                if !memory64 || !src64 { x64_mov_rr(a,false,RCX,RCX); }
                if !src64 { x64_mov_rr(a,false,RSI,RSI); }
                if !memory64 { x64_mov_rr(a,false,RDI,RDI); }
                if store { store_memory_desc(a,ins.b,R10); }
                else { x64_lea_disp(a,R10,R15,x64_extra_offset(a,ins.b)); }
                x64_mov_rm(a,true,R9,R10,8);
                x64_mov_rm(a,true,R10,R10,0);
                x64_mov_rr(a,true,R8,RSI);
                x64_add_rr(a,true,R8,RCX);
                x64_jcc(a,CC_B,trap_lbl);
                x64_cmp_rr(a,true,R8,R9);
                x64_jcc(a,CC_A,trap_lbl);
                x64_mov_rr(a, true, R8, RDI); x64_add_rr(a, true, R8, RCX); x64_jcc(a, CC_B, trap_lbl); x64_cmp_rr(a, true, R8, R13); x64_jcc(a, CC_A, trap_lbl);
                if spectre { store_fence(a); }
                x64_add_rr(a,true,RSI,R10);
                x64_add_rr(a,true,RDI,R12);
                let cs_mm = cold_stubs;
                if cs_mm && cs_mm.memmove_lbl >= 0 && !spectre {
                    cs_mm.memmove_used = true;
                    x64_call(a, cs_mm.memmove_lbl);
                } else {
                    x64_memmove(a);
                }
            }
        }
        if a.collect_return >= 0 {
            if a.next_map >= m.root_maps.len || m.root_maps[a.next_map].instruction != ip ||
                a.roots.len+local_roots.len > 16777216 {
                return wtype::err_new(wtype::ErrorKind.ResourceLimit,"invalid or oversized native root map");
            }
            let layout = m.root_maps[a.next_map];
            // The indirect selector or array length was consumed before
            // the call. Segment constructors still have their source offset.
            let popped: u32 = if fixed || op == 0x11 || (op >= 0x13 && op <= 0x15) ||
                (op >= 0xfb06 && op <= 0xfb0a && op != 0xfb08) { 1 } else { 0 };
            if layout.words >= popped {
                let base = (frame_bytes as u32)+(control_bytes as u32)+8*(layout.words-popped)+(call_padding as u32);
                let start = a.roots.len;
                for word in m.root_words[layout.start..layout.end] {
                    if word >= popped+replaced { a.roots.push(8*(word-popped)+(call_padding as u32)); }
                }
                // Locals grow downward. Emit increasing displacements
                // after the operands for the compact root stream.
                for j in local_roots.len { a.roots.push(base-local_roots[local_roots.len-1-j]); }
                store_safepoint(a,a.collect_return,base+8,start);
            }
            a.next_map += 1;
            a.collect_return = -1;
        }
        if a.recording_layout {
            if op == 4 || op == 0x0d || op == 0xd5 || op == 0xd6 || op == 0xfb18 || op == 0xfb19 {
                x64_region(a,body_idx,true,last_guard);
            } else if op == 0 || op == 8 || op == 10 || op == 12 || op == 14 || op == 15 ||
                      op == 0x12 || op == 0x13 || op == 0x15 {
                x64_region(a,body_idx,false,last_guard);
            }
        }
        if vs_reloaded {
            let v_rl = vs;
            if v_rl { vs_reload_caller(a, v_rl, offsets, false); }
        }
        if vs_reloaded_xmm {
            let v_rlx = vs;
            if v_rlx { vs_reload_xmm_caller(a, v_rlx, offsets, ip); }
        }
        // A catch in this frame sees the caller's locals, just like a
        // normal return. Restore them before branching to the handler.
        if check_call_exception { store_check_exception(a,handler); }
        if memory != 0 {
            if store { store_mem_regs(a); }
            else {
                x64_mov_rm(a,true,R12,R15,x64_extra_offset(a,0));
                x64_mov_rm(a,true,R13,R15,x64_extra_offset(a,0)+8);
            }
        }
        if hr_active && ip == hr_end_ip {
            let v_hrend = vs;
            if v_hrend && vs_active {
                vs_flush(a, v_hrend, offsets);
                vs_bound_reset_all(v_hrend);
                vs_vcache_clear(v_hrend);
            }
            x64_bind(a, hr_fallback);
            hr_active = false;
            skip_until = 0;
            step = hr_base - body.insns_start;
        }
    }

    let v_ep = vs;
    if fast_ret_kind != 0 {
        if fast_ret_kind == 1 {
            if v_ep && vs_active {
                v_ep.stack.clear();
                v_ep.live_mask = 0;
                v_ep.xmm_live_mask = 0;
            }
            a.frame_end = a.code.len;
            x64_bind(a, epilogue_lbl);
            if frameless || push_frame {
                if v_ep {
                    var ri = v_ep.saved_regs.len - 1;
                    while ri >= 0 { x64_pop(a, v_ep.saved_regs[ri]); ri -= 1; }
                }
                if push_frame { x64_pop(a, RBP); }
            } else {
                if v_ep && v_ep.saved_regs.len > 0 { vs_emit_restore_callee(a, v_ep); }
                a.code.push(0xc9); // leave
            }
            if self_needs_r11_zero { x64_xor_rr(a, false, R11, R11); }
            x64_ret(a);
        } else if v_ep && vs_active && v_ep.stack.len > 0 {
            vs_emit_fast_ret_val(a, v_ep, offsets, fast_ret_kind, fast_ret_i32);
            a.frame_end = a.code.len;
            x64_bind(a, fast_epilogue_lbl);
            if frameless || push_frame {
                var ri = v_ep.saved_regs.len - 1;
                while ri >= 0 { x64_pop(a, v_ep.saved_regs[ri]); ri -= 1; }
                if push_frame { x64_pop(a, RBP); }
            } else {
                if v_ep.saved_regs.len > 0 { vs_emit_restore_callee(a, v_ep); }
                a.code.push(0xc9); // leave
            }
            if self_needs_r11_zero { x64_xor_rr(a, false, R11, R11); }
            x64_ret(a);
            x64_bind(a, epilogue_lbl);
            if fast_ret_kind == 2 {
                x64_pop(a, RAX);
                if fast_ret_i32 { x64_mov_rr(a, false, RAX, RAX); }
            } else if fast_ret_kind == 4 {
                x64_pop(a, RDX);
                x64_pop(a, RAX);
            } else {
                x64_movdqu_rm(a, 0, RSP, 0);
                x64_add_ri(a, true, RSP, 16);
            }
            x64_jmp(a, fast_epilogue_lbl);
        } else {
            a.frame_end = a.code.len;
            x64_bind(a, epilogue_lbl);
            if fast_ret_kind == 2 {
                x64_pop(a, RAX);
                if fast_ret_i32 { x64_mov_rr(a, false, RAX, RAX); }
            } else if fast_ret_kind == 4 {
                x64_pop(a, RDX);
                x64_pop(a, RAX);
            } else {
                x64_movdqu_rm(a, 0, RSP, 0);
                x64_add_ri(a, true, RSP, 16);
            }
            x64_bind(a, fast_epilogue_lbl);
            if frameless || push_frame {
                if v_ep {
                    var ri = v_ep.saved_regs.len - 1;
                    while ri >= 0 { x64_pop(a, v_ep.saved_regs[ri]); ri -= 1; }
                }
                if push_frame { x64_pop(a, RBP); }
            } else {
                if v_ep && v_ep.saved_regs.len > 0 { vs_emit_restore_callee(a, v_ep); }
                a.code.push(0xc9); // leave
            }
            if self_needs_r11_zero { x64_xor_rr(a, false, R11, R11); }
            x64_ret(a);
        }
    } else {
        if result_slots == 1 && !debug_info && !a.native_gc && !no_return_pc
            && v_ep && vs_active && v_ep.stack.len == 1 {
            vs_emit_fast_ret_val(a, v_ep, offsets, 2, false);
            let post_pop_lbl = x64_new_label(a);
            a.frame_end = a.code.len;
            x64_bind(a, post_pop_lbl);
            native_gc_leave(a,native_slot);
            if v_ep.saved_regs.len > 0 { vs_emit_restore_callee(a, v_ep); }
            a.code.push(0xc9); // leave
            host_return(a, incoming / 8, true, debug_info);
            x64_bind(a, epilogue_lbl);
            x64_pop(a, RAX);
            x64_jmp(a, post_pop_lbl);
        } else {
        if v_ep && vs_active { vs_flush(a, v_ep, offsets); }
        a.frame_end = a.code.len;
        x64_bind(a, epilogue_lbl);
        native_gc_leave(a,native_slot);
        if result_slots <= 1 {
            if result_slots == 1 { x64_pop(a, RAX); }
            if v_ep && v_ep.saved_regs.len > 0 { vs_emit_restore_callee(a, v_ep); }
            a.code.push(0xc9); // leave
            if debug_info { a.returns.released = a.code.len; }
            if no_return_pc {
                if incoming > 0 { x64_add_ri(a,true,RSP,incoming); }
                if result_slots == 1 { x64_push(a,RAX); }
            } else {
                host_return(a, incoming / 8, result_slots == 1,debug_info);
                if !debug_info && a.store_finish < 0 { x64_flush_bounds_island(a); }
            }
        } else {
            // Copy from high to low addresses in case results overlap the frame.
            if !no_return_pc { x64_mov_rm(a, true, R11, RBP, 8); }
            x64_mov_rm(a, true, RCX, RBP, 0);
            if v_ep && v_ep.saved_regs.len > 0 { vs_emit_restore_callee(a, v_ep); }
            if debug_info { a.returns.registers = a.code.len; }
            let dest = arg_base + incoming - (result_slots * 8) as i32;
            for i in result_slots {
                let off = ((result_slots - 1 - i) * 8) as i32;
                x64_mov_rm(a, true, RAX, RSP, off);
                x64_mov_mr(a, true, RBP, dest + off, RAX);
            }
            x64_mov_rr(a, true, RSP, RBP);
            x64_add_ri(a, true, RSP, dest);
            x64_mov_rr(a, true, RBP, RCX);
            if !no_return_pc {
                if debug_info { a.returns.released = a.code.len; }
                x64_push(a, R11);
                if debug_info { a.returns.saved = a.code.len; }
                if a.exceptions { x64_xor_rr(a,false,R11,R11); }
                x64_ret(a);
                if debug_info { a.returns.end = a.code.len; }
                else if a.store_finish < 0 { x64_flush_bounds_island(a); }
            }
        }
        }
    }
    if a.store_finish >= 0 { x64_jmp_rel32(a,a.store_finish); }
    if a.exceptions {
        let uw_outline = a.cold_outlining && !store && !recording && !debug_info && !a.recording_layout && !a.splitting && !a.outlining;
        let uw_c0 = a.code.len;
        let uw_fx0 = a.fixups.len;
        let uw_lbl0 = a.labels.len;
        let uw_saved_relax = a.relax_branches;
        if uw_outline { a.relax_branches = false; }
        x64_bind(a,unwind);
        native_gc_leave(a,native_slot);
        if store { store_unwind_exception(a); }
        else if frameless {
            if v_ep {
                var ri = v_ep.saved_regs.len - 1;
                while ri >= 0 { x64_pop(a, v_ep.saved_regs[ri]); ri -= 1; }
            }
            x64_ret(a);
        } else if push_frame {
            if save_bytes > 0 {
                x64_lea_disp(a, RSP, RBP, 0 - save_bytes);
                if v_ep {
                    var ri = v_ep.saved_regs.len - 1;
                    while ri >= 0 { x64_pop(a, v_ep.saved_regs[ri]); ri -= 1; }
                }
                x64_pop(a, RBP);
            } else {
                a.code.push(0xc9); // leave
            }
            x64_ret(a);
        } else {
            if v_ep && v_ep.saved_regs.len > 0 { vs_emit_restore_callee(a, v_ep); }
            a.code.push(0xc9);
            x64_ret(a);
        }
        if uw_outline {
            x64_splice_to_cold(a, unwind, uw_c0, uw_fx0, uw_lbl0);
            a.relax_branches = uw_saved_relax;
        }
    }
    let hl_end = helpers;
    if hl_end {
        for label,key in hl_end {
            if label < 0 { continue; }
            x64_bind(a,label);
            fixed_constructor(a,m,key/2,field_offsets,store_slots[key/2],canon_count,alloc_fail,spectre,key%2 == 1);
        }
    }
    if a.ltail_code.len > 0 || a.ltail_lbl_ids.len > 0 { x64_flush_loop_tail(a); }
    a.ltail_owner = -1;
    if relax {
        a.relax_branches = false;
        a.rx_bounds_lbl = -1;
        a.rx_island_lbl = -1;
        x64_relax_branches(a, code_start, fixup_start, label_start);
    }
    return wtype::err_ok();
}

fn x64_reserve_xmm(a: X64Asm&, vs: X64VState&, m: const wdec::Module&, bi: i64,
                   loops: const i64[:], offsets: const i32[:], vectors: const u32[:], stack_trap: i64, wide: bool) -> bool {
    if a.windows_abi || vs.save_heights { return false; }
    let body = m.bodies[bi];
    for ip in loops {
        if stack_trap >= 0 && vs.callee_saved_calls {
            var sums = FloatSums {};
            float_sums_enter(a,vs,m,bi,ip,offsets,vectors,-1,stack_trap,wide,sums,true);
            if sums.count != 0 { return true; }
        }
        if a.isa >= 3 && !wide && !a.free_r13_r14 && !a.free_r13 && m.memories.len > 0 {
            let code = m.insns[ip..body.insns_start+body.insns_len];
            var escape = EscapeLoop { .. };
            if !a.small && x64_match_escape(m,bi,code,escape) { return true; }
            if x64_gemm_loop(a,vs,offsets,code,stack_trap >= 0,true) { return true; }
        }
    }
    return false;
}

fn x64_init_registers(a: X64Asm&, vs: X64VState&, sc: VsInitScratch&, m: const wdec::Module&, body_idx: i64,
    offs: const i32[:], vector_globals: const u32[:], roles: const u8[:], guard_funcs: const GuardFuncInfo[:],
    fast_lbls: const i64[:], cold_stubs: ColdStubPool&?, library_stack_trap: i64, body_fast_ret: u8,
    callee_saved_calls: bool, indirect_safe: bool, store: bool, recording: bool, debug_info: bool, spectre: bool) {
    let first_memory,_ = wdec::mod_memory_type(m,0);
    let primary64 = first_memory.index_type == wtype::IndexType.I64;
    let fidx = (m.imported_funcs as i64) + body_idx;
    let fn_ty = m.subtypes[m.functions[body_idx]];
    let total_locs = offs.len - 1;
    if a.small || a.baseline { vs.inline_budget = 0; }
    let min_mem0: u64 = if m.memories.len > 0 && !first_memory.shared {
        first_memory.limits.min << first_memory.page_size_log2
    } else { 0 };
    let cs_traps = cold_stubs;
    var allow_ct = false;
    if cs_traps { allow_ct = (a.native_program || !a.implicit_guards) && !a.baseline && cs_traps.allow_traps && !recording && !debug_info && !spectre; }
    let can_pin_r13 = a.free_r13_r14 || a.free_r13 || (a.implicit_guards && !primary64 && !store && !a.streaming && a.native_program && fidx < a.uses_r13.len && !a.uses_r13[fidx]);
    let can_pin_r14 = a.view == 0 && (a.free_r13_r14 || a.free_r14 || (!store && !a.streaming && a.native_program && fidx < a.uses_r14.len && !a.uses_r14[fidx]));
    let vol_r10_rsi = !a.baseline && a.free_r13_r14 && callee_saved_calls && !store && !a.native_gc && a.collect < 0 && !debug_info;
    let vol_rsi = !a.baseline && !a.free_r13_r14 && a.free_r13 && callee_saved_calls && !store && !a.native_gc && a.collect < 0 && !debug_info;
    let allow_vol_rdi_r11 = !a.baseline && !store && !a.native_gc && a.collect < 0 && !debug_info && !recording && !a.exceptions && (vol_r10_rsi || vol_rsi || primary64);
    vs.inline_views = a.compress;
    vs_init(vs, sc, m, body_idx, total_locs, fn_ty.len1, offs, min_mem0, callee_saved_calls, roles, allow_ct, guard_funcs, fast_lbls, !store, a.pre_hr_words, !a.baseline && !a.native_gc && a.collect < 0 && !debug_info && !a.recording_layout, indirect_safe, can_pin_r13, can_pin_r14, body_fast_ret, a.isa, vol_r10_rsi, a.baseline, allow_vol_rdi_r11, a.free_r13_r14 || a.free_r13, a.free_r14 || a.view != 0, vol_rsi) { state, loops =>
        x64_reserve_xmm(a,state,m,body_idx,loops,offs,vector_globals,library_stack_trap,primary64)
    }
}

fn x64_compile_func(
    a: X64Asm&,
    m: const wdec::Module&,
    body_idx: i64,
    func_lbls: const i64[:],
    traps: X64Traps,
    guards: bool,
    dispatch: i64[>..]&,
    pgo: Pgo&? = null,
    vector_globals: const u32[:] = [],
    store_stack_trap: i64 = -1,
    fuel_trap: i64 = -1,
    costs: const u64[:] = [],
    spectre: bool = false,
    interrupt_exit: i64 = -1,
    store_slots: const u32[:] = [],
    segments: const i64[:] = [],
    canon_count: u32 = 0,
    alloc_fail: i64 = -1,
    field_offsets: const u32[:] = [],
    inline_body: bool = false,
    library_stack_trap: i64 = -1,
    debug_info: bool = false,
    guard_funcs: const GuardFuncInfo[:] = [],
    // Callers that did not inspect the whole module must allow host tail calls.
    host_tail: bool = true,
    cold_stubs: ColdStubPool&? = null,
    roles: const u8[:] = [],
    fast_lbls: const i64[:] = [],
    tier_label: i64 = -1,
    reuse_vs: X64VState&? = null,
    reuse_sc: VsInitScratch&? = null,
    count_heads: const bool[:] = [],
) -> wtype::Error {
    let tidx = m.functions[body_idx];
    let fn_ty = m.subtypes[tidx];
    let body = m.bodies[body_idx];
    let total_locs = fn_ty.len1 + body.locals_len;
    let first_memory,_ = wdec::mod_memory_type(m,0);
    let primary64 = first_memory.index_type == wtype::IndexType.I64;

    let fidx = (m.imported_funcs as i64) + body_idx;
    let fn_lbl = if tier_label >= 0 { tier_label } else if inline_body { x64_new_label(a) } else { func_lbls[fidx] };
    let fast_lbl: i64 = if !inline_body && fidx < fast_lbls.len { fast_lbls[fidx] } else { -1 };
    let fast_res_slots = x64_value_slots(m, fn_ty.start2, fn_ty.len2);
    let fast_ret_kind: u8 = if fast_lbl < 0 { 0 }
        else if fn_ty.len2 == 0 { 1 }
        else if fn_ty.len2 == 2 { 4 }
        else if fast_res_slots == 1 { 2 }
        else { 3 };
    x64_bind(a, fn_lbl);
    a.frame_push = -1;
    a.returns = ReturnSites {};
    var recording = false;
    var pgo_mixed = false;
    var pgo_hot = true;
    var pgo_small = false;
    let pg = pgo;
    if pg {
        recording = pg.path.len != 0;
        pgo_mixed = pg.mixed;
        pgo_small = pg.small;
        if pgo_mixed { pgo_hot = pg.hot[body_idx]; }
    }
    let store = store_stack_trap >= 0;
    let checked = store || library_stack_trap >= 0;
    let managed = store || a.exceptions || a.native_gc;
    let use_store_vs = store && a.optimize_store && !a.exceptions && !a.native_gc && a.collect < 0
        && fuel_trap < 0 && !a.outlining && !debug_info && !inline_body && !spectre
        && !first_memory.shared && m.imported_memories + m.memories.len <= 1 && !a.recording_layout && !recording;
    let use_base_vs = a.baseline && !managed && !recording && !pgo_mixed && !a.recording_layout && !a.outlining && !debug_info && !inline_body && a.leaves.len == 0;
    // Standalone exception modules share the virtual stack + callee-saved fast ABI:
    // every defined callee restores saved_regs in both epilogue and unwind.
    let use_eh_vs = !a.baseline && a.exceptions && !checked && a.native_program && !a.native_gc && !recording && (!pgo_mixed || pgo_hot)
        && !a.recording_layout && !debug_info && !inline_body && !spectre && a.leaves.len == 0;
    let callee_saved_calls = ((!a.baseline || use_base_vs) && (!a.exceptions || use_eh_vs) && !host_tail && !pgo_mixed && !recording) || use_store_vs;
    // Incremental compilation reuses cached bodies across edits without hashing module-wide
    // import references, so keep indirect calls conservative while a session is active.
    let indirect_safe = callee_saved_calls && !store && !vs_cached_has_import_ref(a, m) && a.first_local_label == 0;
    let controls = (managed && !use_store_vs) || body.needs_stack_restore;
    // While counting, preserve each original block. In particular do not
    // replace whole loops or combine branches in the virtual stack.
    let optimize = count_heads.len == 0 && !a.baseline && !managed && !recording && (!pgo_mixed || pgo_hot);
    // The recursive scalar lowering has multiple untracked stack frames.
    if !checked && optimize && !debug_info && x64_try_scalar(a, m, body_idx) {
        if fast_lbl >= 0 {
            x64_emit_fast_to_stack_adapter(a, m, fn_ty, fn_lbl, fast_lbl, fast_ret_kind);
        }
        return wtype::err_ok();
    }
    if recording { x64_count(a, 40 + body_idx * 8); }

    var use_vs = ((use_base_vs || use_eh_vs || (optimize && (total_locs > 0 || body.insns_len > 12 || fast_lbl >= 0))) || use_store_vs) && a.leaves.len == 0 && !debug_info && !inline_body;
    // Only give up registers when x64_try_counted_loop can replace the loop.
    // Store loops still need their per-iteration interrupt poll.
    if use_vs && optimize && body.insns_len <= 32 && m.insns[body.insns_start].opcode == 0x03 {
        let after = x64_is_counted_loop(m, body.insns_start, body.insns_start + body.insns_len);
        if after > 0 && (body.insns_start + body.insns_len - after) <= 12 { use_vs = false; }
    }
    var body_fast_ret: u8 = 0;
    if use_vs && fast_lbl >= 0 {
        body_fast_ret = fast_ret_kind;
        let tr_outline = a.cold_outlining && !recording && !debug_info && !a.recording_layout && !a.splitting && !a.outlining;
        let tr_c0 = a.code.len;
        let tr_fx0 = a.fixups.len;
        let tr_lbl0 = a.labels.len;
        if fn_ty.len1 == 0 && fast_res_slots == 0 {
            if a.exceptions && fidx < a.can_throw.len && !a.can_throw[fidx] {
                x64_call(a, fast_lbl);
                x64_xor_rr(a, false, R11, R11);
                x64_ret(a);
                if tr_outline { x64_splice_to_cold(a, fn_lbl, tr_c0, tr_fx0, tr_lbl0); }
            }
            x64_align_entry(a);
            x64_bind(a, fast_lbl);
        } else {
            // Thin stack-to-register trampoline at fn_lbl for exports, tables, and cold stubs.
            let in_bytes = x64_value_slots(m, fn_ty.start1, fn_ty.len1) * 8;
            var pushed: i64 = 0;
            var si_p: i64 = 0;
            var cum_p: i64 = 0;
            for i in 0..fn_ty.len1 {
                if m.val_types[fn_ty.start1 + i].kind == wtype::ValKind.V128 {
                    cum_p += 16;
                } else {
                    cum_p += 8;
                    if si_p >= 5 {
                        x64_push_m(a, RSP, (8 + in_bytes - cum_p + pushed) as! i32);
                        pushed += 8;
                    }
                    si_p += 1;
                }
            }
            var si: i64 = 0;
            var vi: i64 = 0;
            var cum: i64 = 0;
            for i in 0..fn_ty.len1 {
                if m.val_types[fn_ty.start1 + i].kind == wtype::ValKind.V128 {
                    cum += 16;
                    x64_movdqu_rm(a, vi as! u8, RSP, (8 + in_bytes - cum + pushed) as! i32);
                    vi += 1;
                } else {
                    cum += 8;
                    if si < 5 {
                        let is_w64 = m.val_types[fn_ty.start1 + i].kind != wtype::ValKind.I32;
                        x64_mov_rm(a, is_w64, VS_FAST_ARGS[si], RSP, (8 + in_bytes - cum + pushed) as! i32);
                    }
                    si += 1;
                }
            }
            x64_call(a, fast_lbl);
            if pushed > 0 { x64_add_ri(a, true, RSP, pushed as! i32); }
            if a.exceptions && (fidx >= a.can_throw.len || a.can_throw[fidx]) {
                let tramp_ok = x64_new_label(a);
                x64_test_rr(a, false, R11, R11);
                x64_jcc(a, CC_E, tramp_ok);
                x64_ret(a);
                x64_bind(a, tramp_ok);
            }
            x64_pop(a, R11);
            if in_bytes > 0 { x64_add_ri(a, true, RSP, in_bytes as! i32); }
            if fast_ret_kind == 2 {
                x64_push(a, RAX);
            } else if fast_ret_kind == 3 {
                x64_sub_ri(a, true, RSP, 16);
                x64_movdqu_mr(a, RSP, 0, 0);
            } else if fast_ret_kind == 4 {
                x64_push(a, RAX);
                x64_push(a, RDX);
            }
            x64_push(a, R11);
            if a.exceptions { x64_xor_rr(a, false, R11, R11); }
            x64_ret(a);
            if tr_outline { x64_splice_to_cold(a, fn_lbl, tr_c0, tr_fx0, tr_lbl0); }
            x64_align_entry(a);
            x64_bind(a, fast_lbl);
        }
    }
    let need_outline = store && a.optimize_store && a.collect_nested >= 0;
    if !recording && a.collect < 0 && a.native_collect < 0 && !need_outline && total_locs < 256 {
        var fast_offsets: i32[256] = [0; 256];
        fast_offsets[0] = 0;
        for i in total_locs {
            let vt = if i < fn_ty.len1 { m.val_types[fn_ty.start1 + i] }
                else { m.local_types[body.locals_start + i - fn_ty.len1] };
            fast_offsets[i + 1] = fast_offsets[i] + (if vt.kind == wtype::ValKind.V128 { 16 } else { 8 });
        }
        let offs = fast_offsets[..total_locs + 1];
        if use_vs {
            let rvs = reuse_vs;
            let rsc = reuse_sc;
            if rvs {
                vs_reset(rvs);
                if rsc {
                    x64_init_registers(a,rvs,rsc,m,body_idx,offs,vector_globals,roles,guard_funcs,fast_lbls,cold_stubs,
                        library_stack_trap,body_fast_ret,callee_saved_calls,indirect_safe,store,recording,debug_info,spectre);
                } else {
                    var lsc = VsInitScratch {};
                    x64_init_registers(a,rvs,lsc,m,body_idx,offs,vector_globals,roles,guard_funcs,fast_lbls,cold_stubs,
                        library_stack_trap,body_fast_ret,callee_saved_calls,indirect_safe,store,recording,debug_info,spectre);
                }
                return x64_compile_func_body(a, m, body_idx, func_lbls, traps, guards, dispatch, pgo, vector_globals,
                    store_stack_trap, fuel_trap, costs, spectre, interrupt_exit, store_slots, segments, canon_count,
                    alloc_fail, field_offsets, inline_body, library_stack_trap, debug_info, guard_funcs, cold_stubs,
                    offs, [], rvs, null, null, [], recording, optimize, store, checked, rvs.save_heights, primary64, fn_lbl, roles, fast_lbls, body_fast_ret);
            }
            var vs = X64VState {};
            var lsc = VsInitScratch {};
            x64_init_registers(a,vs,lsc,m,body_idx,offs,vector_globals,roles,guard_funcs,fast_lbls,cold_stubs,
                library_stack_trap,body_fast_ret,callee_saved_calls,indirect_safe,store,recording,debug_info,spectre);
            return x64_compile_func_body(a, m, body_idx, func_lbls, traps, guards, dispatch, pgo, vector_globals,
                store_stack_trap, fuel_trap, costs, spectre, interrupt_exit, store_slots, segments, canon_count,
                alloc_fail, field_offsets, inline_body, library_stack_trap, debug_info, guard_funcs, cold_stubs,
                offs, [], &vs, null, null, [], recording, optimize, store, checked, vs.save_heights, primary64, fn_lbl, roles, fast_lbls, body_fast_ret);
        }
        let e_nv = x64_compile_func_body(a, m, body_idx, func_lbls, traps, guards, dispatch, pgo, vector_globals,
            store_stack_trap, fuel_trap, costs, spectre, interrupt_exit, store_slots, segments, canon_count,
            alloc_fail, field_offsets, inline_body, library_stack_trap, debug_info, guard_funcs, cold_stubs,
            offs, [], null, null, null, [], recording, optimize, store, checked, controls, primary64, fn_lbl, roles, fast_lbls, 0, count_heads);
        if wtype::err_is_ok(e_nv) && fast_lbl >= 0 {
            x64_emit_fast_to_stack_adapter(a, m, fn_ty, fn_lbl, fast_lbl, fast_ret_kind);
        }
        return e_nv;
    }

    var flow = ProfileFlow {};
    var offsets: i32[>..] = [];
    var local_roots: u32[>..] = [];
    offsets.push(0);
    for i in total_locs {
        let vt = if i < fn_ty.len1 { m.val_types[fn_ty.start1 + i] }
            else { m.local_types[body.locals_start + i - fn_ty.len1] };
        offsets.push(offsets[i] + (if vt.kind == wtype::ValKind.V128 { 16 } else { 8 }));
        if (a.collect >= 0 || a.native_collect >= 0) && wval::traced_value(m,vt) { local_roots.push(offsets[i+1] as u32); }
    }
    var helpers: i64[>..] = [];
    var steps: i64[>..] = [];
    if recording && !pgo_small { pgo_unroll(m,body_idx,steps); }
    if use_vs {
        let rvs = reuse_vs;
        let rsc = reuse_sc;
        if rvs {
            vs_reset(rvs);
            if rsc {
                x64_init_registers(a,rvs,rsc,m,body_idx,offsets,vector_globals,roles,guard_funcs,fast_lbls,cold_stubs,
                    library_stack_trap,body_fast_ret,callee_saved_calls,indirect_safe,store,recording,debug_info,spectre);
            } else {
                var lsc = VsInitScratch {};
                x64_init_registers(a,rvs,lsc,m,body_idx,offsets,vector_globals,roles,guard_funcs,fast_lbls,cold_stubs,
                    library_stack_trap,body_fast_ret,callee_saved_calls,indirect_safe,store,recording,debug_info,spectre);
            }
            return x64_compile_func_body(a, m, body_idx, func_lbls, traps, guards, dispatch, pgo, vector_globals,
                store_stack_trap, fuel_trap, costs, spectre, interrupt_exit, store_slots, segments, canon_count,
                alloc_fail, field_offsets, inline_body, library_stack_trap, debug_info, guard_funcs, cold_stubs,
                offsets, local_roots, rvs, &flow, &helpers, steps, recording, optimize, store, checked, rvs.save_heights, primary64, fn_lbl, roles, fast_lbls, body_fast_ret);
        }
        var vs = X64VState {};
        var lsc = VsInitScratch {};
        x64_init_registers(a,vs,lsc,m,body_idx,offsets,vector_globals,roles,guard_funcs,fast_lbls,cold_stubs,
            library_stack_trap,body_fast_ret,callee_saved_calls,indirect_safe,store,recording,debug_info,spectre);
        return x64_compile_func_body(a, m, body_idx, func_lbls, traps, guards, dispatch, pgo, vector_globals,
            store_stack_trap, fuel_trap, costs, spectre, interrupt_exit, store_slots, segments, canon_count,
            alloc_fail, field_offsets, inline_body, library_stack_trap, debug_info, guard_funcs, cold_stubs,
            offsets, local_roots, &vs, &flow, &helpers, steps, recording, optimize, store, checked, vs.save_heights, primary64, fn_lbl, roles, fast_lbls, body_fast_ret);
    }
    let e_gen = x64_compile_func_body(a, m, body_idx, func_lbls, traps, guards, dispatch, pgo, vector_globals,
        store_stack_trap, fuel_trap, costs, spectre, interrupt_exit, store_slots, segments, canon_count,
        alloc_fail, field_offsets, inline_body, library_stack_trap, debug_info, guard_funcs, cold_stubs,
        offsets, local_roots, null, &flow, &helpers, steps, recording, optimize, store, checked, controls, primary64, fn_lbl, roles, fast_lbls, 0, count_heads);
    if wtype::err_is_ok(e_gen) && fast_lbl >= 0 {
        x64_emit_fast_to_stack_adapter(a, m, fn_ty, fn_lbl, fast_lbl, fast_ret_kind);
    }
    return e_gen;
}

fn x64_emit_fast_to_stack_adapter(
    a: X64Asm&,
    m: const wdec::Module&,
    fn_ty: wtype::SubTypeRec,
    fn_lbl: i64,
    fast_lbl: i64,
    fast_ret_kind: u8,
) {
    x64_bind(a, fast_lbl);
    var total_s: i64 = 0;
    for i in 0..fn_ty.len1 {
        if m.val_types[fn_ty.start1 + i].kind != wtype::ValKind.V128 { total_s += 1; }
    }
    let extra_s = if total_s > 5 { total_s - 5 } else { 0 };
    var si: i64 = 0;
    var vi: i64 = 0;
    var pushed: i64 = 0;
    for i in 0..fn_ty.len1 {
        if m.val_types[fn_ty.start1 + i].kind == wtype::ValKind.V128 {
            x64_sub_ri(a, true, RSP, 16);
            x64_movdqu_mr(a, RSP, 0, vi as! u8);
            vi += 1;
            pushed += 16;
        } else {
            if si < 5 {
                x64_push(a, VS_FAST_ARGS[si]);
            } else {
                let ei = si - 5;
                x64_push_m(a, RSP, (8 + (extra_s - 1 - ei) * 8 + pushed) as! i32);
            }
            si += 1;
            pushed += 8;
        }
    }
    x64_call(a, fn_lbl);
    if fast_ret_kind == 2 {
        x64_pop(a, RAX);
        if fn_ty.len2 == 1 && m.val_types[fn_ty.start2].kind == wtype::ValKind.I32 {
            x64_mov_rr(a, false, RAX, RAX);
        }
    }
    else if fast_ret_kind == 3 { x64_movdqu_rm(a, 0, RSP, 0); x64_add_ri(a, true, RSP, 16); }
    else if fast_ret_kind == 4 { x64_pop(a, RDX); x64_pop(a, RAX); }
    x64_ret(a);
}

fn eval_simple_const_u64(m: const wdec::Module&, expr: wdec::ExprSpan) -> u64 {
    for i in expr.start..expr.start + expr.len {
        let ins = m.insns[i];
        if ins.opcode == 0x41 { return ins.a; }
        if ins.opcode == 0x42 { return ins.u64_val; }
        if ins.opcode == 0x43 { return ins.a; }
        if ins.opcode == 0x44 { return ins.u64_val; }
        if ins.opcode == 0xd2 { return (ins.a as u64)+1; }
    }
    return 0;
}

fn x64_init_vector_global(a: X64Asm&, m: const wdec::Module&, i: i64, offsets: const u32[:]) {
    let g = m.globals[i];
    let ins = m.insns[g.init.start];
    let off = offsets[m.imported_globals+i] as i32;
    if ins.opcode == 0x23 {
        store_vector_global(a,offsets[ins.a],ins.a < m.imported_globals,false);
        x64_vector_move(a,true,0,R15,off);
    } else {
        x64_mov_ri64(a,RAX,ins.u64_val);
        x64_mov_mr(a,true,R15,off,RAX);
        x64_mov_ri64(a,RAX,ins.u64_val2);
        x64_mov_mr(a,true,R15,off+8,RAX);
    }
}

fn x64_init_globals(a: X64Asm&, m: const wdec::Module&, offsets: const u32[:]) {
    for g,i in m.globals {
        if g.ty.value.kind == wtype::ValKind.V128 {
            x64_init_vector_global(a,m,i,offsets);
        } else {
            x64_mov_ri64(a,RAX,eval_simple_const_u64(m,g.init));
            x64_mov_mr(a,true,R14,((m.imported_globals+i)*8) as i32,RAX);
        }
    }
}

// The first two words match the host view descriptor. Owned memories
// use the third word for the reserved capacity in bytes.
fn x64_extra_offset(a: const X64Asm&, index: u32) -> i32 {
    if index == 0 && !a.native_program { return XL_MEMORY; }
    return a.extra_end-24*(index as i32);
}

fn x64_map_extra(a: X64Asm&, cap: u64, trap: i64) {
    x64_mov_ri32(a,RAX,9);
    x64_xor_rr(a,false,RDI,RDI);
    x64_mov_ri64(a,RSI,cap);
    x64_mov_ri32(a,RDX,3);
    x64_mov_ri32(a,R10,0x4022);
    x64_mov_ri64(a,R8,0xffffffffffffffff);
    x64_xor_rr(a,false,R9,R9);
    x64_syscall(a);
    x64_cmp_ri(a,true,RAX,-4095);
    x64_jcc(a,CC_AE,trap);
}

fn x64_init_extra(a: X64Asm&, m: const wdec::Module&, roles: const u8[:], trap: i64) {
    if a.exceptions {
        x64_map_extra(a,(a.exception_bytes as u64)+NATIVE_EXN_HEADER,trap);
        x64_mov_mr(a,true,R15,a.exception_offset,RAX);
    }
    if m.memories.len <= 1 { return; }
    if a.native_program {
        x64_mov_mr(a,true,R15,a.extra_end,R12);
        x64_mov_mr(a,true,R15,a.extra_end+8,R13);
    }
    for i in 1..m.memories.len {
        if i < roles.len && roles[i] != 0 { continue; }
        let off = x64_extra_offset(a,i as u32);
        let cap,ok = extra_capacity(m,i);
        if !ok { x64_jmp(a,trap); continue; }
        if cap > 0 {
            x64_map_extra(a,cap,trap);
        } else { x64_xor_rr(a,false,RAX,RAX); }
        x64_mov_mr(a,true,R15,off,RAX);
        x64_mov_ri64(a,RAX,m.memories[i].limits.min<<m.memories[i].page_size_log2);
        x64_mov_mr(a,true,R15,off+8,RAX);
        x64_mov_ri64(a,RAX,cap);
        x64_mov_mr(a,true,R15,off+16,RAX);
    }
}

fn x64_extra_pages(a: X64Asm&, m: const wdec::Module&, index: u32, grow: bool) {
    let mt = m.memories[index];
    let shift = mt.page_size_log2;
    let wide = mt.index_type == wtype::IndexType.I64;
    let off = x64_extra_offset(a,index);
    x64_mov_rr(a,true,RAX,R13);
    if shift != 0 { x64_shift_imm(a,true,5,RAX,shift); }
    if grow {
        let failed = x64_new_label(a);
        let done = x64_new_label(a);
        x64_pop(a,RCX);
        if !wide { x64_mov_rr(a,false,RCX,RCX); }
        x64_mov_rm(a,true,RDX,R15,off+16);
        x64_sub_rr(a,true,RDX,R13);
        if shift != 0 { x64_shift_imm(a,true,5,RDX,shift); }
        x64_cmp_rr(a,true,RCX,RDX);
        x64_jcc(a,CC_A,failed);
        if shift != 0 { x64_shift_imm(a,true,4,RCX,shift); }
        x64_add_rr(a,true,RCX,R13);
        x64_mov_mr(a,true,R15,off+8,RCX);
        x64_jmp(a,done);
        x64_bind(a,failed);
        x64_mov_ri64(a,RAX,if wide { 0xffffffffffffffff } else { 0xffffffff });
        x64_bind(a,done);
    }
    x64_push(a,RAX);
}

// Native instances have a closed type universe. Use the same field
// layouts, packed references and constructor code as a managed Store.
fn x64_heap_plan(a: X64Asm&, m: const wdec::Module&, plan: StorePlan&) -> bool {
    for ins in m.insns {
        if (ins.opcode>>8) == 0xfb { a.native_gc = true; break; }
    }
    if !a.native_gc { return true; }
    var types: u8[>..] = [];
    var sigs: u8[>..] = [];
    if !store_types(m,plan,types,sigs) { return false; }
    for ty,i in m.subtypes {
        let kind: u32 = if ty.comp_kind == wtype::CompositeKind.Array { 2 } else { 0 };
        plan.slots.push(((i as u32)<<3)|kind);
    }
    for el in m.elements {
        if el.mode == wdec::SegmentModeKind.Passive {
            plan.elem_offsets.push(plan.elem_bytes);
            plan.elem_bytes += 8*el.items_len;
        } else { plan.elem_offsets.push(-1); }
    }
    // Leave room to select a pair of semispaces within a single
    // compressed reference window, even if mmap straddles a boundary.
    a.gc_reserve_bytes = 128+(plan.elem_bytes as u64)+4*NATIVE_HEAP_MAX+16;
    return true;
}

fn x64_heap_init(a: X64Asm&, m: const wdec::Module&, plan: const StorePlan&,
    traps: X64Traps, failed: i64, spectre: bool) -> bool {
    if !a.native_gc { return true; }
    x64_map_extra(a,a.gc_reserve_bytes,failed);
    x64_mov_mr(a,true,R15,a.gc_state,RAX);
    x64_mov_ri32(a,RDX,0);
    x64_mov_mr(a,true,R15,a.gc_state+16,RDX);
    x64_lea_disp(a,RDX,RAX,128);
    x64_mov_mr(a,true,R15,a.gc_elements,RDX);
    x64_add_ri(a,true,RDX,plan.elem_bytes as i32);
    let aligned = x64_new_label(a);
    x64_lea_disp(a,RCX,RDX,(2*NATIVE_HEAP_MAX) as i32);
    x64_mov_ri64(a,R10,0xfffffffe00000000);
    x64_and_rr(a,true,RCX,R10);
    x64_cmp_rr(a,true,RDX,RCX);
    x64_jcc(a,CC_A,aligned);
    x64_lea_disp(a,RDX,RCX,8);
    x64_bind(a,aligned);
    x64_mov_mr(a,true,RAX,16,RCX);
    x64_mov_mr(a,true,RAX,0,RDX);
    x64_mov_mr(a,true,RAX,24,RDX);
    x64_add_ri(a,true,RDX,NATIVE_HEAP_MAX as i32);
    x64_mov_mr(a,true,RAX,8,RDX);
    x64_mov_mr(a,true,RAX,32,RDX);
    for g,i in m.globals {
        if g.ty.value.kind == wtype::ValKind.V128 {
            x64_init_vector_global(a,m,i,plan.vectors);
            continue;
        }
        if !store_const_expr(a,m,g.init,plan,failed,traps.bad_call,spectre) { return false; }
        x64_mov_mr(a,true,R14,((m.imported_globals+i)*8) as i32,RAX);
    }
    if !store_init_tables(a,m,traps.table_bounds,spectre,plan,failed,traps.bad_call) { return false; }
    if m.root_maps_complete {
        // Initializers may already have allocated more than the soft
        // limit. The next guest allocation then triggers collection.
        x64_mov_rm(a,true,RAX,R15,a.gc_state);
        x64_mov_rm(a,true,RDX,RAX,24);
        x64_add_ri(a,true,RDX,NATIVE_HEAP_INIT);
        x64_mov_mr(a,true,RAX,8,RDX);
    }
    return true;
}

fn x64_init_drop_flags(a: X64Asm&, m: const wdec::Module&) {
    let total = m.elements.len+m.data.len;
    if total == 0 { return; }
    if a.native_program {
        x64_lea_disp(a,RDI,R15,segment_base(a,m) as i32);
        x64_mov_ri32(a,RCX,total as u32);
        x64_mov_ri32(a,RAX,0);
        a.code.append([0xf3,0xaa]); // rep stosb
    }
    for el,i in m.elements {
        if el.mode != wdec::SegmentModeKind.Passive { store_segment_drop(a,m,i as u32); }
    }
    for d,i in m.data {
        if d.mode != wdec::SegmentModeKind.Passive { store_segment_drop(a,m,(m.elements.len+i) as u32); }
    }
}


fn x64_data_literal(a: X64Asm&, bytes: const u8[:], pic: bool, reload_count: bool) {
    let ro = x64_add_rodata(a,bytes);
    if pic { x64_lea_rip(a,RSI,2,ro); }
    else { x64_mov_rodata_addr(a,RSI,ro); }
    // The full length is still in RCX for an unsplit segment.
    if reload_count { x64_mov_ri32(a,RCX,bytes.len as u32); }
    a.code.append([0xf3,0xa4]); // rep movsb
}

fn x64_init_data(a: X64Asm&, m: const wdec::Module&, pic: bool, trap: i64) {
    for d in m.data {
        if d.mode != wdec::SegmentModeKind.Active { continue; }
        let bytes = wdec::mod_slice(m, d.bytes);
        let start = eval_simple_const_u64(m, d.offset_expr);
        // Check the logical length, including for a partial host page or an empty segment.
        x64_mov_ri64(a, RDI, start);
        x64_mov_rr(a, true, RAX, RDI);
        x64_mov_ri64(a, RCX, bytes.len as u64);
        x64_add_rr(a, true, RAX, RCX);
        x64_jcc(a, CC_B, trap);
        if d.mem_idx != 0 {
            let off = x64_extra_offset(a,d.mem_idx);
            x64_mov_rm(a,true,R9,R15,off);
            x64_mov_rm(a,true,R10,R15,off+8);
        }
        x64_cmp_rr(a,true,RAX,if d.mem_idx == 0 { R13 } else { R10 });
        x64_jcc(a, CC_A, trap);
        if bytes.len == 0 { continue; }
        x64_add_rr(a,true,RDI,if d.mem_idx == 0 { R12 } else { R9 });
        // A repeated word also covers byte fills, UTF-16 pairs and RGBA pixels.
        // Keep literal edges intact. Even zero runs must overwrite earlier segments.
        var literal: i64 = 0;
        var i: i64 = 0;
        while i+128 <= bytes.len {
            // Every qualifying run starting in the first 15 words must
            // include both of the last two. Skip those starts on a mismatch.
            if binary::u64le(bytes,i+112) != binary::u64le(bytes,i+120) {
                i += 120;
                continue;
            }
            let word = binary::u64le(bytes,i);
            var end = i+8;
            while end+8 <= bytes.len && binary::u64le(bytes,end) == word { end += 8; }
            if end-i >= 128 {
                if literal < i { x64_data_literal(a,bytes[literal..i],pic,true); }
                x64_mov_ri64(a,RAX,word);
                x64_mov_ri32(a,RCX,((end-i)/8) as u32);
                a.code.append([0xf3,0x48,0xab]); // rep stosq
                literal = end;
            }
            i = end;
        }
        if literal < bytes.len { x64_data_literal(a,bytes[literal..],pic,literal != 0); }
    }
}

fn x64_init_memory(a: X64Asm&, m: const wdec::Module&, guards: bool, trap_lbl: i64, private_host: bool,
    limit_trap: i64 = -1, too_large: i64 = -1) -> u64 {
    let library = limit_trap >= 0;
    let shift: u8 = if m.memories.len > 0 { m.memories[0].page_size_log2 } else { 16 };
    let init_pages: u64 = if m.memories.len == 0 { 0 } else { m.memories[0].limits.min };
    var reserve_bytes: u64 = 0;
    var guard_window: u64 = 0x200010000;
    if library {
        if m.memories.len == 0 || (!guards && m.memories[0].limits.has_max && m.memories[0].limits.max == 0) {
            x64_mov_ri32(a,R12,0);
            x64_mov_ri32(a,R13,0);
            return 0;
        }
        xl_reservation(a,m,guards,limit_trap,too_large);
    } else {
        var max_pages: u64 = (67108864 as u64)>>shift;
        if m.memories.len > 0 {
            // goosew partitions memory64 into fixed regions. Private hosts
            // need larger regions for Store images and native component frames.
            if m.memories[0].limits.has_max {
                max_pages = m.memories[0].limits.max;
                let cap = (if private_host { 549755813888 as u64 } else { 8796093022208 as u64 })>>shift;
                if max_pages > cap { max_pages = cap; }
            }
            let init_lim: u64 = if a.implicit_guards64 { ((0xffffffffffffffff as u64) - 131072 - MEM64_GUARD_TAIL) >> shift }
                else { ((0xffffffffffffffff as u64) - 131072) >> shift };
            if init_pages > init_lim {
                x64_jmp(a,trap_lbl);
                return 0;
            }
            if init_pages > max_pages { max_pages = init_pages; }
        }
        reserve_bytes = if a.implicit_guards { 0x200010000 as u64 } else { (if max_pages > 0 { max_pages } else { 1 }) << shift };
        let tail64: u64 = if a.implicit_guards64 { MEM64_GUARD_TAIL } else { 0 };
        guard_window = if a.implicit_guards64 { reserve_bytes + tail64 } else { 0x200010000 as u64 };
        x64_mov_ri64(a, RAX, max_pages);
        x64_mov_mr(a, true, R15, 8, RAX);
        let align_pad: u64 = if x64_huge_pages && !library { 2097152 } else { 0 };
        x64_mov_ri64(a, RSI, (if guards { reserve_bytes + 131072 } else { reserve_bytes }) + tail64 + align_pad);
    }
    x64_mov_ri64(a, RAX, init_pages);
    x64_mov_mr(a, true, R15, 0, RAX);
    // With guards, reserve PROT_NONE on both sides and past the current
    // end. Sparse standalone reservations (>= 64 MiB) also map PROT_NONE
    // with incremental mprotect on memory.grow so THP does not zero-fault
    // gigabytes of unused address space on startup.
    let precommit_rw = guards && private_host && !library && !a.implicit_guards && !a.implicit_guards64 && reserve_bytes > 0;
    let lazy_commit = !library && !precommit_rw && (guards || a.implicit_guards || a.implicit_guards64 || reserve_bytes >= 67108864);
    // A library reserves its caller's whole limit up front. Under the default
    // overcommit heuristic a charged mapping larger than RAM is refused.
    let use_noreserve = library || private_host || a.implicit_guards64 || reserve_bytes >= 67108864;
    x64_mov_ri32(a, RAX, 9);
    x64_xor_rr(a, false, RDI, RDI);
    x64_mov_ri32(a, RDX, if lazy_commit || (guards && !precommit_rw) { 0 } else { 3 });
    x64_mov_ri32(a, R10, if use_noreserve { 0x4022 } else { 0x22 }); // MAP_NORESERVE for sparse regions
    x64_mov_ri64(a, R8, 0xFFFFFFFFFFFFFFFF);
    x64_xor_rr(a, false, R9, R9);
    x64_syscall(a);
    x64_cmp_ri(a, true, RAX, -4095);
    x64_jcc(a, CC_AE, trap_lbl);
    x64_mov_rr(a, true, R12, RAX);
    if x64_huge_pages && !library && !precommit_rw {
        if guards { x64_add_ri(a, true, R12, 65536); }
        x64_add_ri(a, true, R12, 2097151);
        x64_mov_ri64(a, RAX, 0xFFFFFFFFFFE00000 as u64);
        x64_and_rr(a, true, R12, RAX);
        if guards { x64_add_ri(a, true, R12, -65536); }
    }
    if library {
        // Record the whole mapping before mprotect or initialization can fail.
        x64_mov_mr(a,true,R15,XL_RESERVED,RSI);
        x64_lea_disp(a,RDX,R12,if guards { 65536 } else { 0 });
        x64_mov_mr(a,true,R15,XL_MEMORY,RDX);
    }
    x64_mov_ri64(a, R13, init_pages << shift);
    if a.free_r13_r14 || a.free_r13 { x64_mov_mr(a, true, R15, a.mem0_len_slot, R13); }
    if guards {
        if precommit_rw {
            // Lower 64 KiB PROT_NONE guard page.
            x64_mov_ri32(a, RAX, 10);
            x64_mov_rr(a, true, RDI, R12);
            x64_mov_ri32(a, RSI, 65536);
            x64_xor_rr(a, false, RDX, RDX);
            x64_syscall(a);
            x64_test_rr(a, true, RAX, RAX);
            x64_jcc(a, CC_NE, trap_lbl);
            x64_add_ri(a, true, R12, 65536);
            // Upper 64 KiB PROT_NONE guard page.
            x64_mov_ri32(a, RAX, 10);
            x64_mov_ri64(a, RDI, reserve_bytes);
            x64_add_rr(a, true, RDI, R12);
            x64_mov_ri32(a, RSI, 65536);
            x64_xor_rr(a, false, RDX, RDX);
            x64_syscall(a);
            x64_test_rr(a, true, RAX, RAX);
            x64_jcc(a, CC_NE, trap_lbl);
        } else {
            x64_add_ri(a, true, R12, 65536);
            if init_pages > 0 {
                x64_mov_rr(a, true, RDI, R12);
                x64_mov_rr(a, true, RSI, R13);
                x64_mprotect_rw(a, trap_lbl);
            }
        }
    } else if lazy_commit && init_pages > 0 {
        x64_mov_rr(a, true, RDI, R12);
        x64_mov_rr(a, true, RSI, R13);
        x64_mprotect_rw(a, trap_lbl);
    }
    if !library && reserve_bytes >= 67108864 {
        // Disable Transparent Huge Pages on sparse regions so touching a
        // single 4 KiB page does not zero-fault a 2 MiB huge page.
        x64_mov_ri32(a, RAX, 28); // SYS_madvise
        x64_mov_rr(a, true, RDI, R12);
        x64_mov_ri64(a, RSI, reserve_bytes);
        // --huge-pages asks for the opposite.
        x64_mov_ri32(a, RDX, if x64_huge_pages { 14 } else { 15 }); // MADV_(NO)HUGEPAGE
        x64_syscall(a);
    } else if library && m.memories.len > 0 && m.memories[0].index_type == wtype::IndexType.I64 {
        x64_mov_ri32(a, RAX, 28); // SYS_madvise
        x64_lea_disp(a, RDI, R12, if guards { -65536 } else { 0 });
        x64_mov_rm(a, true, RSI, R15, XL_RESERVED);
        x64_mov_ri32(a, RDX, 15); // MADV_NOHUGEPAGE
        x64_syscall(a);
    }
    return guard_window;
}

// --huge-pages: move the program's own code onto huge pages. The range ends
// before this startup code, and a kernel without them changes nothing.
fn x64_huge_text(a: X64Asm&) {
    let page: u64 = 2097152;
    let start = ELF_BASE_VADDR;
    var end = (ELF_CODE_VADDR + (a.code.len as u64)) & ~(page - 1);
    if x64_hot_code > 0 { end = min(end, (ELF_CODE_VADDR + (x64_hot_code as u64) + page - 1) & ~(page - 1)); }
    if end <= start { return; }
    let len = end - start;
    let done = x64_new_label(a);
    if a.snapshot_slot >= 0 {
        // A light image does too little for it.
        x64_lea_rip(a, RAX, 2, a.snapshot_slot + 24);
        x64_mov_rm(a, true, RAX, RAX, 0);
        x64_test_rr(a, true, RAX, RAX);
        x64_jcc(a, CC_NE, done);
    }
    x64_mov_ri32(a, RAX, 9); // SYS_mmap
    x64_xor_rr(a, false, RDI, RDI);
    x64_mov_ri64(a, RSI, len + page);
    x64_mov_ri32(a, RDX, 3);
    x64_mov_ri32(a, R10, 0x22);
    x64_mov_ri64(a, R8, 0xFFFFFFFFFFFFFFFF);
    x64_xor_rr(a, false, R9, R9);
    x64_syscall(a);
    x64_cmp_ri(a, true, RAX, -4095);
    x64_jcc(a, CC_AE, done);
    x64_add_ri(a, true, RAX, (page - 1) as i32);
    x64_mov_ri64(a, RBX, ~(page - 1));
    x64_and_rr(a, true, RBX, RAX);
    x64_mov_rr(a, true, RDI, RBX);
    x64_mov_ri64(a, RSI, len);
    x64_mov_ri32(a, RDX, 14); // MADV_HUGEPAGE
    x64_mov_ri32(a, RAX, 28);
    x64_syscall(a);
    x64_test_rr(a, true, RAX, RAX);
    x64_jcc(a, CC_NE, done);
    x64_mov_ri64(a, RSI, start);
    x64_mov_rr(a, true, RDI, RBX);
    x64_mov_ri64(a, RCX, len);
    a.code.append([0xf3 as u8, 0xa4 as u8]); // rep movsb
    x64_mov_rr(a, true, RDI, RBX);
    x64_mov_ri64(a, RSI, len);
    x64_mov_ri32(a, RDX, 5);
    x64_mov_ri32(a, RAX, 10); // SYS_mprotect(PROT_READ | PROT_EXEC)
    x64_syscall(a);
    x64_test_rr(a, true, RAX, RAX);
    x64_jcc(a, CC_NE, done);
    x64_mov_rr(a, true, RDI, RBX);
    x64_mov_ri64(a, RSI, len);
    x64_mov_ri64(a, RDX, len);
    x64_mov_ri32(a, R10, 3); // MREMAP_MAYMOVE | MREMAP_FIXED
    x64_mov_ri64(a, R8, start);
    x64_mov_ri32(a, RAX, 25); // SYS_mremap
    x64_syscall(a);
    x64_bind(a, done);
}

// Install Linux x86-64 SIGSEGV handler for standalone implicit guard pages.
// Faults inside [ucontext.R12, ucontext.R12 + guard_window) redirect to bounds_trap;
// any other SIGSEGV resets SIG_DFL and re-executes so real faults still crash cleanly.
fn x64_install_guard_sigsegv(a: X64Asm&, bounds_trap: i64, guard_window: u64 = 0x200010000) {
    let handler = x64_new_label(a);
    let restorer = x64_new_label(a);
    let not_ours = x64_new_label(a);
    let done = x64_new_label(a);
    x64_sub_ri(a, true, RSP, 32);
    x64_lea_rip(a, RAX, 0, handler);
    x64_mov_mr(a, true, RSP, 0, RAX);
    x64_mov_mi32(a, true, RSP, 8, 0x04000004); // SA_SIGINFO | SA_RESTORER
    x64_lea_rip(a, RAX, 0, restorer);
    x64_mov_mr(a, true, RSP, 16, RAX);
    x64_xor_rr(a, false, RAX, RAX);
    x64_mov_mr(a, true, RSP, 24, RAX);
    x64_mov_ri32(a, RDI, 11); // SIGSEGV
    x64_mov_rr(a, true, RSI, RSP);
    x64_xor_rr(a, false, RDX, RDX);
    x64_mov_ri32(a, R10, 8);
    x64_mov_ri32(a, RAX, 13); // SYS_rt_sigaction
    x64_syscall(a);
    x64_add_ri(a, true, RSP, 32);
    x64_test_rr(a, true, RAX, RAX);
    x64_jcc(a, CC_NE, bounds_trap);
    x64_jmp(a, done);

    x64_bind(a, restorer);
    x64_mov_ri32(a, RAX, 15); // SYS_rt_sigreturn
    x64_syscall(a);
    x64_ud2(a);

    x64_bind(a, handler);
    x64_cmp_mi8(a, false, RSI, 8, 0); // si_code > 0 (kernel hardware fault)
    x64_jcc(a, CC_LE, not_ours);
    x64_mov_rm(a, true, RAX, RSI, 16); // si_addr
    x64_mov_rm(a, true, RCX, RDX, 72); // uc_mcontext.gregs[REG_R12]
    x64_sub_rr(a, true, RAX, RCX);
    x64_mov_ri64(a, R8, guard_window);
    x64_cmp_rr(a, true, RAX, R8);
    x64_jcc(a, CC_AE, not_ours);
    x64_lea_rip(a, RAX, 0, bounds_trap);
    x64_mov_mr(a, true, RDX, 168, RAX); // uc_mcontext.gregs[REG_RIP]
    x64_ret(a);

    x64_bind(a, not_ours);
    x64_sub_ri(a, true, RSP, 32);
    x64_xor_rr(a, false, RAX, RAX);
    x64_mov_mr(a, true, RSP, 0, RAX);
    x64_mov_mr(a, true, RSP, 8, RAX);
    x64_mov_mr(a, true, RSP, 16, RAX);
    x64_mov_mr(a, true, RSP, 24, RAX);
    x64_mov_ri32(a, RDI, 11);
    x64_mov_rr(a, true, RSI, RSP);
    x64_xor_rr(a, false, RDX, RDX);
    x64_mov_ri32(a, R10, 8);
    x64_mov_ri32(a, RAX, 13);
    x64_syscall(a);
    x64_add_ri(a, true, RSP, 32);
    x64_ret(a);

    x64_bind(a, done);
}

// Find what an importer of env::wt_snapshot needs, and refuse state that an
// image does not hold: reference values, other memories and the Wasm heap.
fn x64_plan_snapshot(a: X64Asm&, m: const wdec::Module&, profiling: bool) -> wtype::Error {
    var used = false;
    for imp in m.imports {
        if wdec::mod_slice(m, imp.module_span) == "env" && (wdec::mod_slice(m, imp.name_span) == "wt_snapshot" || wdec::mod_slice(m, imp.name_span) == "wt_snapshot_light") { used = true; }
    }
    if !used { return wtype::err_ok(); }
    var meta: i64 = -1;
    var count: i64 = -1;
    for ex in m.exports {
        let name = wdec::mod_slice(m, ex.name);
        if ex.kind == wtype::ExternalKind.Func && name == "wt_resume" {
            let idx, _ = wdec::mod_func_type_idx(m, ex.index);
            if m.subtypes[idx].len1 == 0 && m.subtypes[idx].len2 == 0 { a.snapshot_resume = ex.index as i64; }
        } else if ex.kind == wtype::ExternalKind.Global && ex.index >= m.imported_globals {
            let g = m.globals[ex.index - m.imported_globals];
            if name == "goose.region_meta" { meta = eval_simple_const_u64(m, g.init) as i64; }
            if name == "goose.region_count" { count = eval_simple_const_u64(m, g.init) as i64; }
        }
    }
    if a.snapshot_resume < 0 {
        return wtype::err_new(wtype::ErrorKind.Link, "wt_snapshot needs an exported function wt_resume without parameters and results");
    }
    if profiling { return wtype::err_new(wtype::ErrorKind.Link, "wt_snapshot does not support --pgo-gen"); }
    if HOST_MODULE.len > 0 { return wtype::err_new(wtype::ErrorKind.Link, "wt_snapshot does not support --host"); }
    if m.memories.len != 1 || m.imported_memories != 0 || a.native_gc || a.exceptions || a.platform_call >= 0 ||
        x64_module_has_gc(m) {
        return wtype::err_new(wtype::ErrorKind.Link, "wt_snapshot supports one memory and no exceptions or garbage collection");
    }
    for g in m.globals {
        let kind = g.ty.value.kind;
        if g.ty.mutable && kind != wtype::ValKind.I32 && kind != wtype::ValKind.I64 && kind != wtype::ValKind.F32 && kind != wtype::ValKind.F64 {
            return wtype::err_new(wtype::ErrorKind.Link, "wt_snapshot supports only number globals");
        }
    }
    if meta >= 0 && count > 0 { a.region_meta = meta; a.region_count = count; }
    let empty: u8[32] = [0; 32];
    a.snapshot_slot = x64_add_rodata(a, empty);
    return wtype::err_ok();
}

// Give a --host module memory of its own for the life of the program. One
// mapping holds its context, its globals and then its linear memory.
fn x64_host_state(a: X64Asm&, lib: const wdec::Module&, start: i64, fail: i64) -> wtype::Error {
    var pages: u64 = 0;
    var most: u64 = 0;
    if lib.memories.len > 0 {
        let limits = lib.memories[0].limits;
        pages = limits.min;
        most = if limits.has_max && limits.max < 1048576 { limits.max } else { 1048576 }; // 64 GiB
        if pages > most { return wtype::err_new(wtype::ErrorKind.Link, "the --host module's memory is too large"); }
    }
    x64_push(a, R12); x64_push(a, R13); x64_push(a, R14); x64_push(a, R15);
    x64_mov_ri32(a, RAX, 9);
    x64_xor_rr(a, false, RDI, RDI);
    x64_mov_ri64(a, RSI, (most << 16) + 4096);
    x64_mov_ri32(a, RDX, 3);
    x64_mov_ri32(a, R10, 0x4022); // private, anonymous, no reserve
    x64_mov_ri64(a, R8, 0xFFFFFFFFFFFFFFFF);
    x64_xor_rr(a, false, R9, R9);
    x64_syscall(a);
    x64_cmp_ri(a, true, RAX, -4095);
    x64_jcc(a, CC_AE, fail);
    x64_mov_mr(a, true, R15, HOST_STATE, RAX);
    x64_mov_rm(a, true, RCX, R15, HW_CAPS_SLOT);
    x64_mov_rr(a, true, R15, RAX);
    x64_mov_mr(a, true, R15, HW_CAPS_SLOT, RCX);
    x64_lea_disp(a, R14, R15, CTX_BYTES);
    x64_lea_disp(a, R12, R15, 4096);
    x64_mov_ri64(a, RAX, pages);
    x64_mov_mr(a, true, R15, 0, RAX);
    x64_mov_ri64(a, RAX, most);
    x64_mov_mr(a, true, R15, 8, RAX);
    x64_mov_ri64(a, R13, pages << 16);
    x64_mov_mr(a, true, R15, HOST_SIZE, R13);
    for g, i in lib.globals {
        x64_mov_ri64(a, RAX, eval_simple_const_u64(lib, g.init));
        x64_mov_mr(a, true, R14, (i * 8) as i32, RAX);
    }
    x64_init_data(a, lib, false, fail);
    x64_pop(a, R15); x64_pop(a, R14); x64_pop(a, R13); x64_pop(a, R12);
    if start >= 0 {
        host_enter(a);
        x64_call(a, start);
        host_leave(a);
    }
    x64_ret(a);
    return wtype::err_ok();
}

// Use the same backend for guest code and private, separately compiled Goose
// support code. Keep label spaces separate and expose only explicit bindings.
fn x64_link_support(a: X64Asm&, bytes: const u8[:], traps: X64Traps, exit_lbl: i64, code: SupportCode&,
                    process: bool, m: const wdec::Module&, functions: const i64[:], wrappers: i64[>..]&, thread: i64 = -1, standalone: bool = false, host: bool = false) -> wtype::Error {
    let guest_free_r13 = a.free_r13;
    a.free_r13 = false;
    var lib = wdec::Module {};
    let features = wtype::features_all_phase3_core();
    let limits = wtype::limits_default();
    let ed = wdec::decode_module(bytes, features, limits, lib);
    if !wtype::err_is_ok(ed) { return ed; }
    let ev = wval::validate_for_codegen(lib, features, limits);
    if !wtype::err_is_ok(ev) { return ev; }
    if host {
        let known = check_host_module(lib);
        if !wtype::err_is_ok(known) { return known; }
    }
    var labels: i64[>..] = [];
    for _ in wdec::mod_total_funcs(lib) { labels.push(x64_new_label(a)); }
    code.failure = x64_emit_trap_stub(a, exit_lbl, "Host: host failure\n");
    code.init = x64_new_label(a);
    var reserve: i64 = -1;
    var reserve_wide = false;
    if process {
        for ex in m.exports {
            if ex.kind != wtype::ExternalKind.Func || wdec::mod_slice(m, ex.name) != "goose.reserve" { continue; }
            let idx, _ = wdec::mod_func_type_idx(m, ex.index);
            let ty = m.subtypes[idx];
            if ty.len1 == 2 && ty.len2 == 1 && ex.index >= m.imported_funcs {
                let k = m.val_types[ty.start1].kind;
                if (k == wtype::ValKind.I32 || k == wtype::ValKind.I64) &&
                    m.val_types[ty.start1 + 1].kind == k && m.val_types[ty.start2].kind == k {
                    reserve = functions[ex.index];
                    reserve_wide = k == wtype::ValKind.I64;
                }
            }
        }
        if x64_optimize && reserve >= 0 {
            if a.callback < 0 { a.callback = x64_new_label(a); }
            reserve = a.callback;
        }
        wrappers.resize(m.imports.len, -1);
    }
    var needed: bool[>..] = [];
    if lib.tables.len == 0 && lib.elements.len == 0 && !lib.has_start {
        needed.resize(wdec::mod_total_funcs(lib), false);
    }
    for ex in lib.exports {
        if ex.kind != wtype::ExternalKind.Func { continue; }
        let name = wdec::mod_slice(lib, ex.name);
        if process && ((host && host_import(name)) || (!host && process_import(name)) || (!host && a.platform_call >= 0 && name == "wt_cli_message")) {
            let idx, _ = wdec::mod_func_type_idx(lib, ex.index);
            let ty = lib.subtypes[idx];
            for imp, i in m.imports {
                if imp.kind != wdec::ImportKindTag.Func && imp.kind != wdec::ImportKindTag.ExactFunc { continue; }
                if wdec::mod_slice(m, imp.module_span) != "env" || wdec::mod_slice(m, imp.name_span) != name { continue; }
                if host && !host_types_match(m, imp, lib, ex.index) {
                    return wtype::err_new(wtype::ErrorKind.Link, "the program and the --host module declare a function differently");
                }
                if name == "wt_shutdown_control" && thread >= 0 { a.signal_state = true; }
                wrappers[i] = x64_new_label(a);
                x64_bind(a, wrappers[i]);
                process_call(a, m, imp, if host { -1 } else { code.init }, labels[ex.index], ty.len1, ty.len2 > 0, code.failure, guest_free_r13);
                if needed.len > 0 { needed[ex.index] = true; }
            }
        }
        if process && name == "snapshot_restore" && a.snapshot_slot >= 0 {
            a.snapshot_restore = labels[ex.index];
            a.snapshot_init = code.init;
            if needed.len > 0 { needed[ex.index] = true; }
        }
        if host && ex.index as! i64 == host_start(lib) {
            code.start = labels[ex.index];
            if needed.len > 0 { needed[ex.index] = true; }
        }
        if name == "number_scale" { code.scale = labels[ex.index]; if !process && needed.len > 0 { needed[ex.index] = true; } }
        if name == "number_format" { code.render = labels[ex.index]; if !process && needed.len > 0 { needed[ex.index] = true; } }
        if name == "number_integer" { code.integer = labels[ex.index]; if !process && needed.len > 0 { needed[ex.index] = true; } }
        if name == "number_decimal" { code.decimal = labels[ex.index]; if !process && needed.len > 0 { needed[ex.index] = true; } }
    }
    if (!process && (code.render < 0 || code.integer < 0 || code.decimal < 0 || code.scale < 0)) || (!host && lib.globals.len > 12) {
        return wtype::err_new(wtype::ErrorKind.Link, "invalid support library");
    }
    x64_bind(a, code.init);
    if host {
        let ready = x64_host_state(a, lib, code.start, code.failure);
        if !wtype::err_is_ok(ready) { return ready; }
    } else {
        x64_mov_ri32(a, RAX, 1);
        x64_mov_mr(a, true, R15, 0, RAX);
        x64_mov_mr(a, true, R15, 8, RAX);
        x64_mov_rm(a, true, RDX, RSP, SUPPORT_FRAME + 8); // saved guest context
        for slot in [CLOCK_ORIGIN, TIMING_PATH, START_NS, HW_CAPS_SLOT] {
            x64_mov_rm(a, true, RAX, RDX, slot);
            x64_mov_mr(a, true, R15, slot, RAX);
        }
        for i in lib.globals.len {
            x64_mov_ri64(a, RAX, eval_simple_const_u64(lib, lib.globals[i].init));
            x64_mov_mr(a, true, R14, (i * 8) as i32, RAX);
        }
        if process {
            for d in lib.data {
                if d.mode != wdec::SegmentModeKind.Active { continue; }
                let start = eval_simple_const_u64(lib, d.offset_expr);
                let data = wdec::mod_slice(lib, d.bytes);
                if start > 65536 || (data.len as u64) > 65536 - start {
                    return wtype::err_new(wtype::ErrorKind.Link, "support data exceeds scratch page");
                }
                let ro = x64_add_rodata(a, data);
                x64_lea_rip(a, RSI, 2, ro);
                x64_mov_rr(a, true, RDI, R12);
                x64_add_ri(a, true, RDI, start as i32);
                x64_mov_ri32(a, RCX, data.len as u32);
                a.code.push(0xf3); a.code.push(0xa4);
            }
        }
        x64_ret(a);
    }
    if needed.len > 0 {
        var queue: i64[>..] = [];
        for fi in 0..needed.len { if needed[fi] { queue.push(fi); } }
        var qi: i64 = 0;
        let imp_n = lib.imported_funcs as i64;
        while qi < queue.len {
            let fi = queue[qi]; qi += 1;
            if fi < imp_n { continue; }
            let b = lib.bodies[fi - imp_n];
            for ip in b.insns_start..b.insns_start + b.insns_len {
                let ins = lib.insns[ip];
                if (ins.opcode == 0x10 || ins.opcode == 0x12) && (ins.a as i64) < needed.len && !needed[ins.a] {
                    needed[ins.a] = true;
                    queue.push(ins.a as i64);
                }
            }
        }
    }
    for imp, i in lib.imports {
        if imp.kind != wdec::ImportKindTag.Func { return wtype::err_new(wtype::ErrorKind.Link, "unexpected support import"); }
        if needed.len > 0 && !needed[i] { continue; }
        x64_bind(a, labels[i]);
        if process {
            let primitive = wdec::mod_slice(lib, imp.name_span);
            if host {
                if host_primitive(a, primitive) { continue; }
                // The few checked accessors to the program's own memory.
                // A failed check in the host ends the program.
                if wdec::mod_slice(lib, imp.module_span) == "goose" { x64_jmp(a, code.failure); continue; }
                process_primitive(a, if primitive == "guest_address" { "store_address" } else { if primitive == "host_copy" { "store_copy" } else { primitive } },
                    reserve, reserve_wide, code.failure, thread, standalone, guest_free_r13);
                continue;
            }
            process_primitive(a, wdec::mod_slice(lib, imp.name_span), reserve, reserve_wide, code.failure,thread,standalone,guest_free_r13);
        } else {
            number_primitive(a, wdec::mod_slice(lib, imp.name_span), code.failure);
        }
    }
    var dispatch: i64[>..] = [];
    var sup_stubs = ColdStubPool {
        allow_traps: false,
        traps_unreachable: traps.unreachable,
        memcpy_lbl: if lib.memories.len > 0 { x64_new_label(a) } else { -1 },
        memset_lbl: if lib.memories.len > 0 { x64_new_label(a) } else { -1 },
        memmove_lbl: if lib.memories.len > 0 { x64_new_label(a) } else { -1 },
        ..
    };
    for i in lib.bodies.len {
        if needed.len > 0 && !needed[(lib.imported_funcs as i64) + i] { continue; }
        let e = x64_compile_func(a, lib, i, labels, traps, false, dispatch, null, [], -1, -1, [], false, -1, [], [], 0, -1, [], false, -1, false, [], false, &sup_stubs);
        if !wtype::err_is_ok(e) { return e; }
    }
    let sup_mem64 = lib.memories.len > 0 && lib.memories[0].index_type == wtype::IndexType.I64;
    if sup_stubs.memcpy_used { vs_emit_fast_memcpy_helper(a, sup_stubs.memcpy_lbl, traps.bounds, sup_mem64); }
    if sup_stubs.memset_used { vs_emit_fast_memset_helper(a, sup_stubs.memset_lbl, traps.bounds, sup_mem64); }
    if sup_stubs.memmove_used { vs_emit_memmove_raw_helper(a, sup_stubs.memmove_lbl); }
    a.free_r13 = guest_free_r13;
    return wtype::err_ok();
}

fn x64_no_import(a: X64Asm&, m: const wdec::Module&, imp: wdec::ImportRec, trap: i64, init: i64, functions: const i64[:]) -> i64 { return -1; }
fn x64_no_pieces(m: const wdec::Module&, blobs: X64ParallelBlobs&?) -> bool { return true; }

fn compile_x64_elf(m: const wdec::Module&, cdylib: bool, guards: bool, support: const u8[:], process_lib: const u8[:], pgo: Pgo&?, out: u8[>..]&, spectre: bool = false, debug_info: bool = false, small: bool = false, pre_hr: const u64[:] = [], isa: i32 = 2,
    session: StoreSession&? = null, direct_exports: bool = false, compress: bool = false, typed_callbacks: bool = false, baseline: bool = false) -> wtype::Error {
    compile_x64_with_linker(m,cdylib,guards,support,process_lib,pgo,out,"","",spectre,debug_info,small,null,pre_hr,isa,session,direct_exports,[],null,compress,typed_callbacks,baseline,x64_no_pieces,x64_no_import)
}



fn x64_merge_parallel_chunks(
    a: X64Asm&,
    m: const wdec::Module&,
    func_lbls: const i64[:],
    traps: X64Traps,
    dispatch: i64[>..]&,
    blobs: X64ParallelBlobs&,
    stack_trap: i64,
    grow_guards: bool,
) -> bool {
    let total_funcs = wdec::mod_total_funcs(m);
    let registers = blobs.tag & X64_TAG_REGISTERS != 0;
    var fast_lbls: i64[>..] = [];
    fast_lbls.resize(total_funcs, -1);
    if !a.baseline || a.native_program {
        for bi in 0..m.bodies.len {
            let fidx = (m.imported_funcs as i64) + bi;
            let ty = m.subtypes[m.functions[bi]];
            if !vs_is_fast_sig(m, ty) && !(a.native_program && ssa_signature(m, ty, 5))
                && !(registers && ssa_signature(m, ty, SSA_LIBRARY_RESULTS)) { continue; }
            fast_lbls[fidx] = x64_new_label(a);
        }
    }
    x64_map_record(func_lbls, fast_lbls);
    let memcpy_lbl: i64 = if m.memories.len > 0 { x64_new_label(a) } else { -1 };
    let mem_grow_lbl: i64 = if m.memories.len > 0 { x64_new_label(a) } else { -1 };
    let memset_lbl: i64 = if m.memories.len > 0 { x64_new_label(a) } else { -1 };
    let memmove_lbl: i64 = if m.memories.len > 0 { x64_new_label(a) } else { -1 };
    var small_chk_base: i64 = -1;
    if a.small && m.memories.len > 0 {
        small_chk_base = x64_new_label(a);
        for _ in 1..VS_SMALL_CHK_COUNT { let _ = x64_new_label(a); }
    }
    dispatch.resize(m.subtypes.len, -1);
    var register_dispatch: i64[>..] = []; // calls through a table with everything in registers
    register_dispatch.resize(m.subtypes.len, -1);
    let base_sym = 2 * total_funcs;
    let base_chk = base_sym + (if stack_trap >= 0 { 13 } else { 12 });
    let base_dispatch = base_chk + (if small_chk_base >= 0 { VS_SMALL_CHK_COUNT } else { 0 });
    var any_memcpy = false;
    var any_mem_grow = false;
    var any_memset = false;
    var any_memmove = false;
    var any_small_chk: u64[3] = [0, 0, 0];

    var chunk: u8[>..] = [];
    for piece in 0..blobs.pieces {
        x64_align_entry(a);
        while (a.rodata.len & 15) != 0 { a.rodata.push(0); }
        let code_base = a.code.len;
        let ro_base = a.rodata.len;
        if blobs.handle > 0 { let _ = wtype::blob_take(a.code, blobs.handle, X64_LANES + piece); }
        else { a.code.append(blobs.data[if piece > 0 { blobs.ends[piece - 1] } else { 0 }..blobs.ends[piece]]); }
        let header = a.code.len - X64_PIECE_HEADER;
        if header < code_base { blobs.ok = false; return false; }
        blobs.locals += binary::u64le(a.code, header) as i64;
        blobs.instructions += binary::u64le(a.code, header + 8) as i64;
        blobs.type_work += binary::u64le(a.code, header + 16) as i64;
        any_small_chk[0] |= binary::u64le(a.code, header + 24);
        any_small_chk[1] |= binary::u64le(a.code, header + 32);
        any_small_chk[2] |= binary::u64le(a.code, header + 40);
        let flags = binary::u32le(a.code, header + 48);
        if (flags & 2) != 0 { any_memcpy = true; }
        if (flags & 4) != 0 { any_mem_grow = true; }
        if (flags & 8) != 0 { any_memset = true; }
        if (flags & 16) != 0 { any_memmove = true; }
        let nbodies = binary::u32le(a.code, header + 52) as i64;
        let code_end = code_base + (binary::u32le(a.code, header + 56) as i64);
        let ro_len = binary::u32le(a.code, header + 60) as i64;
        let nfixups = binary::u32le(a.code, header + 64) as i64;
        // Only the code stays where it is.
        a.rodata.append(a.code[code_end..code_end + ro_len]);
        chunk.clear();
        chunk.append(a.code[code_end + ro_len..header]);
        a.code.resize(code_end, 0);
        let bodies_off: i64 = 0;
        let fixups_off = nbodies * 12;

        for k in 0..nbodies {
            let p = bodies_off + k * 12;
            let bi = binary::u32le(chunk, p) as i64;
            let fn_off = binary::u32le(chunk, p + 4) as i64;
            let fast_off = binary::u32le(chunk, p + 8);
            let fidx = (m.imported_funcs as i64) + bi;
            a.labels[func_lbls[fidx]] = code_base + fn_off;
            if fast_off != 0xFFFFFFFF {
                a.labels[fast_lbls[fidx]] = code_base + (fast_off as i64);
            }
        }
        for k in 0..nfixups {
            let p = fixups_off + k * 12;
            let fpos = binary::u32le(chunk, p) as i64;
            let sym = binary::u32le(chunk, p + 4) as i64;
            let fkind = binary::u32le(chunk, p + 8) as! u8;
            if fkind == 1 || fkind == 2 {
                a.fixups.push(X64Fixup { pos: code_base + fpos, label: ro_base + sym, kind: fkind });
            } else {
                var main_lbl: i64 = -1;
                if sym < total_funcs {
                    main_lbl = func_lbls[sym];
                } else if sym < base_sym {
                    main_lbl = fast_lbls[sym - total_funcs];
                } else if sym < base_chk {
                    let t = sym - base_sym;
                    if t == 0 { main_lbl = traps.bounds; }
                    else if t == 1 { main_lbl = traps.overflow; }
                    else if t == 2 { main_lbl = traps.divide; }
                    else if t == 3 { main_lbl = traps.table_bounds; }
                    else if t == 4 { main_lbl = traps.bad_call; }
                    else if t == 5 { main_lbl = traps.unreachable; }
                    else if t == 6 { main_lbl = traps.invalid_conversion; }
                    else if t == 7 { main_lbl = traps.unaligned; }
                    else if t == 8 { main_lbl = memcpy_lbl; }
                    else if t == 9 { main_lbl = mem_grow_lbl; }
                    else if t == 10 { main_lbl = memset_lbl; }
                    else if t == 11 { main_lbl = memmove_lbl; }
                    else { main_lbl = stack_trap; }
                } else if sym < base_dispatch {
                    main_lbl = small_chk_base + (sym - base_chk);
                } else {
                    let ty = sym - base_dispatch;
                    if ty >= m.subtypes.len {
                        let rt = ty - m.subtypes.len;
                        if register_dispatch[rt] < 0 { register_dispatch[rt] = x64_new_label(a); }
                        main_lbl = register_dispatch[rt];
                    } else {
                        if dispatch[ty] < 0 { dispatch[ty] = x64_new_label(a); }
                        main_lbl = dispatch[ty];
                    }
                }
                a.fixups.push(X64Fixup { pos: code_base + fpos, label: main_lbl, kind: 0 });
            }
        }
    }
    if any_memcpy && memcpy_lbl >= 0 {
        let fm_mc, _ = wdec::mod_memory_type(m, 0);
        vs_emit_fast_memcpy_helper(a, memcpy_lbl, traps.bounds, fm_mc.index_type == wtype::IndexType.I64);
    }
    if any_memset && memset_lbl >= 0 {
        let fm_ms, _ = wdec::mod_memory_type(m, 0);
        vs_emit_fast_memset_helper(a, memset_lbl, traps.bounds, fm_ms.index_type == wtype::IndexType.I64);
    }
    if any_memmove && memmove_lbl >= 0 {
        vs_emit_memmove_raw_helper(a, memmove_lbl);
    }
    if any_mem_grow && mem_grow_lbl >= 0 {
        let fm, _ = wdec::mod_memory_type(m, 0);
        let upd = stack_trap >= 0 || (a.native_program && m.memories.len > 1);
        vs_emit_mem0_grow_helper(a, mem_grow_lbl, fm.index_type == wtype::IndexType.I64,
            grow_guards, fm.page_size_log2, upd, x64_extra_offset(a, 0) + 8);
    }
    if small_chk_base >= 0 {
        vs_emit_small_chk_helpers(a, small_chk_base, any_small_chk, traps.bounds);
    }
    for bi in 0..m.bodies.len {
        let fidx = (m.imported_funcs as i64) + bi;
        if a.labels[func_lbls[fidx]] < 0 {
            if blobs.canon.len == m.bodies.len && blobs.live.len == m.bodies.len
                && blobs.live[bi] != 0 && blobs.canon[bi] >= 0 && (blobs.canon[bi] as i64) != bi {
                let cfidx = (m.imported_funcs as i64) + (blobs.canon[bi] as i64);
                if a.labels[func_lbls[cfidx]] >= 0 {
                    a.labels[func_lbls[fidx]] = a.labels[func_lbls[cfidx]];
                    if fast_lbls[fidx] >= 0 && fast_lbls[cfidx] >= 0 && a.labels[fast_lbls[cfidx]] >= 0 {
                        a.labels[fast_lbls[fidx]] = a.labels[fast_lbls[cfidx]];
                    }
                    continue;
                }
            }
            a.labels[func_lbls[fidx]] = a.labels[traps.unreachable];
        }
    }
    var targets: bool[>..] = [];
    for label, ty in register_dispatch {
        if label < 0 { continue; }
        if targets.len == 0 {
            targets = x64_referenced(m, func_lbls.len);
            for l, f in fast_lbls { if l >= 0 && a.labels[l] < 0 { a.labels[l] = a.labels[traps.unreachable]; } }
        }
        x64_bind(a, label);
        ssa_dispatch(fast_lbls, targets, a, m, ty as u32, traps.bad_call);
    }
    return true;
}

const VIEW_PRIVATE: i64 = 512; // set in the control page by wt_view, see support/runner.goose

// Emit a second entry into the standalone initializer. Only argument and
// grant metadata cross the thread boundary. The owner joins before exit.
fn x64_view_worker(a: X64Asm&, m: const wdec::Module&, entry: i64, target: i64, bytes: i32, guards: bool) -> i64 {
    let init = x64_new_label(a);
    let command = x64_new_label(a);
    x64_xor_rr(a,false,RAX,RAX);
    x64_mov_mr(a,true,R15,THREAD_CONTROL,RAX);
    x64_call(a,init);
    x64_jmp(a,command);

    x64_bind(a,entry);
    x64_pop(a,RDX);
    x64_pop(a,RSI);
    x64_sub_ri(a,true,RSP,bytes);
    x64_mov_rr(a,true,R15,RSP);
    x64_mov_rr(a,true,RDI,RSP);
    x64_mov_ri32(a,RCX,CTX_BYTES as u32);
    a.code.append([0xf3,0xa4]); // rep movsb
    x64_lea_disp(a,R14,R15,CTX_BYTES);
    x64_push(a,RDX);
    x64_call(a,init);
    x64_mov_rm(a,true,RDX,RSP,0);
    // A guarded linear mapping has one extra page on either side.
    let border: i32 = if guards { 65536 } else { 0 };
    x64_lea_disp(a,RAX,R12,-border);
    x64_mov_mr(a,true,RDX,48,RAX);
    x64_mov_rm(a,true,RAX,R15,8);
    x64_shift_imm(a,true,4,RAX,16);
    x64_add_ri(a,true,RAX,2*border);
    x64_mov_mr(a,true,RDX,56,RAX);
    let tool = a.platform_call >= 0;
    if m.tables.len > 0 && !tool {
        x64_mov_rm(a,true,RAX,R15,TABLE_BASE);
        x64_mov_mr(a,true,RDX,64,RAX);
        x64_mov_ri64(a,RAX,table_offset(m,m.tables.len));
        x64_mov_mr(a,true,RDX,72,RAX);
    }
    // goosew initializes the region allocator and data from _start.
    // The host dispatches the worker before entering its main command.
    x64_mov_mr(a,true,R15,THREAD_CONTROL,RDX);
    x64_mov_mi32(a,true,R15,OWNER_CONTROL,0);
    x64_call(a,target);
    // Unmapping the memory takes about a millisecond. A worker whose memory is private does it while others still run.
    let done = x64_new_label(a);
    x64_mov_rm(a,true,RDX,R15,THREAD_CONTROL);
    x64_cmp_mi8(a,true,RDX,VIEW_PRIVATE as! i32,0);
    x64_jcc(a,CC_E,done);
    x64_mov_rm(a,true,RDI,RDX,48);
    x64_mov_rm(a,true,RSI,RDX,56);
    x64_mov_mi32(a,true,RDX,48,0);
    x64_mov_ri32(a,RAX,11);
    x64_syscall(a);
    x64_bind(a,done);
    if m.tables.len > 0 && tool {
        x64_mov_rm(a,true,RDI,R15,TABLE_BASE);
        x64_mov_ri64(a,RSI,table_offset(m,m.tables.len));
        x64_mov_ri32(a,RAX,11);
        x64_syscall(a);
    }
    x64_xor_rr(a,false,RDI,RDI);
    x64_mov_ri32(a,RAX,if tool { PLATFORM_THREAD_EXIT } else { 60 });
    x64_syscall(a);
    x64_ud2(a);

    x64_bind(a,init);
    return command;
}

fn x64_module_has_gc(m: const wdec::Module&) -> bool {
    return m.saw_gc_op;
}

fn x64_needs_support(m: const wdec::Module&, cdylib: bool, embedding: bool, library: bool) -> bool {
    for imp in m.imports {
        let mod_name = wdec::mod_slice(m, imp.module_span);
        let name = wdec::mod_slice(m, imp.name_span);
        if !library && number_import(mod_name, name) { return true; }
        if (!cdylib || embedding) && mod_name == "env" && (process_import(name) || host_import(name)) { return true; }
    }
    return false;
}

// Whether a loop without other branches adds up floats and calls short functions that leave these sums in registers.
fn x64_sums_calls(a: const X64Asm&, m: const wdec::Module&, start: i64, end: i64) -> bool {
    var calls = false;
    var sums = false;
    for ip in start + 1..min(end, start + 256) {
        let ins = m.insns[ip];
        let op = ins.opcode;
        if op == 0x0B { return calls && sums; }
        if op >= 0x02 && op <= 0x05 { return false; }
        if op == 0x10 {
            if ins.a >= a.numeric_leaves.len || !a.numeric_leaves[ins.a].preserves_high_xmm { return false; }
            calls = true;
        } else if op == 0x21 && (m.insns[ip - 1].opcode == 0x92 || m.insns[ip - 1].opcode == 0xA0) { sums = true; }
    }
    return false;
}

fn x64_any_sums_calls(a: const X64Asm&, m: const wdec::Module&, bi: i64) -> bool {
    let body = m.bodies[bi];
    let end = body.insns_start + body.insns_len;
    for ip in body.insns_start..end { if m.insns[ip].opcode == 0x03 && x64_sums_calls(a, m, ip, end) { return true; } }
    return false;
}

// Leaves a function to the usual generator if that has much faster code for one of its loops, together with the
// functions that such a loop calls.
fn x64_leave_loops(a: const X64Asm&, m: const wdec::Module&, bi: i64, canon: i32[:], leave: bool[>..]&) {
    if x64_replaces_loop(a, m, bi) { leave[bi] = true; }
    let body = m.bodies[bi];
    let end = body.insns_start + body.insns_len;
    for ip in body.insns_start..end {
        if m.insns[ip].opcode != 0x03 || !x64_sums_calls(a, m, ip, end) { continue; }
        leave[bi] = true;
        var at = ip + 1;
        while m.insns[at].opcode != 0x0B {
            if m.insns[at].opcode == 0x10 {
                let callee = (m.insns[at].a as i64) - (m.imported_funcs as i64);
                leave[if canon.len > 0 { canon[callee] as i64 } else { callee }] = true;
            }
            at += 1;
        }
    }
}

// Whether the usual generator replaces a loop of this function by much faster code.
fn x64_replaces_loop(a: const X64Asm&, m: const wdec::Module&, bi: i64) -> bool {
    let body = m.bodies[bi];
    let end = body.insns_start + body.insns_len;
    let memory64 = m.memories[0].index_type == wtype::IndexType.I64;
    var loops = false;
    for ip in body.insns_start..end {
        if m.insns[ip].opcode != 0x03 { continue; }
        loops = true;
        if a.isa >= 3 && vec_analyze_loop(m, bi, m.insns[ip..end], memory64).kind != VEC_NONE { return true; }
        if a.has_hw_caps && x64_is_crc32_loop(m, bi, ip) { return true; }
    }
    if !loops { return false; }
    var sparse = SparsePlanSet {};
    sparse_analyze_func(m, bi, sparse);
    return sparse.plans.len > 0;
}

// The same for the loops that it only replaces where R13 holds the length of memory.
fn x64_replaces_more(a: X64Asm&, vs: X64VState&, m: const wdec::Module&, bi: i64) -> bool {
    let body = m.bodies[bi];
    let end = body.insns_start + body.insns_len;
    for ip in body.insns_start..end {
        if m.insns[ip].opcode != 0x03 { continue; }
        let code = m.insns[ip..end];
        if x64_word_hash_loop(a, vs, [], code, true) || x64_axpy_loop(a, vs, [], code, true) || heap_walk(a, vs, [], code, -1, true) { return true; }
        var escape = EscapeLoop { .. };
        if a.isa >= 3 && (x64_gemm_loop(a, vs, [], code, false, true) || x64_byte_loop(a, vs, [], code, false, true) || x64_match_escape(m, bi, code, escape)) { return true; }
    }
    return false;
}

// The offset in memory 0 that most instructions address with a small distance above it, or 0 if few do. Goose programs keep
// the elements of a large array at a fixed place, and an address near R14 takes 3 or 4 bytes less than one with the offset.
fn x64_pick_view(m: const wdec::Module&) -> i64 {
    var offsets: i64[>..] = [];
    for ins, i in m.insns {
        // Compilers put the constant into the address or add it before.
        let direct = ins.opcode >= 0x28 && ins.opcode <= 0x3E;
        let added = ins.opcode == 0x42 && i + 1 < m.insns.len && m.insns[i + 1].opcode == 0x7C;
        if (direct || added) && ins.u64_val >= 128 && ins.u64_val < 1 << 46 { offsets.push(ins.u64_val as! i64); }
    }
    offsets.sort();
    var best: i64 = 0;
    var most: i64 = 0;
    var first: i64 = 0;
    for x, i in offsets {
        while offsets[first] < x - 127 { first += 1; }
        if i + 1 - first > most { most = i + 1 - first; best = offsets[first]; }
    }
    return if most * 8 >= offsets.len && most >= 64 { best } else { 0 };
}

fn compile_x64_emit_opt_bodies(
    a: X64Asm&,
    m: const wdec::Module&,
    cdylib: bool,
    library: bool,
    pgo: Pgo&?,
    spectre: bool,
    debug_info: bool,
    func_lbls: const i64[:],
    stack_trap: i64,
    traps: X64Traps,
    allocation: i64,
    roles: const u8[:],
    vectors: const u32[:],
    segments: const i64[:],
    slots: const u32[:],
    fields: const u32[:],
    grow_guards: bool,
    host_tail: bool,
    dispatch: i64[>..]&,
) -> wtype::Error {
    if a.exceptions { x64_compute_can_throw(m, cdylib, false, a.can_throw, a.tail_target); }
    x64_compute_always_throws(m, a.always_throws);
    let saved_cold_out = a.cold_outlining;
    a.cold_outlining = !cdylib && !a.windows_abi && !spectre && pgo == null && !debug_info && !a.recording_layout && !a.splitting && !a.outlining;
    if !cdylib && !spectre && !a.free_r13_r14 { x64_compute_reg_usage(a, m, cdylib, false); }
    var live_funcs: u8[>..] = [];
    let use_dce = pgo == null;
    if use_dce { x64_compute_live_decoded(m, live_funcs); }
    var canon: i32[>..] = [];
    let use_icf = use_dce && x64_count_path.len == 0 && !debug_info && !a.recording_layout && !a.splitting && !a.outlining;
    if use_icf { x64_compute_canon_decoded(m, live_funcs, canon); }
    var guard_funcs: GuardFuncInfo[>..] = [];
    if !a.exceptions { native_detect_guard_funcs(m, vectors, guard_funcs); }
    if !a.baseline && !spectre && pgo == null && !a.recording_layout && !a.splitting && !a.outlining {
        x64_init_static_table0(a, m, x64_table0_immutable_decoded(m));
    }
    let has_imp_ref = vs_cached_has_import_ref(a, m);
    let use_fast_disp = (!cdylib || !a.exceptions) && !spectre && pgo == null && !a.recording_layout && !a.splitting && !a.outlining && m.tables.len > 0 && !has_imp_ref;
    let allow_fast_tail = !cdylib && !spectre && pgo == null && !a.recording_layout && !a.splitting && !a.outlining && !has_imp_ref;
    var fast_lbls: i64[>..] = [];
    vs_prepare_fast_abi(a, m, fast_lbls, stack_trap >= 0, allow_fast_tail, canon);
    x64_map_record(func_lbls, fast_lbls);
    var all_cold_stubs = ColdStubPool {
        allow_traps: !library && !a.exceptions,
        traps_unreachable: traps.unreachable,
        memcpy_lbl: if !spectre && m.memories.len > 0 { x64_new_label(a) } else { -1 },
        memset_lbl: if !spectre && m.memories.len > 0 { x64_new_label(a) } else { -1 },
        memmove_lbl: if !spectre && m.memories.len > 0 { x64_new_label(a) } else { -1 },
        mem_grow_lbl: if m.memories.len > 0 { x64_new_label(a) } else { -1 },
        use_fast_dispatch: use_fast_disp,
        ..
    };
    if a.small && !spectre && m.memories.len > 0 && !a.windows_abi && !debug_info && !a.exceptions && !a.native_gc {
        a.small_chk_base = x64_new_label(a);
        for _ in 1..VS_SMALL_CHK_COUNT { let _ = x64_new_label(a); }
        a.small_chk_used = [0, 0, 0];
    }
    // Programs and libraries with guard pages go through the optimizing compiler where it pays and can handle a function.
    let ssa_library = library && a.free_r13_r14 && stack_trap >= 0;
    let program = !cdylib && !library && stack_trap < 0 && allow_fast_tail && ssa_program(a, m);
    let use_ssa = (ssa_library || program) && !a.exceptions && !a.native_gc && !a.baseline && !a.small
        && !spectre && !debug_info && pgo == null && !a.recording_layout && !a.splitting && !a.outlining && !a.windows_abi && !host_tail
        && m.memories.len == 1 && m.imported_memories == 0 && m.tags.len == 0 && all_cold_stubs.memcpy_lbl >= 0;
    var ssa_labels: i64[>..] = [];
    var ssa_done: bool[>..] = [];
    var ssa_dispatches: i64[>..] = [];
    var ssa_wide_args: bool[>..] = [];
    let ssa_wide_abi = library || a.free_r13_r14;
    let ssa_six_abi = !ssa_wide_abi && a.free_r13;
    let ssa_abi_mode: i64 = if ssa_wide_abi { 2 } else if ssa_six_abi { 1 } else { 0 };
    let ssa_wide_regs: i64 = if ssa_six_abi { 6 } else { 7 };
    if use_ssa {
        var skip: bool[>..] = [];
        for bi in m.bodies.len { skip.push(use_dce && live_funcs[bi] == 0 || use_icf && canon[bi] != (bi as i32)); }
        // The usual generator replaces some loops by vector code or by nothing. Leave it the functions with such a loop.
        var leave: bool[>..] = [];
        leave.resize(m.bodies.len, false);
        if !x64_optimize && x64_count_path.len == 0 { for bi in m.bodies.len { if !skip[bi] { x64_leave_loops(a, m, bi, canon, leave); } } }
        if program && !x64_optimize { ssa_leave_cold(m, leave); }
        if ssa_wide_abi || ssa_six_abi {
            var refd = x64_referenced(m, func_lbls.len);
            if use_icf {
                for bi in 0..m.bodies.len {
                    if canon[bi] >= 0 && refd[(m.imported_funcs as i64) + bi] { refd[(m.imported_funcs as i64) + (canon[bi] as i64)] = true; }
                }
                for bi in 0..m.bodies.len {
                    if canon[bi] >= 0 && refd[(m.imported_funcs as i64) + (canon[bi] as i64)] { refd[(m.imported_funcs as i64) + bi] = true; }
                }
            }
            let sig_lim: i64 = if ssa_six_abi { 6 } else { SSA_LIBRARY_RESULTS };
            ssa_wide_args.resize(func_lbls.len, false);
            for bi in 0..m.bodies.len {
                let f = (m.imported_funcs as i64) + bi;
                if refd[f] { continue; }
                let ty = m.subtypes[m.functions[bi]];
                if !ssa_signature(m, ty, sig_lim) { continue; }
                if vs_fast_scalar_params(m, ty) > 5 {
                    if library {
                        let b = m.bodies[bi];
                        var leaf = true;
                        for ip in b.insns_start..b.insns_start + b.insns_len {
                            let op = m.insns[ip].opcode;
                            if op == 0x10 || op == 0x11 || op == 0x12 || op == 0x13 || op == 0x14 || op == 0x15 || op == 0x40 || op == 0xFC0A || op == 0xFC0B {
                                leaf = false;
                                break;
                            }
                        }
                        if !leaf { continue; }
                    }
                    ssa_wide_args[f] = true;
                    fast_lbls[f] = -1;
                }
            }
        }
        ssa_bodies(a, m, skip, leave, fast_lbls, func_lbls, traps, all_cold_stubs, stack_trap, library, ssa_labels, ssa_done, ssa_dispatches, ssa_wide_args, canon);
        x64_map_record(func_lbls, fast_lbls);
        if x64_map_functions {
            for bi in m.bodies.len {
                let f = (m.imported_funcs as i64) + bi;
                if ssa_done[bi] { x64_map_labels[f] = ssa_labels[f]; }
            }
        }
        // Its code can use every vector register, so callers may no longer keep values there.
        for bi in m.bodies.len {
            let f = (m.imported_funcs as i64) + bi;
            let same = if use_icf && canon[bi] >= 0 { canon[bi] as i64 } else { bi };
            if ssa_done[same] && f < a.numeric_leaves.len { a.numeric_leaves[f].preserves_high_xmm = false; }
        }
    }
    var count_state = Ssa {};
    var count_heads: bool[>..] = [];
    for ordinal in m.bodies.len {
        let pg_ord = pgo;
        let bi = if pg_ord { pgo_body(pg_ord, ordinal) } else { ordinal };
        if use_dce && live_funcs[bi] == 0 {
            let dfi = (m.imported_funcs as i64) + bi;
            a.labels[func_lbls[dfi]] = a.labels[traps.unreachable];
            if fast_lbls[dfi] >= 0 { a.labels[fast_lbls[dfi]] = a.labels[traps.unreachable]; }
            if use_ssa && ssa_labels[dfi] >= 0 { a.labels[ssa_labels[dfi]] = a.labels[traps.unreachable]; }
            continue;
        }
        if use_icf && canon[bi] != (bi as i32) {
            continue;
        }
        if use_ssa {
            if ssa_done[bi] { continue; }
            let sfi = (m.imported_funcs as i64) + bi;
            if ssa_labels[sfi] >= 0 && fast_lbls[sfi] < 0 { ssa_register_entry(ssa_labels, a, m, sfi, func_lbls[sfi], library, ssa_abi_mode, if sfi < ssa_wide_args.len && ssa_wide_args[sfi] { ssa_wide_regs } else { 5 }); }
        }
        if fast_lbls[(m.imported_funcs as i64) + bi] < 0 { x64_align_entry(a); }
        // Only guest functions have offsets in WTCOUNT1. The support
        // module also uses x64_compile_func, with its own instruction indices.
        if x64_count_path.len != 0 { x64_count_heads(count_state, m, bi, count_heads); }
        let e = x64_compile_func(a, m, bi, func_lbls, traps, grow_guards, dispatch, pgo, vectors,
            -1,-1,[],spectre,-1,slots,segments,0,allocation,fields,false,stack_trap,debug_info,guard_funcs,host_tail,&all_cold_stubs,roles,fast_lbls,
            -1,null,null,count_heads);
        if !wtype::err_is_ok(e) {
            a.small_chk_base = -1;
            a.small_chk_used = [0, 0, 0];
            a.cold_outlining = saved_cold_out;
            return e;
        }
    }
    let holdable = x64_referenced(m, if all_cold_stubs.fast_dispatch.len > 0 { func_lbls.len } else { 0 });
    for flbl, ty in all_cold_stubs.fast_dispatch {
        if flbl >= 0 {
            x64_bind(a, flbl);
            x64_emit_fast_dispatch(a, m, ty as u32, func_lbls, fast_lbls, holdable, traps);
        }
    }
    if all_cold_stubs.memcpy_used {
        let fm_mc, _ = wdec::mod_memory_type(m, 0);
        vs_emit_fast_memcpy_helper(a, all_cold_stubs.memcpy_lbl, traps.bounds, fm_mc.index_type == wtype::IndexType.I64);
    }
    if all_cold_stubs.memset_used {
        let fm_ms, _ = wdec::mod_memory_type(m, 0);
        vs_emit_fast_memset_helper(a, all_cold_stubs.memset_lbl, traps.bounds, fm_ms.index_type == wtype::IndexType.I64);
    }
    if all_cold_stubs.memmove_used {
        vs_emit_memmove_raw_helper(a, all_cold_stubs.memmove_lbl);
    }
    if all_cold_stubs.mem_grow_used {
        let fm, _ = wdec::mod_memory_type(m, 0);
        let upd = stack_trap >= 0 || (a.native_program && m.memories.len > 1);
        vs_emit_mem0_grow_helper(a, all_cold_stubs.mem_grow_lbl, fm.index_type == wtype::IndexType.I64,
            grow_guards, fm.page_size_log2, upd, x64_extra_offset(a, 0) + 8);
    }
    if a.small_chk_base >= 0 {
        vs_emit_small_chk_helpers(a, a.small_chk_base, a.small_chk_used, traps.bounds);
    }
    a.small_chk_base = -1;
    a.small_chk_used = [0, 0, 0];
    if all_cold_stubs.guards.len > 0 || all_cold_stubs.traps.len > 0 || all_cold_stubs.calls.len > 0 {
        vs_emit_cold_stubs(a, all_cold_stubs);
    }
    x64_flush_cold(a);
    if use_ssa {
        for bi in 0..m.bodies.len {
            if ssa_done[bi] { let sfi = (m.imported_funcs as i64) + bi; ssa_stack_entry(ssa_labels, a, m, sfi, func_lbls[sfi], library, if sfi < ssa_wide_args.len && ssa_wide_args[sfi] { ssa_wide_regs } else { 5 }); }
        }
        let referenced = x64_referenced(m, if ssa_dispatches.len > 0 { func_lbls.len } else { 0 });
        for label, ty in ssa_dispatches {
            if label >= 0 {
                x64_bind(a, label);
                ssa_dispatch(ssa_labels, referenced, a, m, ty as u32, traps.bad_call);
            }
        }
    }
    // Entry adapters can live in the cold section. Their labels are final only
    // after the flush, so share them between identical bodies here.
    if use_icf {
        for bi in 0..m.bodies.len {
            if live_funcs[bi] != 0 && canon[bi] != (bi as i32) {
                let fidx = (m.imported_funcs as i64) + bi;
                let cfidx = (m.imported_funcs as i64) + (canon[bi] as i64);
                a.labels[func_lbls[fidx]] = a.labels[func_lbls[cfidx]];
                if fast_lbls[fidx] >= 0 && fast_lbls[cfidx] >= 0 {
                    a.labels[fast_lbls[fidx]] = a.labels[fast_lbls[cfidx]];
                }
                if use_ssa && ssa_labels[fidx] >= 0 && ssa_labels[cfidx] >= 0 { a.labels[ssa_labels[fidx]] = a.labels[ssa_labels[cfidx]]; }
            }
        }
    }
    a.cold_outlining = saved_cold_out;
    return wtype::err_ok();
}

fn compile_x64_emit_all(
    a: X64Asm&,
    m: const wdec::Module&,
    cdylib: bool,
    guards: bool,
    embedding: bool,
    library: bool,
    pgo: Pgo&?,
    out: u8[>..]&,
    direct_name: const u8[:],
    direct_code: const u8[:],
    spectre: bool,
    debug_info: bool,
    small: bool,
    func_lbls: const i64[:],
    entry_lbl: i64,
    worker: i64,
    thread: i64,
    exit_lbl: i64,
    landing: i64,
    stack_trap: i64,
    too_large: i64,
    limit_trap: i64,
    trap_lbl: i64,
    traps: X64Traps,
    allocation: i64,
    library_init: i64,
    sparse_host: bool,
    direct_cli: bool,
    store_host: bool,
    direct_goose: bool,
    roles: const u8[:],
    vectors: const u32[:],
    segments: const i64[:],
    context_bytes: u32,
    heap: StorePlan&?,
    debug: GuestDebug&?,
    pblobs: X64ParallelBlobs&? = null,
    session: StoreSession&? = null,
) -> wtype::Error {
    var dispatch: i64[>..] = [];
    // The standalone argv slot is unused in a Library Protocol context.
    if cdylib { a.profile_base = 24; }
    let precommit_host = guards && !library && (if cdylib { embedding } else { sparse_host });
    var lazy_sparse = false;
    if !library && !precommit_host && m.memories.len > 0 {
        let sh = m.memories[0].page_size_log2;
        var mp: u64 = (67108864 as u64) >> sh;
        if m.memories[0].limits.has_max {
            mp = m.memories[0].limits.max;
            let cap = (if sparse_host { 549755813888 as u64 } else { 8796093022208 as u64 }) >> sh;
            if mp > cap { mp = cap; }
        }
        if m.memories[0].limits.min > mp { mp = m.memories[0].limits.min; }
        if (mp << sh) >= 67108864 { lazy_sparse = true; }
    }
    let implicit_guards = (!cdylib || (library && guards && !a.direct_exports)) && !a.windows_abi && !spectre && !a.recording_layout
        && !sparse_host && !direct_cli && !store_host && thread < 0
        && m.imported_memories == 0 && m.memories.len > 0
        && !m.memories[0].shared
        && m.memories[0].index_type == wtype::IndexType.I32
        && m.memories[0].page_size_log2 == 16;
    let implicit_guards64 = !cdylib && !a.windows_abi && !spectre && !a.recording_layout
        && !sparse_host && !direct_cli && !store_host && thread < 0
        && m.imported_memories == 0 && m.memories.len > 0
        && !m.memories[0].shared
        && m.memories[0].index_type == wtype::IndexType.I64
        && m.memories[0].page_size_log2 == 16;
    if library { x64_free_library_registers(a,m,guards,spectre,debug_info,thread,pgo,pblobs,session); }
    a.implicit_guards = implicit_guards;
    a.implicit_guards64 = implicit_guards64;
    a.trusted64 = implicit_guards64 && x64_trusted_memory;
    let grow_guards = (guards || lazy_sparse || implicit_guards || implicit_guards64) && !precommit_host;
    let host_tail = vs_has_host_tail(m);
    var has_pgo_rec = false;
    var has_pgo_mixed = false;
    let pg_check = pgo;
    if pg_check {
        has_pgo_rec = pg_check.path.len != 0;
        has_pgo_mixed = pg_check.mixed;
    }
    let empty_u32: u32[0] = [];
    let slots: const u32[:] = if heap { heap.slots } else { empty_u32 };
    let fields: const u32[:] = if heap { heap.fields } else { empty_u32 };
    let pb = pblobs;
    let inc = session;
    let first_guest = x64_new_label(a);
    x64_bind(a,first_guest);
    let tier = pgo;
    if tier && tier.tiered {
        // Both versions share one sealed image. Route even recursive calls
        // through the entry, keeping suspended frames in their original code.
        // Unattached instances use the baseline and have no counter array.
        var cold = Pgo { mixed: true, .. };
        cold.hot.resize(m.bodies.len,false);
        for bi in m.bodies.len {
            if ((clock_ns()-tier.tier_start) as u64) >= tier.tier_timeout {
                return wtype::err_new(wtype::ErrorKind.ResourceLimit,"tier compilation time limit exceeded");
            }
            let base = x64_new_label(a);
            let hot = x64_new_label(a);
            x64_bind(a,func_lbls[(m.imported_funcs as i64)+bi]);
            x64_mov_rm(a,true,R11,R15,a.profile_base);
            x64_test_rr(a,true,R11,R11);
            x64_jcc(a,CC_E,base);
            let off = 8+8*(bi as i32);
            x64_mov_rm(a,true,RAX,R11,off+8*(m.bodies.len as i32));
            x64_cmp_ri(a,true,RAX,2);
            x64_jcc(a,CC_E,hot);
            x64_mov_rm(a,true,RAX,R11,off);
            x64_add_ri(a,true,RAX,1);
            x64_mov_mr(a,true,R11,off,RAX);
            x64_cmp_ri(a,true,RAX,4);
            x64_jcc(a,CC_NE,base);
            x64_mov_mi32(a,true,R11,0,1);
            let baseline = x64_compile_func(a,m,bi,func_lbls,traps,grow_guards,dispatch,&cold,vectors,
                -1,-1,[],spectre,-1,slots,segments,0,allocation,fields,false,stack_trap,false,[],host_tail,null,roles,[],base);
            if !wtype::err_is_ok(baseline) { return baseline; }
            let start = a.code.len;
            let optimized = x64_compile_func(a,m,bi,func_lbls,traps,grow_guards,dispatch,null,vectors,
                -1,-1,[],spectre,-1,slots,segments,0,allocation,fields,false,stack_trap,false,[],host_tail,null,roles,[],hot);
            if !wtype::err_is_ok(optimized) { return optimized; }
            tier.tier_bytes.push((a.code.len-start) as u64);
        }
    } else if inc && inc.enabled && !host_tail && !a.exceptions && !a.native_gc && !debug_info {
        // Keep the baseline ABI stable across edits. Cross-body stubs,
        // inlining and fast-entry aliases depend on other bodies.
        inc.body_constants = true;
        session_begin(inc,a,m,dispatch);
        a.first_local_label = inc.external;
        let head = inc.next.len;
        let flags = ((a.isa as i64)<<2)|((cdylib as i64)<<1)|(guards as i64);
        var workers: i64[>..] = [];
        var handle = session_spawn(inc,a,m,flags,workers);
        for bi in m.bodies.len {
            if inc.lane != 0 && inc.owners[bi] != inc.lane { continue; }
            x64_align16(a);
            let label = func_lbls[(m.imported_funcs as i64)+bi];
            if session_reuse(inc,a,m,bi,label,[]) { continue; }
            if inc.lane == 0 && inc.lanes > 1 && inc.owners[bi] > 0 && inc.owners[bi] != 255 {
                if handle > 0 { session_join(inc,workers,handle,head); handle = -1; }
                if session_read(inc,a,label,inc.next.len-32,false,true) { continue; }
            }
            let base = BodyStart { a.code.len,a.fixups.len,a.safepoints.len,a.roots.len };
            let ro = a.rodata.len;
            let e = x64_compile_func(a,m,bi,func_lbls,traps,grow_guards,dispatch,null,vectors,
                -1,-1,[],false,-1,slots,segments,0,allocation,fields,false,stack_trap,false,[],false,null,roles);
            if !wtype::err_is_ok(e) {
                if handle > 0 { session_join(inc,workers,handle,head); }
                return e;
            }
            session_save(inc,a,base,ro);
        }
        if handle > 0 { session_join(inc,workers,handle,head); }
        if inc.lane != 0 { return wtype::err_ok(); }
        a.first_local_label = 0;
    } else if pb {
        if !x64_merge_parallel_chunks(a, m, func_lbls, traps, dispatch, pb, stack_trap, grow_guards) {
            return wtype::err_new(wtype::ErrorKind.Validation, "compile sequentially");
        }
    } else if !a.baseline && m.bodies.len >= 1 && !host_tail && (!a.exceptions || (!cdylib && !spectre)) && !a.native_gc && !has_pgo_rec && !has_pgo_mixed && !debug_info {
        let allow_opt = !spectre && !a.native_gc && pgo == null && x64_count_path.len == 0
            && !a.recording_layout && !a.splitting && !a.outlining;
        var ran_opt = false;
        if allow_opt {
            var opt_m = wdec::Module {};
            let loads = a.trusted64 && m.memories.len == 1 && m.memories[0].index_type == wtype::IndexType.I64;
            if x64_optimize && loads && thread < 0 { a.view = x64_pick_view(m); }
            let lean = !x64_optimize && !cdylib && !debug_info && !host_tail && ssa_program(a, m);
            if x64_optimize_module(m, opt_m, cdylib, small, !cdylib && !small, loads, cdylib && !small, lean) {
                ran_opt = true;
                let ei = compile_x64_emit_opt_bodies(a, opt_m, cdylib, library, pgo, spectre, debug_info,
                    func_lbls, stack_trap, traps, allocation, roles, vectors, segments, slots, fields, grow_guards, host_tail, dispatch);
                if !wtype::err_is_ok(ei) { return ei; }
            } else { a.view = 0; }
        }
        if !ran_opt {
            let e0 = compile_x64_emit_opt_bodies(a, m, cdylib, library, pgo, spectre, debug_info,
                func_lbls, stack_trap, traps, allocation, roles, vectors, segments, slots, fields, grow_guards, host_tail, dispatch);
            if !wtype::err_is_ok(e0) { return e0; }
        }
    } else if a.baseline && m.bodies.len >= 1 && !host_tail && !a.exceptions && !a.native_gc && !has_pgo_rec && !has_pgo_mixed && !debug_info && !a.recording_layout && !a.splitting && !a.outlining {
        var guard_funcs: GuardFuncInfo[>..] = [];
        native_detect_guard_funcs(m, vectors, guard_funcs);
        var fast_lbls: i64[>..] = [];
        if !cdylib {
            vs_prepare_fast_abi(a, m, fast_lbls, false, false);
        } else {
            fast_lbls.resize(wdec::mod_total_funcs(m), -1);
        }
        var base_stubs = ColdStubPool {
            allow_traps: false,
            traps_unreachable: traps.unreachable,
            memcpy_lbl: if !spectre && m.memories.len > 0 { x64_new_label(a) } else { -1 },
            memset_lbl: if !spectre && m.memories.len > 0 { x64_new_label(a) } else { -1 },
            memmove_lbl: if !spectre && m.memories.len > 0 { x64_new_label(a) } else { -1 },
            mem_grow_lbl: if m.memories.len > 0 { x64_new_label(a) } else { -1 },
            ..
        };
        if a.small && !spectre && m.memories.len > 0 && !a.windows_abi {
            a.small_chk_base = x64_new_label(a);
            for _ in 1..VS_SMALL_CHK_COUNT { let _ = x64_new_label(a); }
            a.small_chk_used = [0, 0, 0];
        }
        for bi in m.bodies.len {
            let e = x64_compile_func(a, m, bi, func_lbls, traps, grow_guards, dispatch, pgo, vectors,
                -1,-1,[],spectre,-1,slots,segments,0,allocation,fields,false,stack_trap,false,guard_funcs,host_tail,&base_stubs,roles,fast_lbls);
            if !wtype::err_is_ok(e) {
                a.small_chk_base = -1;
                a.small_chk_used = [0, 0, 0];
                return e;
            }
        }
        if base_stubs.guards.len > 0 || base_stubs.traps.len > 0 || base_stubs.calls.len > 0 {
            vs_emit_cold_stubs(a, base_stubs);
        }
        if base_stubs.memcpy_used {
            let fm_mc, _ = wdec::mod_memory_type(m, 0);
            vs_emit_fast_memcpy_helper(a, base_stubs.memcpy_lbl, traps.bounds, fm_mc.index_type == wtype::IndexType.I64);
        }
        if base_stubs.memset_used {
            let fm_ms, _ = wdec::mod_memory_type(m, 0);
            vs_emit_fast_memset_helper(a, base_stubs.memset_lbl, traps.bounds, fm_ms.index_type == wtype::IndexType.I64);
        }
        if base_stubs.memmove_used {
            vs_emit_memmove_raw_helper(a, base_stubs.memmove_lbl);
        }
        if base_stubs.mem_grow_used {
            let fm, _ = wdec::mod_memory_type(m, 0);
            let upd = stack_trap >= 0 || (a.native_program && m.memories.len > 1);
            vs_emit_mem0_grow_helper(a, base_stubs.mem_grow_lbl, fm.index_type == wtype::IndexType.I64,
                grow_guards, fm.page_size_log2, upd, x64_extra_offset(a, 0) + 8);
        }
        if a.small_chk_base >= 0 {
            vs_emit_small_chk_helpers(a, a.small_chk_base, a.small_chk_used, traps.bounds);
        }
        a.small_chk_base = -1;
        a.small_chk_used = [0, 0, 0];
    } else {
        for ordinal in m.bodies.len {
            let pg_ord = pgo;
            let bi = if pg_ord { pgo_body(pg_ord, ordinal) } else { ordinal };
            let entry = a.code.len;
            let e = x64_compile_func(a, m, bi, func_lbls, traps, grow_guards, dispatch, pgo, vectors,
                -1,-1,[],spectre,-1,slots,segments,0,allocation,fields,false,stack_trap,debug_info,[],host_tail,null,roles);
            if !wtype::err_is_ok(e) { return e; }
            let dg = debug;
            if debug_info && dg {
                guest_x64_frame(dg,entry,a.frame_push,a.frame_end,a.code.len,a.returns,
                    m.imported_funcs+(bi as u32),m.bodies[bi].body_span.start as i64);
            }
        }
    }

    let end_guest = x64_new_label(a);
    x64_bind(a,end_guest);
    let referenced = x64_referenced(m, if dispatch.len > 0 { func_lbls.len } else { 0 });
    for label, ty in dispatch {
        if label >= 0 {
            x64_bind(a, label);
            x64_dispatch(a, m, ty as u32, func_lbls, referenced, traps.bad_call, spectre);
        }
    }

    let hp_emit = heap;
    if hp_emit { native_gc_emit(a,m,hp_emit); }
    if cdylib {
        // The constructor passes a fresh R15 context. Direct exports use
        // their persistent context and initialize it lazily on first call.
        let init_lbl = library_init;
        let init_ready_lbl = x64_new_label(a);
        x64_bind(a, init_lbl);
        x64_mov_rr(a, true, R14, R15);
        x64_add_ri(a, true, R14, 128); // globals base
        x64_mov_rm(a, true, RAX, R15, HW_CAPS_SLOT); // nonzero after initialization
        x64_test_rr(a, true, RAX, RAX);
        x64_jcc(a, CC_NE, init_ready_lbl);

        // Save all SysV integer argument registers while initializing.
        x64_push(a, RDI); x64_push(a, RSI); x64_push(a, RDX); x64_push(a, RCX);
        x64_push(a, R8); x64_push(a, R9);
        if a.implicit_guards { xl_install_guards(a,first_guest,end_guest,trap_lbl,allocation); }
        let te = x64_init_tables(a, m, traps.table_bounds);
        if !wtype::err_is_ok(te) { return te; }
        let _ = x64_init_memory(a, m, guards, allocation, embedding, limit_trap, too_large);
        x64_mov_mr(a, true, R15, 32, R12);
        x64_mov_mr(a, true, R15, 40, R13);

        x64_init_extra(a,m,roles,allocation);
        if hp_emit {
            if !x64_heap_init(a,m,hp_emit,traps,allocation,spectre) { return wtype::err_new(wtype::ErrorKind.Link,"unsupported x64 heap initializer"); }
        }
        if !a.native_gc { x64_init_globals(a,m,vectors); }
        x64_init_data(a,m,true,trap_lbl);
        let pg_ci = pgo;
        if pg_ci && pg_ci.path.len != 0 { x64_profile_init(a,pg_ci,allocation,true); }
        x64_init_drop_flags(a,m);
        if a.has_hw_caps { x64_probe_hw_caps(a); }
        else { x64_mov_mi32(a,true,R15,HW_CAPS_SLOT,4); }
        if m.has_start {
            x64_call(a, func_lbls[m.start_func]);
            store_check_exception(a,a.uncaught);
            if !a.free_r13_r14 && !a.free_r13 { x64_mov_mr(a, true, R15, 40, R13); }
        }
        x64_pop(a, R9); x64_pop(a, R8);
        x64_pop(a, RCX); x64_pop(a, RDX); x64_pop(a, RSI); x64_pop(a, RDI);
        x64_ret(a);

        x64_bind(a, init_ready_lbl);
        x64_mov_rm(a, true, R12, R15, 32);
        x64_mov_rm(a, true, R13, R15, 40);
        x64_ret(a);

        // Public ABI 8 exposes Library Protocol v1. The private linker
        // supplies a direct entry and uses integer wrappers.
        var sym_names: u8[>..] = [];
        var syms: ElfSym[>..] = [];

        if embedding {
            // This entrypoint must remain callable while guest code is
            // running. It operates independently of Goose linear memory.
            if direct_name.len > 0 {
                if direct_code.len > 0 {
                syms.push(ElfSym { 0,direct_name.len,a.code.len as u64,direct_code.len as u64 });
                    sym_names.append(direct_name);
                    a.code.append(direct_code);
                }
            }
        } else {
            let pg_lib = pgo;
            a.scrub_library = spectre;
            if pg_lib {
                xl_library(a,m,func_lbls,guards,init_lbl,landing,exit_lbl,roles,sym_names,syms,pg_lib,context_bytes);
            } else {
                var empty_pgo = Pgo {};
                xl_library(a,m,func_lbls,guards,init_lbl,landing,exit_lbl,roles,sym_names,syms,empty_pgo,context_bytes);
            }
        }

        for ex in m.exports {
            if ex.kind == wtype::ExternalKind.Func {
                if library && !a.direct_exports { break; }
                if embedding {
                    let name = wdec::mod_slice(m,ex.name);
                    if name == "wt_c_listener" || name == "_start" || name == "goose.reserve" || name == "goose.grown_bytes" { continue; }
                    // The single-argument alias belongs to the standalone
                    // Wasm module. Its name conflicts with the public C API.
                    if direct_name == "wtime_aot_abi_version" && name == "wtime_instance_new" { continue; }
                }
                let fn_off = a.code.len as u64;
                let tidx, _ = wdec::mod_func_type_idx(m, ex.index);
                let ft = m.subtypes[tidx];
                if library {
                    // Legacy direct calls lack an import callback and a way to
                    // carry multi-value or vector results. Keep only scalar names.
                    let name = wdec::mod_slice(m,ex.name);
                    if roles.len > 1 || name.len == 0 || (name.len >= 10 && name[..10] == "wtime_aot_") ||
                        ft.len2 > 1 || x64_value_slots(m,ft.start1,ft.len1) != ft.len1 ||
                        x64_value_slots(m,ft.start2,ft.len2) != ft.len2 { continue; }
                    var nul = false;
                    for c in name { if c == 0 { nul = true; break; } }
                    if nul { continue; }
                }
                if a.windows_abi {
                    // Win64 makes RSI, RDI and XMM6..15 nonvolatile. Repack
                    // the first six arguments for the common integer wrapper.
                    x64_push(a,RDI); x64_push(a,RSI);
                    x64_sub_ri(a,true,RSP,160);
                    for i in 10 { x64_movdqu_mr(a,RSP,16*(i as i32),6+(i as u8)); }
                    x64_mov_rr(a,true,RDI,RCX);
                    x64_mov_rr(a,true,RSI,RDX);
                    x64_mov_rr(a,true,RDX,R8);
                    x64_mov_rr(a,true,RCX,R9);
                    if ft.len1 >= 5 { x64_mov_rm(a,true,R8,RSP,176+40); }
                    if ft.len1 >= 6 { x64_mov_rm(a,true,R9,RSP,176+48); }
                }
                // Save callee-saved regs R12..R15
                x64_push(a, R12); x64_push(a, R13); x64_push(a, R14); x64_push(a, R15);
                x64_lea_rip(a,R15,3,0);
                if embedding {
                    // Serialize callers, permitting same-thread reentry
                    // from a C callback (notably wtime_error_new).
                    let retry = x64_new_label(a);
                    let acquired = x64_new_label(a);
                    x64_push(a,RCX);
                    x64_mov_ri32(a,RAX,186); // Linux gettid
                    x64_syscall(a);
                    x64_pop(a,RCX);
                    x64_mov_rr(a,false,R10,RAX);
                    x64_bind(a,retry);
                    x64_xor_rr(a,false,RAX,RAX);
                    a.code.append([0xf0,0x45,0x0f,0xb1,0x57,0x70]); // lock cmpxchg [r15+112],r10d
                    x64_jcc(a,CC_E,acquired);
                    x64_cmp_rr(a,false,RAX,R10);
                    x64_jcc(a,CC_E,acquired);
                    a.code.append([0xf3,0x90]); // pause
                    x64_jmp(a,retry);
                    x64_bind(a,acquired);
                    a.code.append([0x41,0xff,0x47,0x74]); // inc dword [r15+116]
                    if a.windows_abi {
                        let ready = x64_new_label(a);
                        x64_cmp_mi8(a,false,R15,116,1);
                        x64_jcc(a,CC_NE,ready);
                        x64_mov_ri32(a,RAX,0x10005);
                        x64_syscall(a);
                        x64_test_rr(a,true,RAX,RAX);
                        x64_jcc(a,CC_NE,allocation);
                        x64_bind(a,ready);
                    }
                }
                x64_call(a, init_lbl);
                // Stack arguments start above the four saved registers
                // and the caller's return address. Keep that base stable
                // while pushing Wasm arguments in declaration order.
                if ft.len1 > 6 { x64_mov_rr(a,true,R11,RSP); }
                if ft.len1 >= 1 { x64_push(a, RDI); }
                if ft.len1 >= 2 { x64_push(a, RSI); }
                if ft.len1 >= 3 { x64_push(a, RDX); }
                if ft.len1 >= 4 { x64_push(a, RCX); }
                if ft.len1 >= 5 { x64_push(a, R8); }
                if ft.len1 >= 6 { x64_push(a, R9); }
                for i in 6..ft.len1 {
                    // On Windows also skip the extra register saves, the
                    // 32-byte shadow space and arguments 5 and 6.
                    let base = if a.windows_abi { 40+176+32+16 } else { 40 };
                    x64_mov_rm(a,true,RAX,R11,(base + (i-6)*8) as i32);
                    x64_push(a,RAX);
                }
                x64_call(a, func_lbls[ex.index]);
                store_check_exception(a,a.uncaught);
                x64_mov_mr(a, true, R15, 40, R13);
                if ft.len2 >= 1 { x64_pop(a, RAX); }
                else { x64_xor_rr(a, false, RAX, RAX); }
                if embedding {
                    let nested = x64_new_label(a);
                    a.code.append([0x41,0xff,0x4f,0x74]); // dec dword [r15+116]
                    x64_jcc(a,CC_NE,nested);
                    if a.windows_abi {
                        x64_push(a,RAX);
                        x64_mov_ri32(a,RAX,0x10006);
                        x64_syscall(a);
                        x64_test_rr(a,true,RAX,RAX);
                        x64_jcc(a,CC_NE,allocation);
                        x64_pop(a,RAX);
                    }
                    x64_xor_rr(a,false,R11,R11);
                    x64_mov_mr(a,false,R15,112,R11);
                    x64_bind(a,nested);
                }
                x64_pop(a, R15); x64_pop(a, R14); x64_pop(a, R13); x64_pop(a, R12);
                if a.windows_abi {
                    for i in 10 { x64_movdqu_rm(a,6+(i as u8),RSP,16*(i as i32)); }
                    x64_add_ri(a,true,RSP,160);
                    x64_pop(a,RSI); x64_pop(a,RDI);
                }
                x64_ret(a);
                let nm = wdec::mod_slice(m, ex.name);
                let nstart = sym_names.len;
                sym_names.append(nm);
                syms.push(ElfSym { name_start: nstart, name_len: nm.len, code_off: fn_off, size: (a.code.len as u64) - fn_off });
            }
        }

        let dg_cd = debug;
        let frame = if dg_cd { guest_frames(dg_cd,a.rodata) } else { -1 };
        let object = a.object;
        let compact = object == null && frame < 0;
        let c_code_vaddr, c_ro_vaddr, c_bss_vaddr = cdylib_layout(a.code.len as u64, a.rodata.len as u64, sym_names.len, syms.len,library && guards,compact);
        if object {
            embedding_layout(object,a.code.len as u64,a.rodata.len as u64,sym_names,syms);
            for fx in a.fixups {
                if fx.kind == 1 || (fx.kind == 3 && fx.label != 0) {
                    return wtype::err_new(wtype::ErrorKind.Link,"invalid static embedding relocation");
                }
                if fx.kind == 3 { object.state.push(fx.pos-3); }
            }
        }
        x64_patch_fixups_pic(a, c_code_vaddr, c_ro_vaddr, c_bss_vaddr);
        x64_map_write(a, c_code_vaddr);
        if dg_cd {
            emit_cdylib_elf64(EM_X86_64, a.code, a.rodata, sym_names, syms, out,library && guards,dg_cd.defs,frame,small,compact);
        } else {
            emit_cdylib_elf64(EM_X86_64, a.code, a.rodata, sym_names, syms, out,library && guards,[],frame,small,compact);
        }
        return wtype::err_ok();
    }

    let bad_isa = x64_emit_trap_stub(a, exit_lbl, "Unsupported CPU ISA\n");
    // Standalone Linux x86-64 _start
    x64_bind(a, entry_lbl);
    // Process context, grants and one slot per global.
    x64_mov_rm(a, true, R8, RSP, 0);     // argc
    x64_mov_rr(a, true, R9, RSP);
    x64_add_ri(a, true, R9, 8);          // argv
    let stack_ctx = ((context_bytes + 15) & 0xfffffff0) as i32;
    x64_sub_ri(a,true,RSP,stack_ctx);
    x64_mov_rr(a, true, R15, RSP);       // ctx at R15
    x64_mov_rr(a, true, R14, RSP);
    x64_add_ri(a, true, R14, CTX_BYTES);      // globals at R14
    // The Store runner also imports the CLI reader, but its launcher passes
    // explicit host grants. Only the standalone CLI and direct Goose host take bare guest args.
    if (direct_cli && !store_host) || direct_goose { host_cli_options(a, direct_goose); } else { host_options(a); }
    if guards { x64_mov_mi32(a,true,R15,OWNER_CONTROL,0); }
    x64_require_isa(a,bad_isa);
    if a.has_hw_caps { x64_probe_hw_caps(a); }
    let command = if thread >= 0 { x64_view_worker(a,m,thread,worker,stack_ctx,guards) } else { -1 };
    let te = x64_init_tables(a, m, traps.table_bounds);
    if !wtype::err_is_ok(te) { return te; }

    let guard_window = x64_init_memory(a, m, guards, trap_lbl, sparse_host);
    if x64_huge_pages { x64_huge_text(a); }
    x64_map_counts(a);
    // Without checks a wild address can miss the reservation. Report any fault.
    let fault_window: u64 = if a.trusted64 { 0xffffffffffffffff } else { guard_window };
    if a.implicit_guards || a.implicit_guards64 { x64_install_guard_sigsegv(a, trap_lbl, fault_window); }
    if x64_stack_mib > 0 {
        // Run the guest on a stack of its own. The context stays on the system's stack.
        x64_xor_rr(a, false, RDI, RDI);
        x64_mov_ri64(a, RSI, ((x64_stack_mib as u64) + 1) << 20);
        x64_mov_ri32(a, RDX, 3);
        x64_mov_ri32(a, R10, 0x24022); // private, anonymous, no reserve, stack
        x64_mov_ri64(a, R8, 0xffffffffffffffff);
        x64_xor_rr(a, false, R9, R9);
        x64_mov_ri32(a, RAX, 9);
        x64_syscall(a);
        x64_cmp_ri(a, true, RAX, 0);
        x64_jcc(a, CC_L, trap_lbl);
        x64_mov_ri64(a, RSP, ((x64_stack_mib as u64) + 1) << 20);
        x64_add_rr(a, true, RSP, RAX);
        // The lowest MiB stays inaccessible, or an overflow could reach a mapping below.
        x64_mov_rr(a, true, RDI, RAX);
        x64_mov_ri32(a, RSI, 1 << 20);
        x64_xor_rr(a, false, RDX, RDX);
        x64_mov_ri32(a, RAX, 10); // mprotect
        x64_syscall(a);
        x64_test_rr(a, true, RAX, RAX);
        x64_jcc(a, CC_NE, trap_lbl);
    }
    if a.snapshot_restore >= 0 {
        // An image replaces everything that initialization and _start up to
        // the wt_snapshot call would do.
        let size = (context_bytes - (CTX_BYTES as u32) + 7) & 0xfffffff8;
        for i in 4 { a.rodata[a.snapshot_slot + 16 + i] = (size >> ((i * 8) as u32)) as u8; }
        let fresh = x64_new_label(a);
        x64_lea_rip(a, RAX, 2, a.snapshot_slot);
        x64_mov_rm(a, true, RAX, RAX, 0);
        x64_test_rr(a, true, RAX, RAX);
        x64_jcc(a, CC_E, fresh);
        let untimed = x64_new_label(a);
        x64_mov_rm(a, true, RAX, R15, TIMING_PATH);
        x64_test_rr(a, true, RAX, RAX);
        x64_jcc(a, CC_E, untimed);
        host_timestamp(a, START_NS);
        x64_bind(a, untimed);
        x64_set_view(a);
        support_enter(a, a.snapshot_init);
        x64_call(a, a.snapshot_restore);
        support_leave(a);
        x64_call(a, func_lbls[a.snapshot_resume]);
        x64_xor_rr(a, false, RDI, RDI);
        x64_jmp(a, exit_lbl);
        x64_bind(a, fresh);
    }
    x64_init_extra(a,m,roles,trap_lbl);
    x64_init_drop_flags(a,m);

    // Initialize globals
    if hp_emit {
        if !x64_heap_init(a,m,hp_emit,traps,allocation,spectre) { return wtype::err_new(wtype::ErrorKind.Link,"unsupported x64 heap initializer"); }
    }
    if !a.native_gc { x64_init_globals(a,m,vectors); }

    x64_init_data(a,m,false,trap_lbl);
    if a.host_init >= 0 { x64_call(a, a.host_init); }

    x64_set_view(a);
    // Run the start section during instantiation, then invoke the command export if present.
    let pg_st = pgo;
    if pg_st && pg_st.path.len != 0 { x64_profile_init(a, pg_st, trap_lbl); }
    let after_timing = x64_new_label(a);
    x64_mov_rm(a, true, RAX, R15, TIMING_PATH);
    x64_test_rr(a, true, RAX, RAX);
    x64_jcc(a, CC_E, after_timing);
    host_timestamp(a, START_NS);
    x64_bind(a, after_timing);
    if m.has_start {
        x64_call(a, func_lbls[m.start_func]);
        store_check_exception(a,a.uncaught);
    }
    if command >= 0 { x64_ret(a); x64_bind(a,command); }
    x64_xor_rr(a,false,RDI,RDI);
    for ex in m.exports {
        if ex.kind != wtype::ExternalKind.Func || wdec::mod_slice(m,ex.name) != "_start" { continue; }
        let tidx,_ = wdec::mod_func_type_idx(m,ex.index);
        x64_call(a,func_lbls[ex.index]);
        store_check_exception(a,a.uncaught);
        if m.subtypes[tidx].len2 == 1 { x64_pop(a,RDI); }
        else { x64_xor_rr(a,false,RDI,RDI); }
        break;
    }
    if pg_st && pg_st.path.len != 0 { x64_profile_finish(a, pg_st); }
    x64_jmp(a, exit_lbl);
    if a.callback >= 0 {
        // An import comes back with the globals in R14, and only R12 as for the program.
        x64_bind(a, a.callback);
        x64_set_view(a);
        for ex in m.exports {
            if ex.kind == wtype::ExternalKind.Func && wdec::mod_slice(m, ex.name) == "goose.reserve" { x64_jmp(a, func_lbls[ex.index]); break; }
        }
    }

    // Compute rodata vaddr, patch all fixups, and emit final ELF64
    let dg_st = debug;
    let frame = if dg_st { guest_frames(dg_st,a.rodata) } else { -1 };
    // Also try modest data-heavy images without running LZMA over huge blobs for tiny programs.
    let payload = a.code.len + a.rodata.len;
    let try_compress = a.code.len >= 8192 || (payload >= 1536 && payload <= 65536);
    if a.compress && try_compress && a.snapshot_slot < 0 && !dg_st && frame < 0 && a.tls_table < 0 && a.platform_call < 0 {
        let c_ro_vaddr = align_up(ELF_CODE_VADDR + (a.code.len as u64) + 64, 0x1000);
        let c_state: u64 = if a.signal_state { align_up(c_ro_vaddr + (a.rodata.len as u64), 0x1000) } else { 0 };
        x64_patch_fixups_pic(a, ELF_CODE_VADDR, c_ro_vaddr, c_state);
        if x64_emit_compressed_elf64(a.code, a.rodata, a.labels[entry_lbl] as u64, c_ro_vaddr,
            if a.signal_state { 96 } else { 0 }, out, small) {
            return wtype::err_ok();
        }
    }
    let flat_tool = a.platform_call >= 0;
    let pack = !flat_tool && !a.signal_state && a.tls_table < 0;
    let state_sz: u64 = if a.signal_state { 96 } else { 0 };
    let tiny = static_is_tiny(EM_X86_64, a.code.len as u64, a.rodata.len as u64, frame, state_sz, a.tls_table >= 0, flat_tool);
    let code_vaddr = if tiny { ELF_BASE_VADDR + ELF_TINY_CODE } else { ELF_BASE_VADDR + ELF_CODE_OFFSET };
    let ro_off = if tiny { align_up(ELF_TINY_CODE + (a.code.len as u64), 16) } else { static_ro_offset(a.code.len as u64, a.rodata.len as u64, pack) };
    let ro_vaddr = ELF_BASE_VADDR + ro_off;
    let state: u64 = if a.signal_state { align_up(ro_vaddr+(a.rodata.len as u64),0x1000) } else { 0 };
    if a.tls_table >= 0 {
        a.fixups[a.tls_table].label = (align_up(a.rodata.len as u64,4096) as i64)+(if a.signal_state { 4096 } else { 0 });
    }
    x64_patch_fixups_pic(a, code_vaddr, ro_vaddr, state);
    x64_map_write(a, code_vaddr);
    if dg_st {
        let _ = emit_static_elf64(EM_X86_64, a.code, a.rodata, a.labels[entry_lbl] as u64, out,dg_st.defs,frame,pack,
            state_sz,a.tls_table >= 0,flat_tool);
    } else {
        let _ = emit_static_elf64(EM_X86_64, a.code, a.rodata, a.labels[entry_lbl] as u64, out,[],frame,pack,
            state_sz,a.tls_table >= 0,flat_tool);
    }
    return wtype::err_ok();
}

// Without extra memories, guest calls never switch to a host view. Use the
// existing length field as the sole source of truth across grow, trap, return
// and callbacks, which keep R13 and R14 as any C function does. The import
// stubs come before the functions and need to know this too. The standalone
// layout starts at 1024.
fn x64_free_library_registers(a: X64Asm&, m: const wdec::Module&, guards: bool, spectre: bool, debug_info: bool, thread: i64,
    pgo: const Pgo&?, blobs: const X64ParallelBlobs&?, session: StoreSession&?) {
    let cache_session = session;
    let incremental = if cache_session { cache_session.enabled } else { false };
    if a.direct_exports || a.windows_abi || spectre || a.recording_layout || a.platform_call >= 0 || thread >= 0
        || a.native_gc || a.exceptions || a.baseline || debug_info || a.small || pgo != null || incremental
        || !x64_library_memory(m) { return; }
    // The pieces of a large library are compiled already, and the main thread has decided this for them. A small one without
    // guard pages keeps the length of memory in R13 for the loops that become vector code.
    if blobs { if blobs.tag & X64_TAG_REGISTERS == 0 { return; } } else if !guards { return; }
    x64_use_library_registers(a);
}
const X64_TAG_REGISTERS: i64 = 0x4000;

fn x64_library_memory(m: const wdec::Module&) -> bool {
    return m.imported_memories == 0 && m.memories.len == 1 && !m.memories[0].shared
        && m.memories[0].index_type == wtype::IndexType.I32 && m.memories[0].page_size_log2 == 16;
}

fn x64_use_library_registers(a: X64Asm&) {
    a.mem0_len_slot = XL_LENGTH;
    a.globals_offset = 128;
    a.free_r13_r14 = true;
}

// Whether a function of a large library without guard pages gets R13 and R14 as in a small one, because that makes vector
// code of a loop. It must not call anything, and take and give everything in registers.
fn x64_holds_registers(a: X64Asm&, vs: X64VState&, m: const wdec::Module&, bi: i64) -> bool {
    let ty = m.subtypes[m.functions[bi]];
    var scalars: i64 = 0;
    for k in 0..ty.len1 { if m.val_types[ty.start1 + k].kind != wtype::ValKind.V128 { scalars += 1; } }
    if scalars > VS_FAST_ARGS.len || !vs_is_fast_sig(m, ty) || !x64_replaces_more(a, vs, m, bi) { return false; }
    let body = m.bodies[bi];
    for ip in body.insns_start..body.insns_start + body.insns_len {
        let op = m.insns[ip].opcode;
        if op >= 0x10 && op <= 0x15 || op == 0x40 { return false; }
    }
    return true;
}

// The register entry of such a function.
fn x64_hold_registers(a: X64Asm&, entry: i64, inner: i64) {
    x64_align_entry(a);
    x64_bind(a, entry);
    a.last_push_end = -1;
    x64_push(a, R13);
    x64_push(a, R14);
    x64_sub_ri(a, true, RSP, 8);
    x64_mov_rm(a, true, R13, R15, XL_LENGTH);
    x64_lea_disp(a, R14, R15, 128);
    x64_call(a, inner);
    x64_add_ri(a, true, RSP, 8);
    x64_pop(a, R14);
    x64_pop(a, R13);
    x64_ret(a);
}

fn compile_x64_after_imports(
    a: X64Asm&,
    m: const wdec::Module&,
    cdylib: bool,
    guards: bool,
    embedding: bool,
    library: bool,
    pgo: Pgo&?,
    out: u8[>..]&,
    direct_name: const u8[:],
    direct_code: const u8[:],
    spectre: bool,
    debug_info: bool,
    small: bool,
    func_lbls: const i64[:],
    entry_lbl: i64,
    worker: i64,
    thread: i64,
    exit_lbl: i64,
    landing: i64,
    stack_trap: i64,
    too_large: i64,
    limit_trap: i64,
    trap_lbl: i64,
    traps: X64Traps,
    allocation: i64,
    library_init: i64,
    sparse_host: bool,
    direct_cli: bool,
    store_host: bool,
    direct_goose: bool,
    roles: const u8[:],
    pblobs: X64ParallelBlobs&? = null,
    session: StoreSession&? = null,
) -> wtype::Error {
    if m.imported_tables != 0 { return wtype::err_new(wtype::ErrorKind.Link, "x64 requires locally defined tables"); }
    let base: u32 = if cdylib { 128 } else { CTX_BYTES as u32 };
    a.native_program = !cdylib;
    a.has_hw_caps = !a.windows_abi && (!cdylib || (library && !a.direct_exports));
    let has_gc = x64_module_has_gc(m);
    let has_globals = m.globals.len != 0 || m.imported_globals != 0;
    let has_segs = m.elements.len != 0 || m.data.len != 0;
    if !has_gc && !has_globals && !has_segs && !debug_info {
        var context_bytes = segment_base(a,m);
        if a.exceptions {
            a.exception_full = allocation;
            a.exception_offset = context_bytes as i32;
            context_bytes += 8;
        }
        if !cdylib && m.memories.len > 1 {
            context_bytes += 24*(m.memories.len as u32);
            a.extra_end = (context_bytes as i32)-24;
        }
        let context_limit = if roles.len > 1 { xl_view_offset((roles.len-1) as u32) } else { XL_WORKER_LOCK };
        if cdylib && (context_bytes as i64) > context_limit { return wtype::err_new(wtype::ErrorKind.ResourceLimit,"x64 library global area too large"); }
        return compile_x64_emit_all(a, m, cdylib, guards, embedding, library, pgo, out, direct_name, direct_code,
            spectre, debug_info, small, func_lbls, entry_lbl, worker, thread, exit_lbl, landing, stack_trap,
            too_large, limit_trap, trap_lbl, traps, allocation, library_init, sparse_host, direct_cli, store_host, direct_goose,
            roles, [], [], context_bytes, null, null, pblobs, session);
    }

    var vectors: u32[>..] = [];
    var segments: i64[>..] = [];
    var heap = StorePlan {};
    if has_gc {
        if !x64_heap_plan(a,m,heap) {
            return wtype::err_new(wtype::ErrorKind.Link,"unsupported x64 heap layout");
        }
    }
    if !x64_segments(a,m,segments,heap.elem_offsets) {
        return wtype::err_new(wtype::ErrorKind.Link,"unsupported x64 passive element initializer");
    }
    let scalar_end = segment_base(a,m)+(segments.len as u32);
    var context_bytes = x64_global_layout(m,base,scalar_end,vectors);
    if a.native_gc {
        heap.vectors.append(vectors);
        context_bytes = (context_bytes+7)&0xfffffff8;
        a.gc_state = context_bytes as i32;
        a.gc_elements = a.gc_state+8;
        context_bytes += 24;
        if m.root_maps_complete { a.native_collect = x64_new_label(a); }
    }
    if a.exceptions {
        a.exception_full = allocation;
        a.exception_offset = context_bytes as i32;
        context_bytes += 8;
    }
    if !cdylib && m.memories.len > 1 {
        context_bytes += 24*(m.memories.len as u32);
        a.extra_end = (context_bytes as i32)-24;
    }
    let context_limit = if roles.len > 1 { xl_view_offset((roles.len-1) as u32) } else { XL_WORKER_LOCK };
    if cdylib && (context_bytes as i64) > context_limit { return wtype::err_new(wtype::ErrorKind.ResourceLimit,"x64 library global area too large"); }
    for i in m.imported_globals {
        if vectors[i] != 0 { return wtype::err_new(wtype::ErrorKind.Link,"vector global import requires a Store"); }
    }
    if debug_info {
        var debug = GuestDebug {};
        return compile_x64_emit_all(a, m, cdylib, guards, embedding, library, pgo, out, direct_name, direct_code,
            spectre, debug_info, small, func_lbls, entry_lbl, worker, thread, exit_lbl, landing, stack_trap,
            too_large, limit_trap, trap_lbl, traps, allocation, library_init, sparse_host, direct_cli, store_host, direct_goose,
            roles, vectors, segments, context_bytes, &heap, &debug);
    }
    return compile_x64_emit_all(a, m, cdylib, guards, embedding, library, pgo, out, direct_name, direct_code,
        spectre, debug_info, small, func_lbls, entry_lbl, worker, thread, exit_lbl, landing, stack_trap,
        too_large, limit_trap, trap_lbl, traps, allocation, library_init, sparse_host, direct_cli, store_host, direct_goose,
        roles, vectors, segments, context_bytes, &heap, null, pblobs, session);
}

// The build-only embedding linker supplies its own import resolver.
// Public wtime-aot never links native C pointer operations.
// Bind gives the code of an import. Finish compiles the function bodies if there are `pblobs`, after the support code.
fn compile_x64_with_linker<Finish,Bind>(m: const wdec::Module&, cdylib: bool, guards: bool,
    support: const u8[:], process_lib: const u8[:], pgo: Pgo&?, out: u8[>..]&,
    direct_name: const u8[:], direct_code: const u8[:], spectre: bool, debug_info: bool = false, small: bool = false,
    pblobs: X64ParallelBlobs&? = null, pre_hr: const u64[:] = [], isa: i32 = 2,
    session: StoreSession&? = null, direct_exports: bool = false, platform: const u8[:] = [], object: EmbeddingObject&? = null, compress: bool = false, typed_callbacks: bool = false, baseline: bool = false) -> wtype::Error {
    // The parallel workers validate the bodies that they compile.
    if !pblobs {
        let known = wval::require_widths(m);
        if !wtype::err_is_ok(known) { return known; }
    }
    let embedding = if object { cdylib } else { false };
    let library = cdylib && !embedding;
    let needs_sup = x64_needs_support(m, cdylib, embedding, library);
    var a = X64Asm { object: object, isa: isa, small: small, compress: compress, typed_callbacks: typed_callbacks, direct_exports: direct_exports, baseline: baseline, .. };
    let embedding_object = object;
    if embedding_object { a.windows_abi = embedding_object.windows; }
    // A private tool linker may supply a position-independent host prefix.
    // Its first instruction handles the process support library's system calls.
    if platform.len != 0 {
        a.platform_call = x64_new_label(a);
        x64_bind(a,a.platform_call);
        a.code.append(platform);
    }
    if pre_hr.len > 0 { a.pre_hr_words.append(pre_hr); }

    // Allocate labels for all functions (imports + defined)
    let total_funcs: i64 = wdec::mod_total_funcs(m);
    if total_funcs <= 32 {
        var fast_lbls: i64[32] = [0; 32];
        for i in 0..total_funcs {
            fast_lbls[i] = x64_new_label(a);
        }
        return compile_x64_with_labels(a, m, cdylib, guards, support, process_lib, pgo, out, direct_name, direct_code,
            spectre, debug_info, small, embedding, library, needs_sup, fast_lbls[..total_funcs], pblobs, session, [], Finish, Bind);
    }
    var func_lbls: i64[>..] = [];
    for _ in 0..total_funcs {
        func_lbls.push(x64_new_label(a));
    }
    return compile_x64_with_labels(a, m, cdylib, guards, support, process_lib, pgo, out, direct_name, direct_code,
        spectre, debug_info, small, embedding, library, needs_sup, func_lbls, pblobs, session, [], Finish, Bind);
}

fn x64_view_worker_index(m: const wdec::Module&, cdylib: bool, private_host: bool, process_lib: const u8[:]) -> i64 {
    if private_host && !cdylib && supports_memory_workers(process_lib) && m.memories.len == 1 && m.memories[0].page_size_log2 == 16 {
        for imp in m.imports {
            if wdec::mod_slice(m,imp.module_span) != "env" || wdec::mod_slice(m,imp.name_span) != "wt_view_spawn" { continue; }
            for ex in m.exports {
                if ex.kind != wtype::ExternalKind.Func || ex.index < m.imported_funcs
                    || wdec::mod_slice(m,ex.name) != "_start" { continue; }
                let idx,_ = wdec::mod_func_type_idx(m,ex.index);
                let sig = m.subtypes[idx];
                if sig.len1 == 0 && sig.len2 == 0 { return ex.index as i64; }
            }
        }
    }
    return -1;
}

fn compile_x64_with_labels<Finish,Bind>(
    a: X64Asm&, m: const wdec::Module&, cdylib: bool, guards: bool,
    support: const u8[:], process_lib: const u8[:], pgo: Pgo&?, out: u8[>..]&,
    direct_name: const u8[:], direct_code: const u8[:], spectre: bool, debug_info: bool, small: bool,
    embedding: bool, library: bool, needs_sup: bool, func_lbls: const i64[:],
    pblobs: X64ParallelBlobs&? = null,
    session: StoreSession&? = null,
    inline_traps: const i64[:] = [],
) -> wtype::Error {

    let entry_lbl = x64_new_label(a);
    let worker_idx = x64_view_worker_index(m, cdylib, guards || a.platform_call >= 0, process_lib);
    let worker = if worker_idx >= 0 { func_lbls[worker_idx] } else { -1 };
    let thread = if worker_idx >= 0 { x64_new_label(a) } else { -1 };
    var forks = false;
    for imp in m.imports { if wdec::mod_slice(m, imp.name_span) == "wt_fork" { forks = true; } }
    let normal_exit = host_exit(a, !cdylib, forks);
    let exit_lbl = if thread >= 0 { view_thread_exit(a,normal_exit) } else { normal_exit };
    let landing = if library { x64_new_label(a) } else { -1 };
    let stack_trap = if library { xl_trap(a,landing,8) } else { -1 };
    let host_trap = if library { xl_trap(a,landing,19) } else { -1 };
    let too_large = if library { xl_trap(a,landing,9) } else { -1 };
    let limit_trap = if library { xl_trap(a,landing,11) } else { -1 };
    let trap_exit = if library { -1 } else { x64_emit_trap_exit(a, exit_lbl) };
    let trap_lbl = if library { xl_trap(a,landing,2) } else { x64_emit_trap_stub(a, exit_lbl, "Trap: out of bounds\n", trap_exit) };
    let traps = X64Traps {
        bounds: trap_lbl,
        overflow: if library { xl_trap(a,landing,6) } else { x64_emit_trap_stub(a, exit_lbl, "Trap: integer overflow\n", trap_exit) },
        divide: if library { xl_trap(a,landing,5) } else { x64_emit_trap_stub(a, exit_lbl, "Trap: integer divide by zero\n", trap_exit) },
        table_bounds: if library { xl_trap(a,landing,3) } else { x64_emit_trap_stub(a, exit_lbl, "Trap: table out of bounds\n", trap_exit) },
        bad_call: if library { xl_trap(a,landing,4) } else { x64_emit_trap_stub(a, exit_lbl, "Trap: indirect call type mismatch\n", trap_exit) },
        unreachable: if library { xl_trap(a,landing,1) } else { x64_emit_trap_stub(a, exit_lbl, "Trap: unreachable\n", trap_exit) },
        invalid_conversion: if library { xl_trap(a,landing,7) } else { x64_emit_trap_stub(a, exit_lbl, "Trap: invalid integer conversion\n", trap_exit) },
        unaligned: if library { xl_trap(a,landing,13) } else { x64_emit_trap_stub(a,exit_lbl,"Trap: unaligned atomic\n", trap_exit) },
    };
    if inline_traps.len != 0 {
        // Leaf fragments are assembled before these stubs exist. Keep
        // their local branches relative and bind external traps here.
        let targets: i64[9] = [traps.bounds,traps.overflow,traps.divide,traps.table_bounds,
            traps.bad_call,traps.unreachable,traps.invalid_conversion,traps.unaligned,stack_trap];
        for target,i in targets { a.labels[inline_traps[i]] = a.labels[target]; }
    }
    let allocation = if library { xl_trap(a,landing,12) } else { trap_lbl };
    let wasi_exit_lbl = x64_emit_wasi_proc_exit(a, exit_lbl);
    let library_init = if cdylib { x64_new_label(a) } else { -1 };
    if m.imported_tags != 0 { return wtype::err_new(wtype::ErrorKind.Link,"tag imports require a Store"); }
    a.exceptions = m.tags.len != 0;
    a.exception_bytes = (if a.windows_abi { NATIVE_EXN_BYTES } else { native_exn_bytes(m) }) as i32;
    a.uncaught = traps.unreachable;
    let inc_chk = session;
    let has_session = if inc_chk { inc_chk.enabled } else { false };
    let can_free_r14_nosup = !cdylib && !a.windows_abi && !spectre && !debug_info
        && !needs_sup && !a.recording_layout && pblobs == null && !has_session
        && pgo == null && thread < 0 && a.platform_call < 0
        && m.imported_memories == 0 && m.memories.len == 1
        && !m.memories[0].shared
        && m.memories[0].page_size_log2 == 16
        && m.globals.len <= 2000 && m.imported_globals == 0
        && !x64_module_has_gc(m);
    // Trusted memory64 code hardly reads the memory length, so R13 can hold locals.
    a.free_r13_r14 = !x64_optimize && can_free_r14_nosup && (m.memories[0].index_type == wtype::IndexType.I32 || x64_trusted_memory);
    a.free_r14 = !x64_optimize && can_free_r14_nosup && !a.free_r13_r14 && m.memories[0].index_type == wtype::IndexType.I64;
    a.free_r13 = !a.free_r13_r14 && x64_trusted_memory && !cdylib && !a.windows_abi && !spectre && !debug_info
        && !a.recording_layout && pblobs == null && !has_session && pgo == null && thread < 0 && a.platform_call < 0
        && m.imported_memories == 0 && m.memories.len == 1 && !m.memories[0].shared
        && m.memories[0].page_size_log2 == 16 && m.globals.len <= 2000 && m.imported_globals == 0
        && !x64_module_has_gc(m);

    if !library && !needs_sup {
        var numbers = SupportCode {};
        var imp_f_idx: i64 = 0;
        for imp in m.imports {
            if imp.kind == wdec::ImportKindTag.Func || imp.kind == wdec::ImportKindTag.ExactFunc {
                let start = a.code.len;
                var stub_lbl = Bind(a,m,imp,trap_lbl,library_init,func_lbls);
                if stub_lbl < 0 {
                    stub_lbl = x64_emit_import_stub(a, m, imp, trap_lbl, exit_lbl, wasi_exit_lbl, numbers);
                }
                x64_bind_import(a, func_lbls[imp_f_idx], stub_lbl, start);
                imp_f_idx += 1;
            }
        }
            // After support libraries are not needed, compile_x64_after_imports directly.
        if !Finish(m, pblobs) { return wtype::err_new(wtype::ErrorKind.Validation, "compile sequentially"); }
        return compile_x64_after_imports(a, m, cdylib, guards, embedding, library, pgo, out, direct_name, direct_code,
            spectre, debug_info, small, func_lbls, entry_lbl, worker, thread, exit_lbl, landing, stack_trap,
            too_large, limit_trap, trap_lbl, traps, allocation, library_init, false, false, false, false, [], pblobs, session);
    }

    var roles: u8[>..] = [];
    if library {
        if m.imported_funcs != m.imports.len { return wtype::err_new(wtype::ErrorKind.Link,"x64 library requires function imports"); }
        let views = library_views(m,roles);
        if !wtype::err_is_ok(views) { return views; }
    }
    var numbers = SupportCode {};
    var wrappers: i64[>..] = [];
    for imp in m.imports {
        if !library && number_import(wdec::mod_slice(m, imp.module_span), wdec::mod_slice(m, imp.name_span)) {
            let e = x64_link_support(a, support, traps, exit_lbl, numbers, false, m, func_lbls, wrappers);
            if !wtype::err_is_ok(e) { return e; }
            break;
        }
    }

    var has_process_lib = false;
    if !cdylib || embedding {
        for imp in m.imports {
            if wdec::mod_slice(m, imp.module_span) == "env" && process_import(wdec::mod_slice(m, imp.name_span)) {
                has_process_lib = true;
                var os = SupportCode {};
                if !cdylib {
                    let profile = pgo;
                    let es = x64_plan_snapshot(a, m, profile && profile.path.len != 0);
                    if !wtype::err_is_ok(es) { return es; }
                }
                let e = x64_link_support(a, process_lib, traps, exit_lbl, os, true, m, func_lbls, wrappers,thread,!cdylib);
                if !wtype::err_is_ok(e) { return e; }
                break;
            }
        }
    }
    if !cdylib && HOST_MODULE.len > 0 {
        var extra = SupportCode {};
        let e = x64_link_support(a, HOST_MODULE, traps, exit_lbl, extra, true, m, func_lbls, wrappers, thread, true, true);
        if !wtype::err_is_ok(e) { return e; }
        a.host_init = extra.init;
    }
    if library { x64_free_library_registers(a,m,guards,spectre,debug_info,thread,pgo,pblobs,session); }
    var shared_callbacks: i64[>..] = [];
    if library && m.imported_funcs >= 128 { shared_callbacks.resize(m.subtypes.len,-1); }
    // Bind import stubs
    var imp_f_idx: i64 = 0;
    var sparse_host = false;
    var direct_cli = a.platform_call >= 0;
    var store_host = false;
    var has_preopen = false;
    var has_blob = false;
    for imp, i in m.imports {
        if imp.kind == wdec::ImportKindTag.Func || imp.kind == wdec::ImportKindTag.ExactFunc {
            if library {
                x64_bind(a,func_lbls[imp_f_idx]);
                if !xl_callback(a,m,imp,imp_f_idx as u32,host_trap,roles,shared_callbacks) {
                    return wtype::err_new(wtype::ErrorKind.Link,"unsupported x64 library callback signature");
                }
                imp_f_idx += 1;
                continue;
            }
            // Only the private Linux support library can resolve this import.
            if guards && i < wrappers.len && wrappers[i] >= 0 {
                let name = wdec::mod_slice(m, imp.name_span);
                if name == "wt_store_enter" || name == "wt_cli_input" { sparse_host = true; }
                if name == "wt_cli_input" { direct_cli = true; }
                if name == "wt_store_enter" { store_host = true; }
                if name == "wt_preopen" { has_preopen = true; }
                if name == "wt_blob_open" { has_blob = true; }
            }
            let start = a.code.len;
            var stub_lbl = Bind(a,m,imp,trap_lbl,library_init,func_lbls);
            if stub_lbl < 0 {
                stub_lbl = if i < wrappers.len && wrappers[i] >= 0 { wrappers[i] } else { x64_emit_import_stub(a, m, imp, trap_lbl, exit_lbl, wasi_exit_lbl, numbers) };
            }
            x64_bind_import(a, func_lbls[imp_f_idx], stub_lbl, start);
            imp_f_idx += 1;
        }
    }

    // After support libraries are compiled (they use R14 for their private globals),
    // standalone memory64 programs with only number_import support can free R14 because
    // support_enter/support_leave push/pop R14 and host globals live at [R15+1024].
    if !has_process_lib && !sparse_host && !store_host && !cdylib && !a.windows_abi
        && !spectre && !debug_info && !a.recording_layout && pblobs == null && !has_session
        && pgo == null && thread < 0 && a.platform_call < 0
        && m.imported_memories == 0 && m.memories.len == 1 && !m.memories[0].shared
        && m.memories[0].index_type == wtype::IndexType.I64
        && m.memories[0].page_size_log2 == 16
        && m.globals.len <= 2000 && m.imported_globals == 0
        && !x64_module_has_gc(m) {
        a.free_r14 = true;
    }

    let direct_goose = store_host && has_blob && !has_preopen;
    if !Finish(m, pblobs) { return wtype::err_new(wtype::ErrorKind.Validation, "compile sequentially"); }
    return compile_x64_after_imports(a, m, cdylib, guards, embedding, library, pgo, out, direct_name, direct_code,
        spectre, debug_info, small, func_lbls, entry_lbl, worker, thread, exit_lbl, landing, stack_trap,
        too_large, limit_trap, trap_lbl, traps, allocation, library_init, sparse_host, direct_cli, store_host, direct_goose, roles, pblobs, session);
}
