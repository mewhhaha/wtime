namespace waot;

import std;
import aot.native_guards;
import binary;
import types.error;
import types.types;
import decode.module;
import decode.decoder;
import types.features;
import validate.validator;
import aot.a64_process;
import aot.host_module;
import aot.number_imports;
import aot.a64_numbers;
import aot.a64_float;
import aot.a64_simd;
import aot.elf;
import aot.guest_dwarf;
import aot.a64_asm;
import aot.a64_store_abi;
import aot.a64_store_cont;
import aot.a64_store_gc;
import aot.native_exceptions;
import aot.pgo;
import aot.a64_pgo;
import aot.a64_host;
import aot.a64_threads;
import aot.a64_tables;
import aot.a64_segments;
import aot.a64_atomic;
import aot.a64_library;
import aot.a64_compress;
import aot.library;
import aot.x64_dce;
import aot.x64_inline;

fn a64_leave(a: A64Asm&, bytes: u32) {
    a64_ldr64_uoff(a,29,31,0);
    a64_ldr64_uoff(a,30,31,8);
    a64_frame(a,bytes,false);
}

fn a64_save_regs(a: A64Asm&, regs: const u32[:], off: u32) {
    var i: i64 = 0;
    while i + 1 < regs.len {
        a64_stp64(a, regs[i], regs[i + 1], 29, off + ((i as u32) * 8));
        i += 2;
    }
    if i < regs.len {
        a64_str64_uoff(a, regs[i], 29, off + ((i as u32) * 8));
    }
}

fn a64_load_regs(a: A64Asm&, regs: const u32[:], off: u32) {
    var i: i64 = 0;
    while i + 1 < regs.len {
        a64_ldp64(a, regs[i], regs[i + 1], 29, off + ((i as u32) * 8));
        i += 2;
    }
    if i < regs.len {
        a64_ldr64_uoff(a, regs[i], 29, off + ((i as u32) * 8));
    }
}

fn a64_leave_body(a: A64Asm&, bytes: u32, used_pins: const u32[:], pin_off: u32, debug_info: bool) {
    if used_pins.len > 0 { a64_load_regs(a, used_pins, pin_off); }
    if debug_info {
        a64_ldr64_uoff(a, 29, 31, 0);
        a64_ldr64_uoff(a, 30, 31, 8);
    } else {
        a64_ldp64(a, 29, 30, 31, 0);
    }
    a64_frame(a, bytes, false);
}

fn a64_cmp_cond(op: u16) -> u8 {
    let k = if op >= 0x51 { op - 0x51 } else { op - 0x46 };
    if k == 0 { return 0; }
    if k == 1 { return 1; }
    if k == 2 { return 11; }
    if k == 3 { return 3; }
    if k == 4 { return 12; }
    if k == 5 { return 8; }
    if k == 6 { return 13; }
    if k == 7 { return 9; }
    if k == 8 { return 10; }
    return 2;
}

fn a64_is_int_cmp(op: u16) -> bool {
    return (op >= 0x46 && op <= 0x4F) || (op >= 0x51 && op <= 0x5A);
}

fn a64_is_int_binop(op: u16) -> bool {
    return (op >= 0x6a && op <= 0x6c) || (op >= 0x71 && op <= 0x78) ||
        (op >= 0x7c && op <= 0x7e) || (op >= 0x83 && op <= 0x8a);
}

fn a64_emit_int_binop(a: A64Asm&, op: u16, dst: u32, lhs: u32, rhs: u32) {
    let w64 = op >= 0x7c;
    let k = if w64 { op - 0x7c } else { op - 0x6a };
    if k == 0 { a64_add_rr(a, w64, dst, lhs, rhs); }
    else if k == 1 { a64_sub_rr(a, w64, dst, lhs, rhs); }
    else if k == 2 { a64_mul(a, w64, dst, lhs, rhs); }
    else if k == 7 { a64_and(a, w64, dst, lhs, rhs); }
    else if k == 8 { a64_orr(a, w64, dst, lhs, rhs); }
    else if k == 9 { a64_eor(a, w64, dst, lhs, rhs); }
    else if k == 10 { a64_lslv(a, w64, dst, lhs, rhs); }
    else if k == 11 { a64_asrv(a, w64, dst, lhs, rhs); }
    else if k == 12 { a64_lsrv(a, w64, dst, lhs, rhs); }
    else if k == 13 {
        a64_sub_rr(a, w64, 9, 31, rhs);
        a64_rorv(a, w64, dst, lhs, 9);
    } else {
        a64_rorv(a, w64, dst, lhs, rhs);
    }
}

fn a64_mark_saved_blocks(m: const wdec::Module&, body: wdec::FunctionBodyRec, out: u8[>..]&) {
    out.clear();
    out.resize(body.insns_len, 0);
    var stk: i64[>..<] = [];
    stk.push(-1);
    for off in 0..body.insns_len {
        let ins = m.insns[body.insns_start + off];
        let op = ins.opcode;
        if op == 0x02 || op == 0x03 || op == 0x04 || op == 0x1F {
            if op == 0x1F {
                out[off] = 1;
                for c in m.catches[wdec::pool_start(ins)..wdec::pool_start(ins) + wdec::pool_len(ins)] {
                    let depth = c.label as i64;
                    if depth < stk.len {
                        let target = stk[stk.len - 1 - depth];
                        if target >= 0 { out[target] = 1; }
                    }
                }
            }
            stk.push(off);
        } else if op == 0x0B {
            if stk.len > 0 { let _ = stk.pop(); }
        } else if op == 0x0C || op == 0x0D || op == 0xD5 || op == 0xD6 {
            let depth = ins.a as i64;
            if depth < stk.len {
                let target = stk[stk.len - 1 - depth];
                if target >= 0 { out[target] = 1; }
            }
        } else if op == 0x0E {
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

// Move label arguments to the saved stack height, discarding temporaries.
// The source and destination may overlap. Copy from high to low addresses.
// Preserve X0 for a pending tail transfer via the type dispatcher.
fn a64_unwind(a: A64Asm&, slot: u32, count: i64) {
    a64_ldr_slot(a,3,29,slot);
    if count > 0 {
        a64_mov_imm64(a,4,(count as u64)*8);
        a64_add_rr(a,true,5,22,4);
        let copy = a64_new_label(a);
        a64_bind(a,copy);
        a64_sub_imm(a,true,5,5,8);
        a64_ldr64_uoff(a,6,5,0);
        a64_sub_imm(a,true,3,3,8);
        a64_str64_uoff(a,6,3,0);
        a64_cmp(a,5,22,1,copy);
    }
    a64_mov_rr(a,true,22,3);
}

// X15 carries a nonzero arena offset on an exceptional return.
// X21 points to the globals at the high end of the operand stack.
fn a64_exception_base(a: A64Asm&, m: const wdec::Module&) {
    a64_mov_imm64(a,2,native_globals_bytes(m));
    a64_add_rr(a,true,2,21,2);
}

fn a64_exception_word(a: A64Asm&, off: u32, write: bool) {
    var base: u32 = 2;
    var disp = off;
    if off >= 32768 {
        a64_mov_imm64(a,3,off as u64);
        a64_add_rr(a,true,3,2,3);
        base = 3;
        disp = 0;
    }
    if write {
        a64_pop_x22(a,0);
        a64_str64_uoff(a,0,base,disp);
    } else {
        a64_ldr64_uoff(a,0,base,disp);
        a64_push_x22(a,0);
    }
}

// A Store tag is identified by its linked ID, including imported tags.
fn arm_store_tag_id(a: A64Asm&, tag: u32) {
    a64_ldr64_uoff(a,1,28,176);
    a64_emit(a,0xb9400021|(tag<<10)); // ldr w1,[x1,#tag*4]
}

fn arm_store_throw(a: A64Asm&, m: const wdec::Module&, ins: wdec::Instruction) {
    if ins.opcode == 10 {
        a64_pop_x22(a,15);
        a64_cmp(a,15,31,0,a.traps[4]);
    } else {
        var words: i32[>..] = [];
        let size = native_exn_words(m,ins.a,words);
        a64_ldr64_uoff(a,0,28,144);
        arm_store_tag_id(a,ins.a);
        a64_mov_imm64(a,2,size as u64);
        a64_ldr64_uoff(a,9,0,168);
        a64_frame(a,128,true);
        arm_store_vectors(a,0,true);
        a64_emit(a,0xd63f0120); // blr x9
        arm_store_vectors(a,0,false);
        a64_frame(a,128,false);
        a64_cmp(a,0,31,0,a.traps[12]);
        a64_mov_rr(a,true,2,0);
        a64_mov_rr(a,true,15,0);
        for j in words.len { a64_exception_word(a,words[words.len-1-j] as u32,true); }
    }
    a64_ldr64_uoff(a,9,28,144);
    a64_str64_uoff(a,15,9,128);
}

// Mark the record at X2 as store_caught does.
fn arm_store_caught(a: A64Asm&, captured: bool) {
    a64_emit(a,0x39401040); // ldrb w0,[x2,#4]
    if !captured { a64_emit(a,0x37000060); } // tbnz w0,#0,+12
    a64_emit(a,if captured { 0x32000000 } else { 0x321f0000 }); // orr w0,w0,#1 or #2
    a64_emit(a,0x39001040); // strb w0,[x2,#4]
}

// Add the record of X15 to the used bytes, unless it is among them.
fn a64_keep_exception(a: A64Asm&, m: const wdec::Module&) {
    let kept = a64_new_label(a);
    a64_exception_base(a,m);
    a64_add_rr(a,true,3,2,15);
    a64_emit(a,0xb9400460); // ldr w0,[x3,#4]
    a64_add_rr(a,true,0,0,15);
    a64_mov_imm64(a,1,NATIVE_EXN_HEADER as u64);
    a64_sub_rr(a,true,0,0,1);
    a64_ldr64_uoff(a,1,2,0);
    a64_cmp(a,0,1,9,kept);
    a64_str64_uoff(a,0,2,0);
    a64_bind(a,kept);
}

fn a64_throw(a: A64Asm&, m: const wdec::Module&, ins: wdec::Instruction) {
    if ins.opcode == 10 {
        a64_pop_x22(a,15);
        if m.tags.len == 0 { a64_b(a,a.traps[4]); return; }
        a64_exception_base(a,m);
        a64_ldr64_uoff(a,1,2,0);
        a64_cmp(a,15,31,0,a.traps[4]);
        a64_cmp(a,15,1,8,a.traps[4]);
        a64_mov_imm64(a,0,15);
        a64_and(a,true,0,0,15);
        a64_cmp(a,0,31,1,a.traps[4]);
        return;
    }
    var words: i32[>..] = [];
    let size = native_exn_words(m,ins.a,words);
    a64_exception_base(a,m);
    a64_ldr64_uoff(a,15,2,0);
    a64_mov_imm64(a,1,size as u64);
    a64_add_rr(a,true,1,1,15);
    a64_mov_imm64(a,0,native_exn_bytes(m) as u64);
    a64_cmp(a,1,0,8,a.traps[12]);
    a64_add_imm(a,true,15,15,NATIVE_EXN_HEADER);
    a64_add_rr(a,true,2,2,15);
    a64_mov_imm64(a,0,native_exn_header(ins.a,size));
    a64_str64_uoff(a,0,2,0);
    for j in words.len { a64_exception_word(a,words[words.len-1-j] as u32,true); }
}

// X0..X7 hold the top scalar slots, oldest first. Materialize the stack
// at joins, trapping division and operations without a register path.
fn a64_flush(a: A64Asm&, depth: u32&) {
    for r in 0..depth { a64_push_x22(a,r as u32); }
    depth = 0;
}

fn a64_scalar(a: A64Asm&, ins: const wdec::Instruction&, loc: const u32[:], loc_reg: const i32[:], is_vec: const u8[:], depth: u32&) -> bool {
    let op = ins.opcode;
    if op >= 0x20 && op <= 0x22 {
        if is_vec[ins.a] != 0 { return false; }
        let preg = loc_reg[ins.a];
        if op == 0x20 {
            if depth == 8 { a64_flush(a,depth); }
            if preg >= 0 { a64_mov_rr(a,true,depth,preg as u32); }
            else { a64_ldr_slot(a,depth,29,loc[ins.a]); }
            depth += 1;
        } else {
            if depth == 0 {
                if op == 0x21 && preg >= 0 {
                    a64_pop_x22(a,preg as u32);
                    return true;
                }
                a64_pop_x22(a,0);
                depth = 1;
            }
            if preg >= 0 { a64_mov_rr(a,true,preg as u32,depth-1); }
            else { a64_str_slot(a,depth-1,29,loc[ins.a]); }
            if op == 0x21 { depth -= 1; }
        }
        return true;
    }
    if op >= 0x41 && op <= 0x44 {
        if depth == 8 { a64_flush(a,depth); }
        if op == 0x41 || op == 0x43 { a64_mov_imm64(a,depth,ins.a); }
        else { a64_mov_imm64(a,depth,ins.u64_val); }
        depth += 1;
        return true;
    }
    if op == 0x45 || op == 0x50 {
        if depth == 0 { a64_pop_x22(a,0); depth = 1; }
        a64_subs_rr(a,op == 0x50,31,depth-1,31);
        a64_cset(a,depth-1,0);
        return true;
    }
    let compare = a64_is_int_cmp(op);
    if !compare && !a64_is_int_binop(op) { return false; }
    if depth < 2 {
        if depth == 0 { a64_pop_x22(a,1); }
        else { a64_mov_rr(a,true,1,0); }
        a64_pop_x22(a,0);
        depth = 2;
    }
    let lhs = depth-2;
    let rhs = depth-1;
    depth -= 1;
    if compare {
        let w64 = op >= 0x51;
        a64_subs_rr(a,w64,31,lhs,rhs);
        a64_cset(a,lhs,a64_cmp_cond(op) as u32);
    } else {
        a64_emit_int_binop(a,op,lhs,lhs,rhs);
    }
    return true;
}

// A direct call enters after the stack adapter. Leave older operands on
// X22 and slide the arguments into X0..X7, filling missing slots from X22.
// The two directions of overlap require opposite traversal orders.
fn a64_arguments(a: A64Asm&, depth: u32, args: u32) {
    if depth > args {
        let older = depth-args;
        for i in 0..older { a64_push_x22(a,i as u32); }
        for i in 0..args { a64_mov_rr(a,true,i as u32,older+(i as u32)); }
    } else if depth < args {
        for i in 0..depth { a64_mov_rr(a,true,args-1-(i as u32),depth-1-(i as u32)); }
        for i in 0..args-depth { a64_pop_x22(a,args-depth-1-(i as u32)); }
    }
}

// A tail transfer can return directly from an import or a dispatcher.
// Only promise an X0 result when every successful return uses our epilogue.
fn a64_register_entries(a: A64Asm&, m: const wdec::Module&, labels: i64[>..]&) {
    for body,bi in m.bodies {
        let ft = m.subtypes[m.functions[bi]];
        if ft.len1 > 8 || ft.len2 > 1 || a64_slots(m,ft.start1,ft.len1) != ft.len1 ||
            a64_slots(m,ft.start2,ft.len2) != ft.len2 { continue; }
        if ft.len2 == 1 {
            var tail = false;
            for ins in m.insns[body.insns_start..body.insns_start+body.insns_len] {
                if ins.opcode == 0x12 || ins.opcode == 0x13 || ins.opcode == 0x15 { tail = true; break; }
            }
            if tail { continue; }
        }
        labels[m.imported_funcs+bi] = a64_new_label(a);
    }
}

fn a64_begin_if(
    a: A64Asm&,
    m: const wdec::Module&,
    ins: wdec::Instruction,
    if_step: i64,
    need_blk_slots: bool,
    store: bool,
    recording: bool,
    saved_blocks: const u8[:],
    base: u32,
    frame_bytes: u32,
    arities: i64[>..<]&,
    handlers: i64[>..<]&,
    blk_starts: i64[>..<]&,
    blk_ends: i64[>..<]&,
    blk_elses: i64[>..<]&,
    blk_loops: bool[>..<]&,
    mode: u8, // 0=subs_rr, 1=subs_imm, 2=cbz/cbnz
    w64: bool,
    lhs: u32,
    rhs_or_imm: u32,
    cond_false: u8,
) -> wtype::Error {
    let bt = ins.u64_val as! i64;
    var args: i64 = 0;
    var results: i64 = 0;
    if ins.imm_kind == wdec::IMM_BLOCK_TYPE || bt < 0 {
        if bt != -64 { results = if bt == -5 { 2 } else { 1 }; }
    } else {
        let ty = m.subtypes[bt];
        args = a64_slots(m, ty.start1, ty.len1);
        results = a64_slots(m, ty.start2, ty.len2);
    }
    if need_blk_slots {
        let slot = base + (arities.len as u32) * 8;
        if slot >= frame_bytes { return wtype::err_new(wtype::ErrorKind.ResourceLimit, "AArch64 block limit"); }
        if store || recording || saved_blocks[if_step] != 0 {
            if args == 0 { a64_str_slot(a, 22, 29, slot); }
            else {
                a64_add_imm(a, true, 8, 22, (args as u32) * 8);
                a64_str_slot(a, 8, 29, slot);
            }
        }
    }
    arities.push(results);
    let sl = a64_new_label(a);
    let el = a64_new_label(a);
    let els = a64_new_label(a);
    if mode == 0 {
        a64_subs_rr(a, w64, 31, lhs, rhs_or_imm);
        a64_bcond(a, cond_false, els);
    } else if mode == 1 {
        a64_subs_imm(a, w64, 31, lhs, rhs_or_imm);
        a64_bcond(a, cond_false, els);
    } else {
        a64_cbz(a, w64, lhs, cond_false != 0, els);
    }
    let outer = handlers[handlers.len - 1];
    handlers.push(outer);
    a64_bind(a, sl);
    blk_starts.push(sl); blk_ends.push(el); blk_elses.push(els); blk_loops.push(false);
    return wtype::err_ok();
}

fn a64_compile_one_body(
    a: A64Asm&,
    m: const wdec::Module&,
    bi: i64,
    func_lbls: const i64[:],
    fast: const i64[:],
    guards: const GuardFuncInfo[:],
    dispatch: i64[>..]&,
    tail_dispatch: i64&,
    copy: i64&,
    fill: i64&,
    copy_mem0: i64&,
    fill_mem0: i64&,
    stack_chk_small: i64&,
    tail_space: u32,
    registers: bool,
    cdylib: bool,
    small: bool,
    debug: GuestDebug&,
    debug_info: bool,
    pgo: Pgo&,
    store: const ArmStoreEntries&? = null,
) -> wtype::Error {
    let recording = pgo.path.len != 0;
    var flow = ProfileFlow {};
    let tidx = m.functions[bi];
    let ft = m.subtypes[tidx];
    let body = m.bodies[bi];
    let total_locs = ft.len1 + body.locals_len;

    var steps: i64[>..] = [];
    if recording && !pgo.small { pgo_unroll(m, bi, steps); }
    let count = if steps.len == 0 { body.insns_len } else { steps.len };
    let is_store = if store { true } else { false };
    let use_loc_traps = !is_store && !debug_info && !recording && !a.compress;
    a.use_local_traps = use_loc_traps;
    for ti in 0..21 { a.local_trap_words[ti] = -1; }

    // Fast single-pass prescan for control-slot elision, pure-leaf detection, and hot scalar local pinning.
    var has_try = false;
    var has_return_or_tail = false;
    var has_tail_call = false;
    var has_call = false;
    var has_clobber = false;
    var leaf_safe = true;
    var is_vec: u8[>..] = [];
    is_vec.resize(total_locs, 0);
    var loc_score: i64[>..] = [];
    var loc_reg: i32[>..] = [];
    loc_reg.resize(total_locs, -1);
    var used_pins: u32[>..] = [];
    var used_clobber_pins: u32[>..] = [];

    for i in total_locs {
        let vt = if i < ft.len1 { m.val_types[ft.start1 + i] } else { m.local_types[body.locals_start + i - ft.len1] };
        if vt.kind == wtype::ValKind.V128 { is_vec[i] = 1; leaf_safe = false; }
    }

    if !is_store && !recording && steps.len == 0 {
        if registers && total_locs > 0 { loc_score.resize(total_locs, 0); }
        var loop_depth: i64 = 0;
        var bkind: u8[>..] = [];
        let end_ip = body.insns_start + body.insns_len;
        for ip in body.insns_start..end_ip {
            let ins = m.insns[ip];
            let op = ins.opcode;
            if op == 0x02 || op == 0x04 { bkind.push(0); }
            else if op == 0x03 { bkind.push(1); loop_depth += 1; }
            else if op == 0x1F { has_try = true; leaf_safe = false; bkind.push(0); }
            else if op == 0x0B {
                if bkind.len > 0 && bkind.pop() == 1 { loop_depth -= 1; }
            } else if op == 0x0F { has_return_or_tail = true; }
            else if op == 0x12 || op == 0x13 || op == 0x15 {
                has_return_or_tail = true;
                has_tail_call = true;
                has_call = true;
                leaf_safe = false;
            } else if op == 0x10 {
                has_call = true;
                leaf_safe = false;
                if ins.a < m.imported_funcs { has_clobber = true; }
            } else if op == 0x11 || op == 0x14 || op == 0xFC08 || op == 0xFC0C || (op >= 0xFC0E && op <= 0xFC11) {
                has_call = true;
                has_clobber = true;
                leaf_safe = false;
            } else if (op == 0x3F || op == 0x40) && ins.a != 0 {
                has_clobber = true;
                leaf_safe = false;
            } else if op >= 0x20 && op <= 0x22 && loc_score.len > 0 {
                let sh = if loop_depth > 4 { 12 } else { loop_depth * 3 };
                loc_score[ins.a] += (1 as i64) << (sh as u64);
            } else if op >= 0x28 && op <= 0x3E {
                if ins.b != 0 || ins.u64_val > 4087 || a.spectre { leaf_safe = false; }
            } else if op == 0x23 || op == 0x24 {
                if m.globals[ins.a].ty.value.kind == wtype::ValKind.V128 { leaf_safe = false; }
            } else if op != 0x00 && op != 0x01 && op != 0x05 && op != 0x0C && op != 0x0D
                && op != 0x1A && op != 0x1B && op != 0x41 && op != 0x42
                && !(op >= 0x45 && op <= 0x5A) && !(op >= 0x6A && op <= 0x8A)
                && op != 0xA7 && op != 0xAC && op != 0xAD {
                leaf_safe = false;
            }
        }
    } else {
        has_try = true;
        has_return_or_tail = true;
        leaf_safe = false;
    }

    let need_blk_slots = is_store || recording || body.needs_stack_restore || has_try;
    let need_base_restore = need_blk_slots || has_return_or_tail;

    var saved_blocks: u8[>..] = [];
    if need_blk_slots && !is_store && !recording {
        a64_mark_saved_blocks(m, body, saved_blocks);
    }

    let entry = fast[m.imported_funcs + bi];
    let result = entry >= 0 && ft.len2 == 1;
    let reg_return = entry >= 0 && result && !is_store && !debug_info && m.tags.len == 0;
    let frameless_leaf = registers && leaf_safe && entry >= 0 && !is_store && !debug_info
        && !recording && m.tags.len == 0 && !has_try && !has_tail_call && !has_call
        && !has_clobber && !need_blk_slots && !need_base_restore && total_locs <= 2;

    if frameless_leaf {
        if total_locs >= 1 { loc_reg[0] = 8; }
        if total_locs >= 2 { loc_reg[1] = 10; }
    } else if registers && !is_store && m.tags.len == 0 && !has_try && !has_tail_call && !(a.host_tail && has_call) && total_locs > 0 && loc_score.len == total_locs {
        // Choose up to 5 (standalone) or 4 (cdylib) callee-saved registers for hot scalar locals.
        // Never pin X15: a64_host_return and a64_callback zero X15 unconditionally across transitive calls.
        let est_bytes = 16 + (total_locs as u32) * 16 + 80 + (if need_blk_slots { (body.maximum_nesting as u32) * 8 } else { 0 });
        var pool: u32[5] = [11, 12, 13, 14, 28];
        var pool_len: i64 = 0;
        let allow_x28 = !cdylib && (a.platform_call < 0 || a.macos);
        let allow_x14 = est_bytes < 32000;
        pool[pool_len] = 11; pool_len += 1;
        pool[pool_len] = 12; pool_len += 1;
        pool[pool_len] = 13; pool_len += 1;
        if allow_x14 { pool[pool_len] = 14; pool_len += 1; }
        if allow_x28 { pool[pool_len] = 28; pool_len += 1; }
        let min_score: i64 = if small { 3 } else { 2 };
        for pi in 0..pool_len {
            var best: i64 = -1;
            var best_sc: i64 = min_score - 1;
            for li in 0..total_locs {
                if is_vec[li] != 0 || loc_reg[li] >= 0 { continue; }
                if loc_score[li] > best_sc {
                    best_sc = loc_score[li];
                    best = li;
                }
            }
            if best < 0 { break; }
            let reg = pool[pi];
            loc_reg[best] = reg as i32;
            used_pins.push(reg);
            if reg != 28 { used_clobber_pins.push(reg); }
        }
    }
    // Direct callers keep locals in X11 to X14. Code outside the module can
    // change them, so a function that leaves the module saves all four.
    // A frame of 32 KiB or more uses X14 to address its slots.
    let big_frame = total_locs * 16 + (body.maximum_nesting as i64) * 8 >= 32000;
    if registers && m.tags.len == 0 && !frameless_leaf && (big_frame || (has_clobber && !a.host_tail)) {
        for reg in (if has_clobber { 11 } else { 14 })..15 {
            var saved = false;
            for pin in used_pins { if pin == (reg as u32) { saved = true; } }
            if !saved { used_pins.push(reg as u32); }
        }
    }

    var loc: u32[>..] = [];
    loc.resize(total_locs + 1, 0);
    a.store_locals.clear();
    a.store_operands.clear();
    var loop_map: i64 = -1;
    var cur_off: u32 = 16;
    let pin_save_off = cur_off;
    cur_off += (used_pins.len as u32) * 8;
    let clobber_save_off = cur_off;
    if has_clobber && used_clobber_pins.len > 0 {
        cur_off += (used_clobber_pins.len as u32) * 8;
    }
    for i in total_locs {
        let vt = if i < ft.len1 { m.val_types[ft.start1 + i] } else { m.local_types[body.locals_start + i - ft.len1] };
        if loc_reg[i] >= 0 {
            loc[i] = 0;
        } else {
            loc[i] = cur_off;
            if a.store_mapped && !a.store_trace_only && wval::traced_value(m, vt) { a.store_locals.push(cur_off); }
            cur_off += if vt.kind == wtype::ValKind.V128 { 16 } else { 8 };
        }
    }
    loc[total_locs] = cur_off;
    let base = cur_off;
    let blk_slots: u32 = if need_blk_slots { body.maximum_nesting as u32 } else if need_base_restore { 1 } else { 0 };
    if base > 8388480 || (blk_slots as i64) > (8388480 - (base as i64)) / 8 {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit, "AArch64 local limit");
    }
    var frame_bytes: u32 = (base + blk_slots * 8 + 15) & ~15;

    // The public entry must precede its private body. The Store
    // maps fault PCs to functions using these ranges.
    if store {
        a64_bind(a, store.defs[bi]);
        let exhausted = a64_new_label(a);
        a64_store_debit(a, store.external[bi], store.refill, exhausted);
        arm_store_definition(a, m, ft, func_lbls[m.imported_funcs + bi], store.done, store.frame, store.exceptions);
        a64_bind(a, exhausted);
        if store.external[bi] != 0 {
            a64_ret(a);
        }
    }
    a64_bind(a, func_lbls[(m.imported_funcs as i64) + bi]);
    if entry >= 0 {
        if reg_return {
            a64_frame(a, 16, true);
            a64_stp64(a, 29, 30, 31, 0);
            a64_arguments(a, 0, ft.len1 as u32);
            a64_bl(a, entry);
            a64_push_x22(a, 0);
            a64_ldp64(a, 29, 30, 31, 0);
            a64_frame(a, 16, false);
            a64_ret(a);
            a64_bind(a, entry);
        } else {
            a64_arguments(a, 0, ft.len1 as u32);
            a64_bind(a, entry);
        }
    }
    let first = a64_here(a) * 4;
    if recording { a64_count(a, 40 + bi * 8); }
    if store {
        if body.stack_peak > 524288 { return wtype::err_new(wtype::ErrorKind.ResourceLimit, "AArch64 operand limit"); }
        frame_bytes += (body.stack_peak as u32) * 16 + 96 + tail_space;
        if a.store_mapped { frame_bytes += 16; }
        a64_ldr64_uoff(a, 0, 28, 40); // ctx.stack_floor
        a64_mov_imm64(a, 1, (frame_bytes as u64) + 512);
        a64_add_rr(a, true, 0, 0, 1);
        a64_get_sp(a, 1);
        a64_cmp(a, 1, 0, 3, a.traps[8]);
    } else {
        let args = if entry >= 0 { (ft.len1 as u64) * 8 } else { 0 };
        let op_need = (body.stack_peak as u64) * 16 + 96 + args;
        if frameless_leaf {
            a64_sub_rr(a, true, 9, 22, 27);
            if op_need <= 4095 {
                a64_subs_imm(a, true, 31, 9, op_need as u32);
                a64_bcond(a, 3, a.traps[8]);
            } else {
                a64_mov_imm64(a, 10, op_need);
                a64_cmp(a, 9, 10, 3, a.traps[8]);
            }
        } else if small && !debug_info && !recording && frame_bytes <= 256 && op_need <= 352 {
            if stack_chk_small < 0 { stack_chk_small = a64_new_label(a); }
            a64_mov_rr(a, true, 16, 30);
            a64_bl(a, stack_chk_small);
            a64_mov_rr(a, true, 30, 16);
        } else {
            a64_sub_rr(a, true, 9, 22, 27);
            if op_need <= 4095 {
                a64_subs_imm(a, true, 31, 9, op_need as u32);
                a64_bcond(a, 3, a.traps[8]);
            } else {
                a64_mov_imm64(a, 10, op_need);
                a64_cmp(a, 9, 10, 3, a.traps[8]);
            }
            a64_get_sp(a, 9);
            a64_sub_rr(a, true, 9, 27, 9);
            if (frame_bytes as u64) + 128 <= 4095 {
                a64_add_imm(a, true, 9, 9, frame_bytes + 128);
                a64_cmp_imm12_sh12(a, true, 9, 2048); // 2048 << 12 = 8 MiB
                a64_bcond(a, 8, a.traps[8]);
            } else {
                a64_mov_imm64(a, 10, 8388608 - (frame_bytes as u64) - 128);
                a64_cmp(a, 9, 10, 8, a.traps[8]);
            }
        }
    }
    if entry >= 0 && (m.imported_funcs as i64) + bi < guards.len {
        let info = guards[m.imported_funcs + bi];
        if info.global_idx >= 0 {
            let slow = a64_new_label(a);
            a64_ldr64_uoff(a, 9, 21, (info.global_idx as u32) * 8);
            a64_cbz(a, info.is64, 9, true, slow);
            if !info.is_void && !reg_return { a64_push_x22(a, 0); }
            if m.tags.len > 0 || is_store { a64_mov_imm64(a, 15, 0); }
            a64_ret(a);
            a64_bind(a, slow);
        }
    }
    let alloc = a64_here(a) * 4;
    if frameless_leaf {
        // No SP frame allocation or FP/LR save needed.
    } else if store {
        arm_store_frame(a, frame_bytes);
    } else { a64_frame(a, frame_bytes, true); }
    let allocated = a64_here(a) * 4;
    if !frameless_leaf {
        if debug_info {
            a64_str64_uoff(a, 29, 31, 0);
            a64_str64_uoff(a, 30, 31, 8);
        } else {
            a64_stp64(a, 29, 30, 31, 0);
        }
        a64_get_sp(a, 29);
        if used_pins.len > 0 { a64_save_regs(a, used_pins, pin_save_off); }
    }

    // Materialize the register or stack arguments into pinned registers or local slots.
    if entry >= 0 {
        for i in 0..ft.len1 {
            if loc_reg[i] >= 0 { a64_mov_rr(a, true, loc_reg[i] as u32, i as u32); }
            else { a64_str_slot(a, i as u32, 29, loc[i]); }
        }
    } else {
        var i = ft.len1 - 1;
        while i >= 0 {
            if is_vec[i] != 0 {
                a64_pop_x22(a, 0);
                a64_str_slot(a, 0, 29, loc[i] + 8);
                a64_pop_x22(a, 0);
                a64_str_slot(a, 0, 29, loc[i]);
            } else if loc_reg[i] >= 0 {
                a64_pop_x22(a, loc_reg[i] as u32);
            } else {
                a64_pop_x22(a, 0);
                a64_str_slot(a, 0, 29, loc[i]);
            }
            i -= 1;
        }
    }
    // Zero-initialize non-parameter locals (pair adjacent unpinned stack slots with STP XZR, XZR).
    var zero_offs: u32[>..] = [];
    for i in ft.len1..total_locs {
        if loc_reg[i] >= 0 {
            a64_mov_rr(a, true, loc_reg[i] as u32, 31);
        } else {
            zero_offs.push(loc[i]);
            if is_vec[i] != 0 { zero_offs.push(loc[i] + 8); }
        }
    }
    var zi: i64 = 0;
    while zi < zero_offs.len {
        let z0 = zero_offs[zi];
        if zi + 1 < zero_offs.len && zero_offs[zi + 1] == z0 + 8 && z0 <= 496 {
            a64_stp64(a, 31, 31, 29, z0);
            zi += 2;
        } else {
            a64_str_slot(a, 31, 29, z0);
            zi += 1;
        }
    }
    if need_base_restore { a64_str_slot(a, 22, 29, base); }
    if store {
        a64_mov_imm64(a, 22, frame_bytes as u64);
        a64_add_rr(a, true, 22, 29, 22);
        if a.store_mapped {
            a64_sub_imm(a, true, 22, 22, 16);
            a64_str64_uoff(a, 30, 22, 8);
        }
    }
    let escape = a64_new_label(a);
    var handlers: i64[>..<] = [];
    handlers.push(escape);
    var arities: i64[>..<] = [];
    arities.push(a64_slots(m, ft.start2, ft.len2));
    let epi_lbl = a64_new_label(a);
    let fast_epi_lbl = if reg_return { a64_new_label(a) } else { epi_lbl };
    var blk_starts: i64[>..<] = [];
    var blk_ends: i64[>..<] = [];
    var blk_elses: i64[>..<] = [];
    var blk_loops: bool[>..<] = [];
    blk_starts.push(func_lbls[(m.imported_funcs as i64) + bi]);
    blk_ends.push(epi_lbl);
    blk_elses.push(-1);
    blk_loops.push(false);

    var checked = A64Range {};
    var cached: u32 = 0;
    var step: i64 = 0;
    while step < count {
        let cur_step = step;
        step += 1;
        let ip = if steps.len == 0 { body.insns_start + cur_step } else { steps[cur_step] };
        var ins = m.insns[ip];
            if store {
                if store.costs.len != 0 {
                    if store.costs[ip] != 0 {
                        arm_operand_map(a,m,loop_map,frame_bytes);
                        a64_store_debit(a,store.costs[ip],store.refill,store.done,frame_bytes);
                    }
                    if ins.opcode == 3 { loop_map = ip; }
                }
                if ins.opcode == 0x10 || ins.opcode == 0x11 || ins.opcode == 0x14 || (ins.opcode >= 0xe0 && ins.opcode <= 0xe6) ||
                    ins.opcode == 0xfb1a || ins.opcode == 0xfb20 || ins.opcode == 0xfb21 ||
                    ins.opcode == 0xfb00 || ins.opcode == 0xfb01 || (ins.opcode >= 0xfb06 && ins.opcode <= 0xfb0a) {
                    arm_operand_map(a,m,ip,frame_bytes);
                }
                if ins.opcode == 0xfb1a || ins.opcode == 0xfb1b {
                    arm_convert_ref(a,ins.opcode == 0xfb1a,frame_bytes);
                    continue;
                }
                if ins.opcode >= 0xfb1c && ins.opcode <= 0xfb1e {
                    arm_i31(a,ins.opcode);
                    continue;
                }
                if ins.opcode == 0xfb22 {
                    a64_pop_x22(a,9);
                    a64_cmp(a,9,31,0,a.traps[4]);
                    a64_spec_barrier(a);
                    a64_emit(a,0xb940092b); // ldr w11,[x9,#8]
                    arm_expand(a,false);
                    a64_push_x22(a,11);
                    continue;
                }
                if (ins.opcode >= 0xfb00 && ins.opcode <= 0xfb05) || ins.opcode == 0xfb20 || ins.opcode == 0xfb21 {
                    arm_store_struct(a,m,ins,store,frame_bytes);
                    continue;
                }
                if ins.opcode == 0xfb09 || ins.opcode == 0xfb0a || ins.opcode == 0xfb12 || ins.opcode == 0xfb13 {
                    if !arm_array_segment(a,m,ins,store,frame_bytes) {
                        return wtype::err_new(wtype::ErrorKind.Link,"unsupported AArch64 array initializer");
                    }
                    continue;
                }
                if ins.opcode >= 0xfb06 && ins.opcode <= 0xfb11 {
                    arm_store_array(a,m,ins,store,frame_bytes);
                    continue;
                }
                if (ins.opcode >= 0xfb14 && ins.opcode <= 0xfb17) || ins.opcode == 0xfb23 || ins.opcode == 0xfb24 {
                    let hit = a64_new_label(a);
                    let test = ins.opcode <= 0xfb15;
                    let miss = if test { a64_new_label(a) } else { a.traps[4] };
                    let nullable = ins.opcode == 0xfb15 || ins.opcode == 0xfb17 || ins.opcode == 0xfb24;
                    arm_ref_check(a,m,store.slots,wdec::heap_immediate(ins),nullable,hit,miss,ins.opcode >= 0xfb23);
                    a64_bind(a,hit);
                    if test {
                        let after = a64_new_label(a);
                        a64_mov_imm64(a,0,1);
                        a64_b(a,after);
                        a64_bind(a,miss);
                        a64_mov_imm64(a,0,0);
                        a64_bind(a,after);
                        a64_str64_uoff(a,0,22,0);
                    }
                    continue;
                }
                if ins.opcode == 0xfb18 || ins.opcode == 0xfb19 || ins.opcode == 0xfb25 || ins.opcode == 0xfb26 {
                    let tid = blk_ends.len-1-(ins.a as i64);
                    let taken = a64_new_label(a);
                    let skip = a64_new_label(a);
                    let yes = ins.opcode == 0xfb18 || ins.opcode == 0xfb25;
                    arm_ref_check(a,m,store.slots,wdec::cast_target(ins),(ins.aux&2) != 0,
                        if yes { taken } else { skip },if yes { skip } else { taken },ins.opcode >= 0xfb25);
                    a64_bind(a,taken);
                    if tid != 0 { a64_unwind(a,base+(tid as u32)*8,arities[tid]); }
                    a64_b(a,if blk_loops[tid] { blk_starts[tid] } else { blk_ends[tid] });
                    a64_bind(a,skip);
                    continue;
                }
                if ins.opcode >= 0xe0 && ins.opcode <= 0xe6 {
                    var targets: i64[>..] = [];
                    if ins.opcode >= 0xe3 && ins.opcode <= 0xe5 {
                        for h in m.resume_handlers[wdec::pool_start(ins)..wdec::pool_start(ins)+wdec::pool_len(ins)] {
                            targets.push(if h.is_switch { -1 } else { a64_new_label(a) });
                        }
                    }
                    if !arm_cont_call(a,m,ins,frame_bytes,handlers[handlers.len-1],store.done,targets) {
                        return wtype::err_new(wtype::ErrorKind.ResourceLimit,"ARM64 continuation payload limit");
                    }
                    if targets.len > 0 {
                        let after = a64_new_label(a);
                        a64_b(a,after);
                        for label,j in targets {
                            if label < 0 { continue; }
                            a64_bind(a,label);
                            let tid = blk_ends.len-1-(m.resume_handlers[wdec::pool_start(ins)+j].label as i64);
                            if tid != 0 { a64_unwind(a,base+(tid as u32)*8,arities[tid]); }
                            a64_b(a,if blk_loops[tid] { blk_starts[tid] } else { blk_ends[tid] });
                        }
                        a64_bind(a,after);
                    }
                    continue;
                }
                if ins.opcode == 0x23 || ins.opcode == 0x24 {
                    arm_store_global(a,m,store.vectors,ins.a,ins.opcode == 0x24);
                    continue;
                }
                if (ins.opcode>>8) == 0xfe { arm_store_atomic(a,m,ins); continue; }
                if ins.opcode == 0x12 {
                    arm_store_poll(a,store.done);
                    // The ordinary direct tail transfer below already
                    // restores the caller's link and operand stack.
                }
                if ins.opcode == 0x11 || (ins.opcode >= 0x13 && ins.opcode <= 0x15) {
                    let ty = m.subtypes[ins.a];
                    if ins.opcode == 0x11 || ins.opcode == 0x13 {
                        arm_store_lookup(a,m,ins.a,store.slots[ins.a],ins.b);
                    } else {
                        // Validation already established the call_ref signature.
                        a64_pop_x22(a,9);
                        a64_cmp(a,9,31,0,a.traps[4]);
                        a64_spec_barrier(a);
                    }
                    let tail = ins.opcode == 0x13 || ins.opcode == 0x15;
                    if tail {
                        arm_store_poll(a,store.done);
                        a64_unwind(a,base,a64_slots(m,ty.start1,ty.len1));
                        if debug_info { debug.exits.push(a64_here(a)*4); }
                        a64_leave(a,frame_bytes);
                        if tail_dispatch < 0 { tail_dispatch = a64_new_label(a); }
                        a64_mov_rr(a,true,17,30);
                        a64_bl(a,tail_dispatch);
                        a64_mov_rr(a,true,30,17);
                        arm_store_invoke(a,m,ty,-1,store.done,store.exceptions);
                        if debug_info { debug.exits.push(a64_here(a)*4); }
                    } else {
                        // Give the ABI bridge an actual guest return PC. The
                        // Store walks from that PC across a collecting call.
                        let bridge = a64_new_label(a);
                        let resume = a64_new_label(a);
                        a64_bl(a,bridge);
                        arm_return_site(a,frame_bytes);
                        a64_b(a,resume);
                        a64_bind(a,bridge);
                        arm_store_invoke(a,m,ty,-1,store.done,store.exceptions);
                        a64_bind(a,resume);
                        if store.exceptions { a64_cmp(a,15,31,1,handlers[handlers.len-1]); }
                    }
                    continue;
                }
                if ins.opcode == 0xd2 {
                    a64_ldr64_uoff(a,0,28,160);
                    a64_ldr_slot(a,0,0,ins.a*8);
                    a64_push_x22(a,0);
                    continue;
                }
            }
            if steps.len > 0 && ins.opcode == 0x0d && cur_step+1 < steps.len && steps[cur_step+1] != ip+1 { ins.opcode = 0x1a; }
            let op = ins.opcode;
            if recording { profile_control(pgo,flow,bi,op,ins.a); }

            // Fused AArch64 register/immediate/branch peepholes.
            if registers && steps.len == 0 {
                // 0. Direct zero-copy local moves & constant-to-local / zero-store peepholes.
                if (op == 0x41 || op == 0x42) && step < count {
                    let i1 = m.insns[ip + 1];
                    let o1 = i1.opcode;
                    let cval: u64 = if op == 0x42 { ins.u64_val } else { ins.a as u64 };
                    // 0a. const C; local.set $y -> direct movz/movn/str xzr (no scratch reg!)
                    if o1 == 0x21 && is_vec[i1.a] == 0 {
                        let dr = loc_reg[i1.a];
                        if dr >= 0 {
                            if cval == 0 { a64_mov_rr(a, true, dr as u32, 31); }
                            else { a64_mov_imm64(a, dr as u32, cval); }
                        } else if cval == 0 {
                            a64_str_slot(a, 31, 29, loc[i1.a]);
                        } else {
                            a64_mov_imm64(a, 9, cval);
                            a64_str_slot(a, 9, 29, loc[i1.a]);
                        }
                        if i1.a == checked.local { checked.local = -1; }
                        step += 1;
                        continue;
                    }
                    // 0b. const 0; scalar_store (mem0, off<=4087) -> store XZR/WZR directly!
                    if cval == 0 && !a.spectre && o1 >= 0x36 && o1 <= 0x3E && i1.b == 0 && i1.u64_val <= 4087 {
                        let mt,_ = wdec::mod_memory_type(m, 0);
                        var lbase: i64 = -1;
                        if cur_step > 0 {
                            let prev = m.insns[ip - 1];
                            if prev.opcode == 0x20 || prev.opcode == 0x22 { lbase = prev.a; }
                        }
                        a64_register_access(a, i1, mt.index_type == wtype::IndexType.I64, cached, lbase, checked, -1, -1, true);
                        step += 1;
                        continue;
                    }
                }
                if op == 0x20 && is_vec[ins.a] == 0 && loc_reg[ins.a] < 0 && step < count {
                    let i1 = m.insns[ip + 1];
                    // 0c. local.get $x (slot); local.set $y (pin) -> direct ldr ry, [x29, #loc]
                    if i1.opcode == 0x21 && is_vec[i1.a] == 0 && loc_reg[i1.a] >= 0 {
                        a64_ldr_slot(a, loc_reg[i1.a] as u32, 29, loc[ins.a]);
                        if i1.a == checked.local { checked.local = -1; }
                        step += 1;
                        continue;
                    }
                }
                // 0d. local.set $x; local.get $x -> local.tee $x (avoids redundant reload into cached!)
                if op == 0x21 && is_vec[ins.a] == 0 && cached > 0 && step < count
                    && m.insns[ip + 1].opcode == 0x20 && m.insns[ip + 1].a == ins.a {
                    let dr = loc_reg[ins.a];
                    if dr >= 0 { a64_mov_rr(a, true, dr as u32, cached - 1); }
                    else { a64_str_slot(a, cached - 1, 29, loc[ins.a]); }
                    if ins.a == checked.local { checked.local = -1; }
                    step += 1;
                    continue;
                }
                // 1. Pinned-local patterns starting with local.get $x (pinned rx).
                if op == 0x20 && is_vec[ins.a] == 0 && loc_reg[ins.a] >= 0 {
                    let rx = loc_reg[ins.a] as u32;
                    // 1-0. local.get $x (pin); local.set $y -> direct mov/str (no scratch reg!)
                    if step < count && m.insns[ip + 1].opcode == 0x21 && is_vec[m.insns[ip + 1].a] == 0 {
                        let y = m.insns[ip + 1].a;
                        let ry = loc_reg[y];
                        if ry >= 0 {
                            if (ry as u32) != rx { a64_mov_rr(a, true, ry as u32, rx); }
                        } else {
                            a64_str_slot(a, rx, 29, loc[y]);
                        }
                        if y == checked.local { checked.local = -1; }
                        step += 1;
                        continue;
                    }
                    // 1-1. local.get $x (pin); scalar_load (mem0, off<=4087) -> read rx directly!
                    if !a.spectre && step < count {
                        let i1 = m.insns[ip + 1];
                        if i1.opcode >= 0x28 && i1.opcode <= 0x35 && i1.b == 0 && i1.u64_val <= 4087 {
                            let mt,_ = wdec::mod_memory_type(m, 0);
                            a64_register_access(a, i1, mt.index_type == wtype::IndexType.I64, cached, ins.a, checked, rx as i32);
                            step += 1;
                            continue;
                        }
                    }
                    // 1-2. local.get $x (pin); (const 0 | local.get $y pin); scalar_store (mem0, off<=4087)
                    if !a.spectre && step + 1 < count {
                        let i1 = m.insns[ip + 1];
                        let i2 = m.insns[ip + 2];
                        if i2.opcode >= 0x36 && i2.opcode <= 0x3E && i2.b == 0 && i2.u64_val <= 4087 {
                            let mt,_ = wdec::mod_memory_type(m, 0);
                            if (i1.opcode == 0x41 && i1.a == 0) || (i1.opcode == 0x42 && i1.u64_val == 0) {
                                a64_register_access(a, i2, mt.index_type == wtype::IndexType.I64, cached, ins.a, checked, rx as i32, -1, true);
                                step += 2;
                                continue;
                            }
                            if i1.opcode == 0x20 && is_vec[i1.a] == 0 && loc_reg[i1.a] >= 0 {
                                a64_register_access(a, i2, mt.index_type == wtype::IndexType.I64, cached, ins.a, checked, rx as i32, loc_reg[i1.a]);
                                step += 2;
                                continue;
                            }
                        }
                    }
                    // 1-3. local.get $x (pin); const shift; shl; i32/i64/f32/f64.load (mem0, off==0, implicit_guards32)
                    // lsl w_dst, w_rx, #sh preserves exact 32-bit Wasm wraparound AND zero-extends x_dst!
                    if !a.spectre && a.implicit_guards32 && step + 2 < count {
                        let i1 = m.insns[ip + 1];
                        let i2 = m.insns[ip + 2];
                        let i3 = m.insns[ip + 3];
                        if i1.opcode == 0x41 && i2.opcode == 0x74 && i3.b == 0 && i3.u64_val == 0
                            && i3.opcode >= 0x28 && i3.opcode <= 0x35 {
                            if cached == 8 { a64_flush(a, cached); }
                            let dst = cached;
                            a64_lsl_imm(a, false, dst, rx, i1.a & 31);
                            let code = a64_scalar_code(i3.opcode);
                            a64_emit(a, (code ^ 0x01206800) | (dst << 16) | (19 << 5) | dst);
                            cached += 1;
                            step += 3;
                            continue;
                        }
                    }
                    // 1a. local.get $x; const imm12; add/sub; local.set/tee $x
                    if step + 2 < count {
                        let i1 = m.insns[ip + 1];
                        let i2 = m.insns[ip + 2];
                        let i3 = m.insns[ip + 3];
                        let o1 = i1.opcode;
                        let o2 = i2.opcode;
                        let o3 = i3.opcode;
                        let is_i32_inc = o1 == 0x41 && (o2 == 0x6A || o2 == 0x6B);
                        let is_i64_inc = o1 == 0x42 && (o2 == 0x7C || o2 == 0x7D);
                        if (is_i32_inc || is_i64_inc) && (o3 == 0x21 || o3 == 0x22) && i3.a == ins.a {
                            let w64 = is_i64_inc;
                            var is_sub = o2 == 0x6B || o2 == 0x7D;
                            var imm: u32 = 0;
                            var ok_imm = false;
                            if w64 {
                                if i1.u64_val <= 4095 { imm = i1.u64_val as u32; ok_imm = true; }
                                else if (0 - i1.u64_val) <= 4095 { imm = (0 - i1.u64_val) as u32; is_sub = !is_sub; ok_imm = true; }
                            } else {
                                if i1.a <= 4095 { imm = i1.a; ok_imm = true; }
                                else if (0 - i1.a) <= 4095 { imm = 0 - i1.a; is_sub = !is_sub; ok_imm = true; }
                            }
                            if ok_imm {
                                if is_sub { a64_sub_imm(a, w64, rx, rx, imm); }
                                else { a64_add_imm(a, w64, rx, rx, imm); }
                                if ins.a == checked.local { checked.local = -1; }
                                step += 3;
                                let set_then_get = o3 == 0x21 && step < count
                                    && m.insns[ip + 4].opcode == 0x20 && m.insns[ip + 4].a == ins.a;
                                if o3 == 0x22 || set_then_get {
                                    let jbase: i64 = if set_then_get { ip + 5 } else { ip + 4 };
                                    let jneed: i64 = if set_then_get { 3 } else { 2 };
                                    var fused_latch = false;
                                    if step + jneed < count {
                                        let j0 = m.insns[jbase];
                                        let j1 = m.insns[jbase + 1];
                                        let j2 = m.insns[jbase + 2];
                                        let cmp_ok = a64_is_int_cmp(j1.opcode)
                                            && ((j1.opcode >= 0x51) == w64);
                                        if cmp_ok && j2.opcode == 0x0D {
                                            let tid = blk_ends.len - 1 - (j2.a as i64);
                                            if !need_blk_slots || tid == 0 {
                                                let tgt = if blk_loops[tid] { blk_starts[tid] } else { blk_ends[tid] };
                                                if j0.opcode == 0x20 && is_vec[j0.a] == 0 && loc_reg[j0.a] >= 0 {
                                                    if cached != 0 { a64_flush(a, cached); }
                                                    a64_subs_rr(a, w64, 31, rx, loc_reg[j0.a] as u32);
                                                    a64_bcond(a, a64_cmp_cond(j1.opcode), tgt);
                                                    checked.local = -1;
                                                    step += if set_then_get { 4 } else { 3 };
                                                    fused_latch = true;
                                                } else if (j0.opcode == 0x41 && !w64) || (j0.opcode == 0x42 && w64) {
                                                    let cv: u64 = if w64 { j0.u64_val } else { j0.a as u64 };
                                                    if cv <= 4095 || ((cv & 4095) == 0 && (cv >> 12) <= 4095) {
                                                        if cached != 0 { a64_flush(a, cached); }
                                                        if cv <= 4095 { a64_subs_imm(a, w64, 31, rx, cv as u32); }
                                                        else { a64_cmp_imm12_sh12(a, w64, rx, (cv >> 12) as u32); }
                                                        a64_bcond(a, a64_cmp_cond(j1.opcode), tgt);
                                                        checked.local = -1;
                                                        step += if set_then_get { 4 } else { 3 };
                                                        fused_latch = true;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    if !fused_latch && o3 == 0x22 {
                                        if cached == 8 { a64_flush(a, cached); }
                                        a64_mov_rr(a, true, cached, rx);
                                        cached += 1;
                                    }
                                }
                                continue;
                            }
                        }
                    }
                    // 1b. local.get $x (pin); local.get $y (pin); binop/cmp
                    if step + 1 < count {
                        let i1 = m.insns[ip + 1];
                        let i2 = m.insns[ip + 2];
                        if i1.opcode == 0x20 && is_vec[i1.a] == 0 && loc_reg[i1.a] >= 0 {
                            let ry = loc_reg[i1.a] as u32;
                            let o2 = i2.opcode;
                            if a64_is_int_binop(o2) {
                                if step + 2 < count && m.insns[ip + 3].opcode == 0x21
                                    && is_vec[m.insns[ip + 3].a] == 0 && loc_reg[m.insns[ip + 3].a] >= 0 {
                                    let dst_l = m.insns[ip + 3].a;
                                    a64_emit_int_binop(a, o2, loc_reg[dst_l] as u32, rx, ry);
                                    if dst_l == checked.local { checked.local = -1; }
                                    step += 3;
                                    continue;
                                }
                                if cached == 8 { a64_flush(a, cached); }
                                a64_emit_int_binop(a, o2, cached, rx, ry);
                                cached += 1;
                                step += 2;
                                continue;
                            }
                            if a64_is_int_cmp(o2) {
                                let w64 = o2 >= 0x51;
                                let cond = a64_cmp_cond(o2);
                                if step + 2 < count {
                                    let i3 = m.insns[ip + 3];
                                    if i3.opcode == 0x0D {
                                        let tid = blk_ends.len - 1 - (i3.a as i64);
                                        if !need_blk_slots || tid == 0 {
                                            if cached != 0 { a64_flush(a, cached); }
                                            a64_subs_rr(a, w64, 31, rx, ry);
                                            a64_bcond(a, cond, if blk_loops[tid] { blk_starts[tid] } else { blk_ends[tid] });
                                            checked.local = -1;
                                            step += 3;
                                            continue;
                                        }
                                    } else if i3.opcode == 0x04 {
                                        if cached != 0 { a64_flush(a, cached); }
                                        let eif = a64_begin_if(a, m, i3, cur_step + 3, need_blk_slots, is_store, recording,
                                            saved_blocks, base, frame_bytes, arities, handlers, blk_starts, blk_ends,
                                            blk_elses, blk_loops, 0, w64, rx, ry, cond ^ 1);
                                        if !wtype::err_is_ok(eif) { return eif; }
                                        checked.local = -1;
                                        step += 3;
                                        continue;
                                    }
                                }
                                if cached == 8 { a64_flush(a, cached); }
                                a64_subs_rr(a, w64, 31, rx, ry);
                                a64_cset(a, cached, cond as u32);
                                cached += 1;
                                step += 2;
                                continue;
                            }
                        }
                    }
                    // 1c. local.get $x (pin) as RHS of binop/cmp when cached > 0
                    if cached > 0 && step < count {
                        let i1 = m.insns[ip + 1];
                        let o1 = i1.opcode;
                        if a64_is_int_binop(o1) {
                            let lhs = cached - 1;
                            a64_emit_int_binop(a, o1, lhs, lhs, rx);
                            step += 1;
                            continue;
                        }
                        if a64_is_int_cmp(o1) {
                            let w64 = o1 >= 0x51;
                            let cond = a64_cmp_cond(o1);
                            let lhs = cached - 1;
                            if step + 1 < count {
                                let i2 = m.insns[ip + 2];
                                if i2.opcode == 0x0D {
                                    let tid = blk_ends.len - 1 - (i2.a as i64);
                                    if !need_blk_slots || tid == 0 {
                                        cached -= 1;
                                        if cached != 0 { a64_flush(a, cached); }
                                        a64_subs_rr(a, w64, 31, lhs, rx);
                                        a64_bcond(a, cond, if blk_loops[tid] { blk_starts[tid] } else { blk_ends[tid] });
                                        checked.local = -1;
                                        step += 2;
                                        continue;
                                    }
                                } else if i2.opcode == 0x04 {
                                    cached -= 1;
                                    if cached != 0 { a64_flush(a, cached); }
                                    let eif = a64_begin_if(a, m, i2, cur_step + 2, need_blk_slots, is_store, recording,
                                        saved_blocks, base, frame_bytes, arities, handlers, blk_starts, blk_ends,
                                        blk_elses, blk_loops, 0, w64, lhs, rx, cond ^ 1);
                                    if !wtype::err_is_ok(eif) { return eif; }
                                    checked.local = -1;
                                    step += 2;
                                    continue;
                                }
                            }
                            a64_subs_rr(a, w64, 31, lhs, rx);
                            a64_cset(a, lhs, cond as u32);
                            step += 1;
                            continue;
                        }
                    }
                }
                // 2. Immediate ALU / shift / compare when followed by matching binary op.
                if (op == 0x41 || op == 0x42) && step < count {
                    let i1 = m.insns[ip + 1];
                    let o1 = i1.opcode;
                    let w64 = op == 0x42;
                    let is_addsub = (!w64 && (o1 == 0x6A || o1 == 0x6B)) || (w64 && (o1 == 0x7C || o1 == 0x7D));
                    if is_addsub {
                        var is_sub = o1 == 0x6B || o1 == 0x7D;
                        var imm: u32 = 0;
                        var ok_imm = false;
                        if w64 {
                            if ins.u64_val <= 4095 { imm = ins.u64_val as u32; ok_imm = true; }
                            else if (0 - ins.u64_val) <= 4095 { imm = (0 - ins.u64_val) as u32; is_sub = !is_sub; ok_imm = true; }
                        } else {
                            if ins.a <= 4095 { imm = ins.a; ok_imm = true; }
                            else if (0 - ins.a) <= 4095 { imm = 0 - ins.a; is_sub = !is_sub; ok_imm = true; }
                        }
                        if ok_imm {
                            if cached == 0 { a64_pop_x22(a, 0); cached = 1; }
                            let r = cached - 1;
                            if is_sub { a64_sub_imm(a, w64, r, r, imm); }
                            else { a64_add_imm(a, w64, r, r, imm); }
                            step += 1;
                            continue;
                        }
                    }
                    let is_shift = (!w64 && o1 >= 0x74 && o1 <= 0x78) || (w64 && o1 >= 0x86 && o1 <= 0x8A);
                    if is_shift {
                        if cached == 0 { a64_pop_x22(a, 0); cached = 1; }
                        let r = cached - 1;
                        let sh: u32 = if w64 { (ins.u64_val & 63) as u32 } else { ins.a & 31 };
                        let k = if w64 { o1 - 0x86 } else { o1 - 0x74 };
                        if k == 0 { a64_lsl_imm(a, w64, r, r, sh); }
                        else if k == 1 { a64_asr_imm(a, w64, r, r, sh); }
                        else if k == 2 { a64_lsr_imm(a, w64, r, r, sh); }
                        else if k == 3 {
                            let w: u32 = if w64 { 64 } else { 32 };
                            a64_ror_imm(a, w64, r, r, (w - sh) & (w - 1));
                        } else { a64_ror_imm(a, w64, r, r, sh); }
                        step += 1;
                        continue;
                    }
                    let is_cmp = (!w64 && o1 >= 0x46 && o1 <= 0x4F) || (w64 && o1 >= 0x51 && o1 <= 0x5A);
                    if is_cmp && ((!w64 && ins.a <= 4095) || (w64 && ins.u64_val <= 4095)) {
                        let imm: u32 = if w64 { ins.u64_val as u32 } else { ins.a };
                        let cond = a64_cmp_cond(o1);
                        if step + 1 < count {
                            let i2 = m.insns[ip + 2];
                            if i2.opcode == 0x0D {
                                let tid = blk_ends.len - 1 - (i2.a as i64);
                                if !need_blk_slots || tid == 0 {
                                    var lhs: u32 = 0;
                                    if cached == 0 { a64_pop_x22(a, 0); }
                                    else { cached -= 1; lhs = cached; }
                                    if cached != 0 { a64_flush(a, cached); }
                                    a64_subs_imm(a, w64, 31, lhs, imm);
                                    a64_bcond(a, cond, if blk_loops[tid] { blk_starts[tid] } else { blk_ends[tid] });
                                    checked.local = -1;
                                    step += 2;
                                    continue;
                                }
                            } else if i2.opcode == 0x04 {
                                var lhs: u32 = 0;
                                if cached == 0 { a64_pop_x22(a, 0); }
                                else { cached -= 1; lhs = cached; }
                                if cached != 0 { a64_flush(a, cached); }
                                let eif = a64_begin_if(a, m, i2, cur_step + 2, need_blk_slots, is_store, recording,
                                    saved_blocks, base, frame_bytes, arities, handlers, blk_starts, blk_ends,
                                    blk_elses, blk_loops, 1, w64, lhs, imm, cond ^ 1);
                                if !wtype::err_is_ok(eif) { return eif; }
                                checked.local = -1;
                                step += 2;
                                continue;
                            }
                        }
                        if cached == 0 { a64_pop_x22(a, 0); cached = 1; }
                        let r = cached - 1;
                        a64_subs_imm(a, w64, 31, r, imm);
                        a64_cset(a, r, cond as u32);
                        step += 1;
                        continue;
                    }
                }
                // 3. Fused eqz (0x45/0x50) + br_if/if -> single CBZ/CBNZ!
                if (op == 0x45 || op == 0x50) && step < count {
                    let w64 = op == 0x50;
                    let i1 = m.insns[ip + 1];
                    if i1.opcode == 0x0D {
                        let tid = blk_ends.len - 1 - (i1.a as i64);
                        if !need_blk_slots || tid == 0 {
                            var r: u32 = 0;
                            if cached == 0 { a64_pop_x22(a, 0); }
                            else { cached -= 1; r = cached; }
                            if cached != 0 { a64_flush(a, cached); }
                            a64_cbz(a, w64, r, false, if blk_loops[tid] { blk_starts[tid] } else { blk_ends[tid] });
                            checked.local = -1;
                            step += 1;
                            continue;
                        }
                    } else if i1.opcode == 0x04 {
                        var r: u32 = 0;
                        if cached == 0 { a64_pop_x22(a, 0); }
                        else { cached -= 1; r = cached; }
                        if cached != 0 { a64_flush(a, cached); }
                        let eif = a64_begin_if(a, m, i1, cur_step + 1, need_blk_slots, is_store, recording,
                            saved_blocks, base, frame_bytes, arities, handlers, blk_starts, blk_ends,
                            blk_elses, blk_loops, 2, w64, r, 0, 1);
                        if !wtype::err_is_ok(eif) { return eif; }
                        checked.local = -1;
                        step += 1;
                        continue;
                    }
                }
                // 4. Fused compare (0x46..0x4F, 0x51..0x5A) + br_if/if -> SUBS + B.cond!
                if a64_is_int_cmp(op) && step < count {
                    let w64 = op >= 0x51;
                    let cond = a64_cmp_cond(op);
                    let i1 = m.insns[ip + 1];
                    if i1.opcode == 0x0D {
                        let tid = blk_ends.len - 1 - (i1.a as i64);
                        if !need_blk_slots || tid == 0 {
                            var lhs: u32 = 0;
                            var rhs: u32 = 1;
                            if cached >= 2 {
                                lhs = cached - 2;
                                rhs = cached - 1;
                                cached -= 2;
                            } else if cached == 1 {
                                a64_pop_x22(a, 1);
                                lhs = 1; rhs = 0; cached = 0;
                            } else {
                                a64_pop_x22(a, 1);
                                a64_pop_x22(a, 0);
                            }
                            if cached != 0 { a64_flush(a, cached); }
                            a64_subs_rr(a, w64, 31, lhs, rhs);
                            a64_bcond(a, cond, if blk_loops[tid] { blk_starts[tid] } else { blk_ends[tid] });
                            checked.local = -1;
                            step += 1;
                            continue;
                        }
                    } else if i1.opcode == 0x04 {
                        var lhs: u32 = 0;
                        var rhs: u32 = 1;
                        if cached >= 2 {
                            lhs = cached - 2;
                            rhs = cached - 1;
                            cached -= 2;
                        } else if cached == 1 {
                            a64_pop_x22(a, 1);
                            lhs = 1; rhs = 0; cached = 0;
                        } else {
                            a64_pop_x22(a, 1);
                            a64_pop_x22(a, 0);
                        }
                        if cached != 0 { a64_flush(a, cached); }
                        let eif = a64_begin_if(a, m, i1, cur_step + 1, need_blk_slots, is_store, recording,
                            saved_blocks, base, frame_bytes, arities, handlers, blk_starts, blk_ends,
                            blk_elses, blk_loops, 0, w64, lhs, rhs, cond ^ 1);
                        if !wtype::err_is_ok(eif) { return eif; }
                        checked.local = -1;
                        step += 1;
                        continue;
                    }
                }
            }

            if a64_scalar(a,ins,loc,loc_reg,is_vec,cached) {
                if !registers { a64_flush(a,cached); }
                if (op == 0x21 || op == 0x22) && ins.a == checked.local { checked.local = -1; }
                continue;
            }
            if registers && (op == 0x23 || op == 0x24) && m.globals[ins.a].ty.value.kind != wtype::ValKind.V128 {
                if op == 0x23 {
                    if cached == 8 { a64_flush(a,cached); }
                    a64_ldr64_uoff(a,cached,21,ins.a*8);
                    cached += 1;
                } else {
                    if cached == 0 { a64_pop_x22(a,0); cached = 1; }
                    cached -= 1;
                    a64_str64_uoff(a,cached,21,ins.a*8);
                }
                continue;
            }
            if registers && cached != 0 && (op == 0xa7 || op == 0xac || op == 0xad) {
                let r = cached-1;
                if op == 0xac { a64_emit(a,0x93407c00|(r<<5)|r); } // sxtw
                else { a64_mov_rr(a,false,r,r); }
                continue;
            }
            if registers && !a.spectre && op >= 0x28 && op <= 0x3e && ins.b == 0 && ins.u64_val <= 4087 {
                let mt,_ = wdec::mod_memory_type(m,0);
                var local: i64 = -1;
                if op < 0x36 && cur_step > 0 {
                    let prev = m.insns[ip-1];
                    if prev.opcode == 0x20 || prev.opcode == 0x22 { local = prev.a; }
                } else if op >= 0x36 && cur_step >= 2 {
                    let prev1 = m.insns[ip-1];
                    let prev2 = m.insns[ip-2];
                    if (prev2.opcode == 0x20 || prev2.opcode == 0x22)
                        && (prev1.opcode == 0x20 || (prev1.opcode >= 0x41 && prev1.opcode <= 0x44)) {
                        local = prev2.a;
                    }
                }
                a64_register_access(a,ins,mt.index_type == wtype::IndexType.I64,cached,local,checked);
                continue;
            }
            if registers && !a.spectre && !a.store_memory && (op == 0xFC0A || op == 0xFC0B)
                && ins.a == 0 && (op == 0xFC0B || ins.b == 0) {
                a64_arguments(a, cached, 3);
                cached = 0;
                if op == 0xFC0A {
                    if copy_mem0 < 0 { copy_mem0 = a64_new_label(a); }
                    a64_bl(a, copy_mem0);
                } else {
                    if fill_mem0 < 0 { fill_mem0 = a64_new_label(a); }
                    a64_bl(a, fill_mem0);
                }
                checked.local = -1;
                continue;
            }
            checked.local = -1;
            if op == 0x10 && fast[ins.a] >= 0 {
                let callee = m.subtypes[m.functions[ins.a-m.imported_funcs]];
                a64_arguments(a,cached,callee.len1 as u32);
                a64_bl(a,fast[ins.a]);
                if m.tags.len > 0 { a64_cmp(a,15,31,1,handlers[handlers.len-1]); }
                cached = callee.len2 as u32;
                if cached != 0 && (is_store || debug_info || m.tags.len > 0) {
                    a64_add_imm(a,true,22,22,8);
                }
                continue;
            }
            if reg_return && op == 0x0B && blk_ends.len == 1 && cached == 1 && !need_base_restore {
                let _ = handlers.pop();
                let _ = arities.pop();
                let _ = blk_starts.pop();
                let _ = blk_ends.pop();
                let _ = blk_elses.pop();
                let _ = blk_loops.pop();
                continue;
            }
            if reg_return && op == 0x0F && cached == 1 && !need_base_restore {
                cached = 0;
                a64_b(a, fast_epi_lbl);
                continue;
            }
            // Consume a branch condition in place while spilling the live
            // values below it. The block-height calculation reserves X8.
            var condition: u32 = 0;
            if op == 0x04 || op == 0x0d {
                if cached == 0 { a64_pop_x22(a,0); }
                else { cached -= 1; condition = cached; }
            }
            if cached != 0 { a64_flush(a,cached); }
            if op == 0x00 { a64_b(a,a.traps[1]); }
            else if op == 0x01 || (op >= 0xBC && op <= 0xBF) { a64_nop(a); }
            else if op == 0x08 || op == 0x0a {
                if store { arm_store_throw(a,m,ins); }
                else { a64_throw(a,m,ins); }
                a64_b(a,handlers[handlers.len-1]);
            } else if (op >= 0x02 && op <= 0x04) || op == 0x1F {
                let bt = ins.u64_val as! i64;
                var args: i64 = 0;
                var results: i64 = 0;
                if ins.imm_kind == wdec::IMM_BLOCK_TYPE || (op == 0x1F && ins.aux == 1) || bt < 0 {
                    if bt != -64 { results = if bt == -5 { 2 } else { 1 }; }
                } else {
                    let ty = m.subtypes[bt];
                    args = a64_slots(m,ty.start1,ty.len1);
                    results = a64_slots(m,ty.start2,ty.len2);
                }
                let slot = base+(arities.len as u32)*8;
                if need_blk_slots {
                    if slot >= frame_bytes { return wtype::err_new(wtype::ErrorKind.ResourceLimit,"AArch64 block limit"); }
                    if is_store || recording || saved_blocks[cur_step] != 0 {
                        if args == 0 { a64_str_slot(a,22,29,slot); }
                        else {
                            a64_add_imm(a,true,8,22,(args as u32)*8);
                            a64_str_slot(a,8,29,slot);
                        }
                    }
                }
                arities.push(if op == 3 { args } else { results });
                let sl = a64_new_label(a);
                let el = a64_new_label(a);
                var els: i64 = -1;
                if op == 4 {
                    els = a64_new_label(a);
                    if recording {
                        a64_subs_rr(a,false,31,condition,31);
                        let yes = a64_new_label(a);
                        a64_bcond(a,1,yes);
                        a64_count(a,flow.skipped);
                        a64_b(a,els);
                        a64_bind(a,yes);
                        a64_count(a,flow.taken);
                    } else { a64_cbz(a,false,condition,false,els); }
                }
                let outer = handlers[handlers.len-1];
                if op == 0x1F {
                    let landing = a64_new_label(a);
                    handlers.push(landing);
                    a64_b(a,sl);
                    a64_bind(a,landing);
                    for c in m.catches[wdec::pool_start(ins)..wdec::pool_start(ins)+wdec::pool_len(ins)] {
                        let miss = a64_new_label(a);
                        if store {
                            a64_ldr64_uoff(a,9,28,144);
                            a64_ldr64_uoff(a,2,9,128);
                            if c.has_tag {
                                a64_emit(a,0xb9400040); // ldr w0,[x2]
                                arm_store_tag_id(a,c.tag);
                                a64_cmp(a,0,1,1,miss);
                                a64_spec_barrier(a);
                            }
                            a64_str64_uoff(a,31,9,128);
                            arm_store_caught(a,(c.kind&1) != 0);
                            a64_mov_rr(a,true,15,2);
                        } else if c.has_tag {
                            a64_exception_base(a,m);
                            a64_add_rr(a,true,2,2,15);
                            a64_emit(a,0xb9400040); // ldr w0,[x2]
                            a64_mov_imm64(a,1,c.tag as u64);
                            a64_cmp(a,0,1,1,miss);
                        }
                        a64_ldr_slot(a,22,29,slot);
                        if c.has_tag {
                            var words: i32[>..] = [];
                            let size = native_exn_words(m,c.tag,words);
                            if !a.store_memory {
                                a64_mov_imm64(a,0,(native_exn_bytes(m)+NATIVE_EXN_HEADER) as u64);
                                a64_mov_imm64(a,1,size as u64);
                                a64_add_rr(a,true,1,15,1);
                                a64_cmp(a,1,0,8,a.traps[4]);
                            }
                            for off in words { a64_exception_word(a,off as u32,false); }
                        }
                        if (c.kind&1) != 0 {
                            a64_push_x22(a,15);
                            if !store { a64_keep_exception(a,m); }
                        }
                        a64_mov_imm64(a,15,0);
                        let tid = blk_ends.len-1-(c.label as i64);
                        if tid != 0 { a64_unwind(a,base+(tid as u32)*8,arities[tid]); }
                        a64_b(a,if blk_loops[tid] { blk_starts[tid] } else { blk_ends[tid] });
                        a64_bind(a,miss);
                    }
                    a64_b(a,outer);
                } else { handlers.push(outer); }
                a64_bind(a,sl);
                if store {
                    if op == 3 { arm_store_poll(a,store.done); }
                }
                blk_starts.push(sl); blk_ends.push(el); blk_elses.push(els); blk_loops.push(op == 3);
            } else if op == 0x05 {
                let idx = blk_ends.len - 1;
                a64_b(a, blk_ends[idx]);
                a64_bind(a, blk_elses[idx]);
                blk_elses[idx] = -1;
            } else if op == 0x0B {
                let _ = handlers.pop();
                let _ = arities.pop();
                let _ = blk_starts.pop();
                let el = blk_ends.pop();
                let els = blk_elses.pop();
                let _ = blk_loops.pop();
                if els >= 0 { a64_bind(a, els); }
                if blk_ends.len > 0 { a64_bind(a, el); }
            } else if op == 0x0C || op == 0x0D {
                let tid = blk_ends.len - 1 - (ins.a as i64);
                let tgt = if blk_loops[tid] { blk_starts[tid] } else { blk_ends[tid] };
                if op == 0x0D && !recording && (!need_blk_slots || tid == 0) {
                    a64_cbz(a, false, condition, true, tgt);
                } else {
                    let skip = a64_new_label(a);
                    if op == 0x0D {
                        a64_cbz(a, false, condition, false, skip);
                        if recording { a64_count(a,flow.taken); }
                    }
                    if need_blk_slots && tid != 0 { a64_unwind(a,base+(tid as u32)*8,arities[tid]); }
                    a64_b(a,tgt);
                    a64_bind(a,skip);
                    if recording && op == 0x0D { a64_count(a,flow.skipped); }
                }
            } else if op == 0x0E {
                a64_pop_x22(a,0);
                a64_mov_rr(a,false,0,0);
                let n = wdec::pool_len(ins);
                for k in n+1 {
                    let skip = a64_new_label(a);
                    if k < n {
                        if k <= 4095 {
                            a64_subs_imm(a, false, 31, 0, k as u32);
                            a64_bcond(a, 1, skip);
                        } else {
                            a64_mov_imm64(a,1,k as u64);
                            a64_cmp(a,0,1,1,skip);
                        }
                    }
                    let depth = if k < n { m.u32_pool[wdec::pool_start(ins)+k] } else { ins.b };
                    let tid = blk_ends.len-1-(depth as i64);
                    if need_blk_slots && tid != 0 { a64_unwind(a,base+(tid as u32)*8,arities[tid]); }
                    a64_b(a,if blk_loops[tid] { blk_starts[tid] } else { blk_ends[tid] });
                    a64_bind(a,skip);
                }
            } else if op == 0x0F { a64_b(a,epi_lbl); }
            else if op >= 0x10 && op <= 0x15 {
                let save_clob = has_clobber && used_clobber_pins.len > 0
                    && ((op == 0x10 && ins.a < m.imported_funcs) || op == 0x11 || op == 0x14);
                var target: i64 = -1;
                var ty = ins.a;
                if op == 0x10 || op == 0x12 {
                    target = func_lbls[ins.a];
                    let index,_ = wdec::mod_func_type_idx(m,ins.a);
                    ty = index;
                } else {
                    if op == 0x11 || op == 0x13 { a64_table_access(a,m,ins.b,false,a.traps[3]); }
                    else { a64_pop_x22(a,0); }
                    if dispatch[ty] < 0 { dispatch[ty] = a64_new_label(a); }
                    target = dispatch[ty];
                }
                if op == 0x12 || op == 0x13 || op == 0x15 {
                    let callee = m.subtypes[ty];
                    a64_unwind(a,base,a64_slots(m,callee.start1,callee.len1));
                    if debug_info { debug.exits.push(a64_here(a)*4); }
                    a64_leave_body(a,frame_bytes,used_pins,pin_save_off,debug_info);
                    a64_b(a,target);
                    if debug_info { debug.exits.push(a64_here(a)*4); }
                } else {
                    if save_clob { a64_save_regs(a, used_clobber_pins, clobber_save_off); }
                    var choices = ProfileTargets {};
                    if op == 0x11 || op == 0x14 {
                        let site = pgo.next_site;
                        pgo.next_site += 1;
                        if recording { a64_count_target(a,pgo.sites_offset+64*site); }
                        if site < pgo.preferred.len { choices = pgo.preferred[site]; }
                    }
                    var done: i64 = -1;
                    for k in choices.count {
                        let likely = choices.ids[k];
                        let tid,ok = wdec::mod_func_type_idx(m,likely);
                        if !ok || !wval::defined_subtype(m,0,tid,0,ty) { continue; }
                        if done < 0 { done = a64_new_label(a); }
                        let miss = a64_new_label(a);
                        a64_mov_imm64(a,1,(likely+1) as u64);
                        a64_cmp(a,0,1,1,miss);
                        a64_bl(a,func_lbls[likely]);
                        a64_b(a,done);
                        a64_bind(a,miss);
                    }
                    a64_bl(a,target);
                    arm_return_site(a,frame_bytes);
                    if done >= 0 { a64_bind(a,done); }
                    if save_clob { a64_load_regs(a, used_clobber_pins, clobber_save_off); }
                    if store {
                        if store.exceptions { a64_cmp(a,15,31,1,handlers[handlers.len-1]); }
                    } else if m.tags.len > 0 { a64_cmp(a,15,31,1,handlers[handlers.len-1]); }
                }
            } else if op == 0x1A {
                a64_add_imm(a,true,22,22,if ins.aux == 1 { 16 } else { 8 });
            } else if op == 0x1B || op == 0x1C {
                a64_pop_x22(a,2);
                a64_subs_rr(a,false,31,2,31);
                let vector = ins.aux == 1 || (op == 0x1C && m.val_types[wdec::pool_start(ins)].kind == wtype::ValKind.V128);
                a64_pop_x22(a,1);
                if vector { a64_pop_x22(a,4); }
                a64_pop_x22(a,0);
                if vector {
                    a64_pop_x22(a,3);
                    a64_emit(a,0x9A841063); // csel x3,x3,x4,ne
                    a64_push_x22(a,3);
                }
                a64_emit(a,0x9A811000); // csel x0,x0,x1,ne
                a64_push_x22(a,0);
            } else if op >= 0x20 && op <= 0x22 {
                // Vector locals occupy two slots.
                let at = loc[ins.a];
                if op == 0x20 {
                    a64_ldr_slot(a,0,29,at);
                    a64_push_x22(a,0);
                    a64_ldr_slot(a,0,29,at+8);
                    a64_push_x22(a,0);
                } else {
                    a64_ldr64_uoff(a,0,22,0);
                    a64_str_slot(a,0,29,at+8);
                    a64_ldr64_uoff(a,0,22,8);
                    a64_str_slot(a,0,29,at);
                    if op == 0x21 { a64_add_imm(a,true,22,22,16); }
                }
            } else if op == 0x23 {
                if m.globals[ins.a].ty.value.kind == wtype::ValKind.V128 {
                    a64_high_bank(a,m);
                    a64_ldr64_uoff(a,0,2,ins.a*8);
                    a64_push_x22(a,0);
                }
                a64_ldr64_uoff(a,0,21,ins.a*8);
                a64_push_x22(a,0);
            } else if op == 0x24 {
                a64_pop_x22(a,0);
                a64_str64_uoff(a,0,21,ins.a*8);
                if m.globals[ins.a].ty.value.kind == wtype::ValKind.V128 {
                    a64_high_bank(a,m);
                    a64_pop_x22(a,0);
                    a64_str64_uoff(a,0,2,ins.a*8);
                }
            } else if op == 0x25 || op == 0x26 {
                a64_table_access(a,m,ins.a,op == 0x26,a.traps[3]);
                if op == 0x25 { a64_push_x22(a,0); }
            } else if op == 0xd1 || op == 0xd3 {
                a64_pop_x22(a,0);
                if op == 0xd3 { a64_pop_x22(a,1); }
                a64_subs_rr(a,true,31,0,if op == 0xd3 { 1 } else { 31 });
                a64_emit(a,0x1A9F17E0); // cset w0,eq
                a64_push_x22(a,0);
            } else if op == 0xd4 {
                a64_ldr64_uoff(a,0,22,0);
                a64_cmp(a,0,31,0,a.traps[4]);
            } else if op == 0xd5 || op == 0xd6 {
                let tid = blk_ends.len-1-(ins.a as i64);
                let skip = a64_new_label(a);
                if op == 0xd5 { a64_pop_x22(a,0); }
                else { a64_ldr64_uoff(a,0,22,0); }
                a64_cmp(a,0,31,if op == 0xd5 { 1 } else { 0 },skip);
                if need_blk_slots && tid != 0 { a64_unwind(a,base+(tid as u32)*8,arities[tid]); }
                a64_b(a,if blk_loops[tid] { blk_starts[tid] } else { blk_ends[tid] });
                a64_bind(a,skip);
                if op == 0xd5 { a64_push_x22(a,0); }
                else { a64_add_imm(a,true,22,22,8); }
            } else if op == 0xD0 || op == 0xD2 {
                a64_mov_imm64(a,0,if op == 0xD0 { 0 } else { (ins.a as u64)+1 });
                a64_push_x22(a,0);
            } else if op >= 0x28 && op <= 0x3E {
                let mt,_ = wdec::mod_memory_type(m,ins.b);
                a64_memory_access(a,ins,mt.index_type == wtype::IndexType.I64,
                    if ins.b == 0 { a.memory_trap } else { a.traps[2] });
            } else if op == 0x3F || op == 0x40 {
                let save_clob = has_clobber && used_clobber_pins.len > 0 && ins.a != 0;
                if save_clob { a64_save_regs(a, used_clobber_pins, clobber_save_off); }
                let mt,_ = wdec::mod_memory_type(m,ins.a);
                a64_memory_pages(a,op,mt.index_type == wtype::IndexType.I64,mt.page_size_log2,ins.a);
                if save_clob { a64_load_regs(a, used_clobber_pins, clobber_save_off); }
            } else if op == 0xfc13 || op == 0xfc14 {
                // Both operands have low word first. Preserve NZCV
                // between the low limb and the high carry or borrow.
                a64_pop_x22(a,3);
                a64_pop_x22(a,2);
                a64_pop_x22(a,1);
                a64_pop_x22(a,0);
                if op == 0xfc13 {
                    a64_emit(a,0xab020000); // adds x0,x0,x2
                    a64_emit(a,0x9a030021); // adc x1,x1,x3
                } else {
                    a64_subs_rr(a,true,0,0,2);
                    a64_emit(a,0xda030021); // sbc x1,x1,x3
                }
                a64_push_x22(a,0);
                a64_push_x22(a,1);
            } else if op == 0xfc15 || op == 0xfc16 {
                a64_pop_x22(a,1);
                a64_pop_x22(a,0);
                a64_mul(a,true,2,0,1);
                // smulh/umulh x3,x0,x1
                a64_emit(a,if op == 0xfc15 { 0x9b417c03 } else { 0x9bc17c03 });
                a64_push_x22(a,2);
                a64_push_x22(a,3);
            } else if op == 0xFC08 || op == 0xFC0C {
                let save_clob = has_clobber && used_clobber_pins.len > 0;
                if save_clob { a64_save_regs(a, used_clobber_pins, clobber_save_off); }
                if !a64_init_segment(a,m,ins.a,ins.b,op == 0xFC0C,a.traps[if op == 0xFC0C { 3 } else { 2 }]) {
                    return wtype::err_new(wtype::ErrorKind.Link,"unsupported AArch64 element initializer");
                }
                if save_clob { a64_load_regs(a, used_clobber_pins, clobber_save_off); }
            } else if op == 0xFC09 || op == 0xFC0D {
                a64_segment(a,m,ins.a,op == 0xFC0D,true);
            } else if op >= 0xFC0E && op <= 0xFC11 {
                let save_clob = has_clobber && used_clobber_pins.len > 0;
                if save_clob { a64_save_regs(a, used_clobber_pins, clobber_save_off); }
                a64_table_bulk(a,m,op,ins.a,ins.b,a.traps[3]);
                if save_clob { a64_load_regs(a, used_clobber_pins, clobber_save_off); }
            } else if op == 0xFC0A || op == 0xFC0B {
                if !registers { a64_bulk(a,m,ins,a.traps[2],-1); continue; }
                if op == 0xFC0A && copy < 0 { copy = a64_new_label(a); }
                if op == 0xFC0B && fill < 0 { fill = a64_new_label(a); }
                a64_bulk(a,m,ins,a.traps[2],if op == 0xFC0A { copy } else { fill });
            } else if (op >= 0xfd00 && op <= 0xfd0b) || (op >= 0xfd54 && op <= 0xfd5d) {
                let mt,_ = wdec::mod_memory_type(m,ins.b);
                a64_memory_access(a,ins,mt.index_type == wtype::IndexType.I64,
                    if ins.b == 0 { a.memory_trap } else { a.traps[2] });
            } else if op == 0xFD0C {
                a64_mov_imm64(a,0,ins.u64_val2);
                a64_push_x22(a,0);
                a64_mov_imm64(a,0,ins.u64_val);
                a64_push_x22(a,0);
            } else if (op >= 0xfd0d && op <= 0xfdff) || (op >= 0xfa00 && op <= 0xfa13) {
                if !a64_vector(a,ins) { return wtype::err_new(wtype::ErrorKind.Link,"unsupported AArch64 vector operation"); }
            } else if (op >= 0xB2 && op <= 0xB5) || (op >= 0xB7 && op <= 0xBA) {
                // SCVTF / UCVTF from W0 or X0 to S0 or D0.
                let double = op >= 0xB7;
                let form = op - (if double { 0xB7 } else { 0xB2 });
                let width: u32 = if form >= 2 { 0x80000000 } else { 0 };
                let precision: u32 = if double { 0x00400000 } else { 0 };
                a64_pop_x22(a,0);
                a64_emit(a,0x1E220000|width|precision|(((form as u32)&1)<<16));
                a64_emit(a,if double { 0x9E660000 } else { 0x1E260000 });
                a64_push_x22(a,0);
            } else if op == 0xb6 || op == 0xbb {
                a64_pop_x22(a,0);
                a64_float_convert(a,op == 0xb6);
                a64_push_x22(a,0);
            } else if (op >= 0x5b && op <= 0x66) || (op >= 0x8b && op <= 0xa6) {
                a64_float(a,op);
            } else if (op >= 0xa8 && op <= 0xab) || (op >= 0xae && op <= 0xb1) ||
                (op >= 0xfc00 && op <= 0xfc07) {
                a64_truncate(a,op);
            } else if op == 0x69 || op == 0x7b || (op >= 0xc0 && op <= 0xc4) {
                a64_integer_unary(a,op);
            } else if op == 0xA7 || op == 0xAC || op == 0xAD {
                a64_pop_x22(a,0);
                if op == 0xAC { a64_emit(a,0x93407C00); }
                else { a64_mov_rr(a,false,0,0); }
                a64_push_x22(a,0);
            } else if op == 0x67 || op == 0x68 || op == 0x79 || op == 0x7A {
                let sf: u32 = if op >= 0x79 { 0x80000000 } else { 0 };
                a64_pop_x22(a,0);
                if op == 0x68 || op == 0x7A { a64_emit(a,sf|0x5AC00000); } // rbit
                a64_emit(a,sf|0x5AC01000); // clz
                a64_push_x22(a,0);
            } else if (op >= 0x6D && op <= 0x70) || (op >= 0x7F && op <= 0x82) {
                let w64 = op >= 0x7C;
                let k = if w64 { op - 0x7C } else { op - 0x6A };
                a64_pop_x22(a, 1);
                a64_pop_x22(a, 0);
                a64_subs_rr(a,w64,31,1,31);
                a64_bcond(a,0,a.traps[5]);
                if k == 3 {
                    let safe = a64_new_label(a);
                    a64_mov_imm64(a,2,if w64 { 0x8000000000000000 } else { 0x80000000 });
                    a64_cmp(a,0,2,1,safe);
                    a64_add_imm(a,w64,2,1,1);
                    a64_cmp(a,2,31,0,a.traps[6]);
                    a64_bind(a,safe);
                }
                if k == 3 || k == 5 { a64_sdiv(a,w64,2,0,1); }
                else { a64_udiv(a,w64,2,0,1); }
                if k >= 5 { a64_emit(a,if w64 { 0x9B018040 } else { 0x1B018040 }); } // msub
                else { a64_mov_rr(a,w64,0,2); }
                a64_push_x22(a, 0);
            } else {
                return wtype::err_new(wtype::ErrorKind.Link,"unsupported AArch64 instruction");
            }
        }

    if reg_return {
        if cached == 1 {
            a64_bind(a, fast_epi_lbl);
            if !frameless_leaf { a64_leave_body(a, frame_bytes, used_pins, pin_save_off, debug_info); }
            a64_ret(a);
            a64_bind(a, epi_lbl);
            a64_pop_x22(a, 0);
            if need_base_restore { a64_ldr_slot(a, 22, 29, base); }
            a64_b(a, fast_epi_lbl);
        } else {
            a64_bind(a, epi_lbl);
            a64_pop_x22(a, 0);
            if need_base_restore { a64_ldr_slot(a, 22, 29, base); }
            a64_bind(a, fast_epi_lbl);
            if !frameless_leaf { a64_leave_body(a, frame_bytes, used_pins, pin_save_off, debug_info); }
            a64_ret(a);
        }
        a64_bind(a, escape);
    } else {
        a64_bind(a, epi_lbl);
        if result {
            a64_ldr64_uoff(a, 0, 22, 0);
            if need_base_restore {
                a64_ldr_slot(a, 22, 29, base);
                a64_push_x22(a, 0);
            }
        } else if need_base_restore {
            a64_unwind(a, base, a64_slots(m, ft.start2, ft.len2));
        }
        if m.tags.len > 0 || is_store { a64_mov_imm64(a, 15, 0); }
        a64_bind(a, escape);
        let epilogue = a64_here(a) * 4;
        if !frameless_leaf { a64_leave_body(a, frame_bytes, used_pins, pin_save_off, debug_info); }
        a64_ret(a);
        if debug_info {
            guest_arm_frame(debug, first, alloc, frame_bytes as i64, epilogue, a64_here(a) * 4,
                m.imported_funcs + (bi as u32), body.body_span.start as i64,
                if a.store_memory && frame_bytes > 4096 { allocated } else { 0 });
        }
    }
    a.use_local_traps = false;
    return wtype::err_ok();
}

fn a64_emit_stack_chk_small(a: A64Asm&) {
    a64_sub_rr(a, true, 9, 22, 27);
    a64_subs_imm(a, true, 31, 9, 352);
    a64_bcond(a, 3, a.traps[8]);
    a64_get_sp(a, 9);
    a64_sub_rr(a, true, 9, 27, 9);
    a64_add_imm(a, true, 9, 9, 384);
    a64_cmp_imm12_sh12(a, true, 9, 2048);
    a64_bcond(a, 8, a.traps[8]);
    a64_ret(a);
}

fn a64_definitions(a: A64Asm&, m: const wdec::Module&, func_lbls: const i64[:], debug: GuestDebug&, debug_info: bool, pgo: Pgo&,
                   store: const ArmStoreEntries&? = null, cdylib: bool = true, small: bool = false, keep_live: const u8[:] = []) -> wtype::Error {
    var dispatch: i64[>..] = [];
    dispatch.resize(m.subtypes.len, -1);
    var tail_dispatch: i64 = -1;
    var copy: i64 = -1;
    var fill: i64 = -1;
    var copy_mem0: i64 = -1;
    var fill_mem0: i64 = -1;
    var stack_chk_small: i64 = -1;
    var tail_space: u32 = 0;
    let is_store = if store { true } else { false };
    if store {
        for ins in m.insns {
            if ins.opcode == 0x12 || ins.opcode == 0x13 || ins.opcode == 0x15 {
                tail_space = store.frame - 96;
                break;
            }
        }
    }
    let recording = pgo.path.len != 0;
    let registers = !recording && !debug_info && !is_store;
    a.host_tail = registers && vs_has_host_tail(m);
    var fast: i64[>..] = [];
    fast.resize(func_lbls.len, -1);
    var guards: GuardFuncInfo[>..] = [];
    if registers {
        a64_register_entries(a, m, fast);
        native_detect_guard_funcs(m, [], guards);
    }
    var live: u8[>..] = [];
    var canon: i32[>..] = [];
    let use_dce_icf = !is_store && !recording && !debug_info;
    if use_dce_icf {
        if keep_live.len == m.bodies.len { live.append(keep_live); }
        else { x64_compute_live_decoded(m, live); }
        x64_compute_canon_decoded(m, live, canon);
    }
    for ordinal in m.bodies.len {
        let bi = pgo_body(pgo, ordinal);
        if use_dce_icf && (live[bi] == 0 || canon[bi] != (bi as i32)) { continue; }
        let ce = a64_compile_one_body(a, m, bi, func_lbls, fast, guards, dispatch, tail_dispatch,
            copy, fill, copy_mem0, fill_mem0, stack_chk_small, tail_space, registers, cdylib, small, debug, debug_info, pgo, store);
        if !wtype::err_is_ok(ce) { return ce; }
    }
    if use_dce_icf {
        for bi in 0..m.bodies.len {
            if live[bi] != 0 && canon[bi] != (bi as i32) {
                let cbi = canon[bi] as i64;
                let fidx = (m.imported_funcs as i64) + bi;
                let cfidx = (m.imported_funcs as i64) + cbi;
                a.labels[func_lbls[fidx]] = a.labels[func_lbls[cfidx]];
                if fast[fidx] >= 0 && fast[cfidx] >= 0 {
                    a.labels[fast[fidx]] = a.labels[fast[cfidx]];
                }
            }
        }
    }

    if store {
        if tail_dispatch >= 0 {
            a64_bind(a, tail_dispatch);
            arm_store_tail_dispatch(a, m, store, func_lbls);
        }
    }
    // Guest prologues save LR. Share the loops across all bulk operations.
    if copy >= 0 { a64_bind(a, copy); a64_copy(a, false, true, true); a64_ret(a); }
    if fill >= 0 { a64_bind(a, fill); a64_copy(a, true, false, true); a64_ret(a); }
    let mem0_wide = m.memories.len > 0 && m.memories[0].index_type == wtype::IndexType.I64;
    if copy_mem0 >= 0 { a64_bind(a, copy_mem0); a64_emit_bulk_mem0_helper(a, false, mem0_wide, a.traps[2]); }
    if fill_mem0 >= 0 { a64_bind(a, fill_mem0); a64_emit_bulk_mem0_helper(a, true, mem0_wide, a.traps[2]); }
    if stack_chk_small >= 0 { a64_bind(a, stack_chk_small); a64_emit_stack_chk_small(a); }
    a64_dispatch(a, m, func_lbls, dispatch, a.traps[4]);
    return wtype::err_ok();
}

const A64_PIECE_HEADER: i64 = 36;

// The pieces of a module from the parallel compiler, each in its own slot of
// `handle`, or all in `data` if there is one lane.
root struct A64ParallelBlobs {
    data: u8[>..] = [],
    ends: i64[>..] = [],
    handle: i64 = -1,
    pieces: i64 = 0,
    canon: i32[>..] = [],
    live: u8[>..] = [],
    locals: i64 = 0,
    instructions: i64 = 0,
    type_work: i64 = 0,
}

// Joins the pieces in module order. False means that one is missing.
fn a64_merge_parallel_chunks(
    a: A64Asm&,
    m: const wdec::Module&,
    func_lbls: const i64[:],
    blobs: A64ParallelBlobs&,
) -> bool {
    let total_funcs = wdec::mod_total_funcs(m);
    var fast_lbls: i64[>..] = [];
    fast_lbls.resize(total_funcs, -1);
    for bi in 0..m.bodies.len {
        let fidx = (m.imported_funcs as i64) + bi;
        let ft = m.subtypes[m.functions[bi]];
        if ft.len1 <= 8 && ft.len2 <= 1
            && a64_slots(m, ft.start1, ft.len1) == ft.len1
            && a64_slots(m, ft.start2, ft.len2) == ft.len2 {
            fast_lbls[fidx] = a64_new_label(a);
        }
    }
    let base_sym = 2 * total_funcs;
    let copy_sym = base_sym + 21;
    let fill_sym = base_sym + 22;
    let copy_mem0_sym = base_sym + 23;
    let fill_mem0_sym = base_sym + 24;
    let stack_chk_sym = base_sym + 25;
    let base_dispatch = base_sym + 26;
    var copy: i64 = -1;
    var fill: i64 = -1;
    var copy_mem0: i64 = -1;
    var fill_mem0: i64 = -1;
    var stack_chk_small: i64 = -1;
    var dispatch: i64[>..] = [];
    dispatch.resize(m.subtypes.len, -1);

    let _ = a64_code(a);
    var records: u8[>..] = [];
    for piece in 0..blobs.pieces {
        let at = a.joined.len;
        if blobs.handle > 0 { let _ = wtype::blob_take(a.joined, blobs.handle, X64_LANES + piece); }
        else { a.joined.append(blobs.data[if piece > 0 { blobs.ends[piece - 1] } else { 0 }..blobs.ends[piece]]); }
        let header = a.joined.len - A64_PIECE_HEADER;
        if header < at { return false; }
        blobs.locals += binary::u64le(a.joined, header) as i64;
        blobs.instructions += binary::u64le(a.joined, header + 8) as i64;
        blobs.type_work += binary::u64le(a.joined, header + 16) as i64;
        let nbodies = binary::u32le(a.joined, header + 24) as i64;
        let end = at + (binary::u32le(a.joined, header + 28) as i64) * 4;
        let nfixups = binary::u32le(a.joined, header + 32) as i64;
        // Only the code stays where it is.
        records.clear();
        records.append(a.joined[end..header]);
        a.joined.resize(end, 0);

        let word_base = at / 4;
        for k in 0..nbodies {
            let fidx = (m.imported_funcs as i64) + (binary::u32le(records, k * 12) as i64);
            let fast = binary::u32le(records, k * 12 + 8);
            a.labels[func_lbls[fidx]] = word_base + (binary::u32le(records, k * 12 + 4) as i64);
            if fast != 0xFFFFFFFF && fast_lbls[fidx] >= 0 { a.labels[fast_lbls[fidx]] = word_base + (fast as i64); }
        }
        for fi in 0..nfixups {
            let fp = nbodies * 12 + fi * 12;
            let rel_widx = binary::u32le(records, fp) as i64;
            let sym = binary::u32le(records, fp + 4) as i64;
            let fkind = binary::u32le(records, fp + 8) as! u8;
            var main_lbl: i64 = -1;
            if sym < total_funcs {
                main_lbl = func_lbls[sym];
            } else if sym < base_sym {
                main_lbl = fast_lbls[sym - total_funcs];
            } else if sym < base_sym + 20 {
                main_lbl = a.traps[sym - base_sym];
            } else if sym == base_sym + 20 {
                main_lbl = a.memory_trap;
            } else if sym == copy_sym {
                if copy < 0 { copy = a64_new_label(a); }
                main_lbl = copy;
            } else if sym == fill_sym {
                if fill < 0 { fill = a64_new_label(a); }
                main_lbl = fill;
            } else if sym == copy_mem0_sym {
                if copy_mem0 < 0 { copy_mem0 = a64_new_label(a); }
                main_lbl = copy_mem0;
            } else if sym == fill_mem0_sym {
                if fill_mem0 < 0 { fill_mem0 = a64_new_label(a); }
                main_lbl = fill_mem0;
            } else if sym == stack_chk_sym {
                if stack_chk_small < 0 { stack_chk_small = a64_new_label(a); }
                main_lbl = stack_chk_small;
            } else if sym == base_dispatch + m.subtypes.len {
                main_lbl = a.platform_call;
            } else {
                let ty = sym - base_dispatch;
                if dispatch[ty] < 0 { dispatch[ty] = a64_new_label(a); }
                main_lbl = dispatch[ty];
            }
            a.fixups.push(A64Fixup { word_idx: word_base + rel_widx, label: main_lbl, kind: fkind, cond: 0 });
        }
    }
    a.joined_words = a.joined.len / 4;

    // Resolve ICF aliases for identical live bodies; dead bodies remain unbound (skipped by a64_dispatch).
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
                }
            }
        }
    }

    if copy >= 0 { a64_bind(a, copy); a64_copy(a, false, true, true); a64_ret(a); }
    if fill >= 0 { a64_bind(a, fill); a64_copy(a, true, false, true); a64_ret(a); }
    let mem0_wide_p = m.memories.len > 0 && m.memories[0].index_type == wtype::IndexType.I64;
    if copy_mem0 >= 0 { a64_bind(a, copy_mem0); a64_emit_bulk_mem0_helper(a, false, mem0_wide_p, a.traps[2]); }
    if fill_mem0 >= 0 { a64_bind(a, fill_mem0); a64_emit_bulk_mem0_helper(a, true, mem0_wide_p, a.traps[2]); }
    if stack_chk_small >= 0 { a64_bind(a, stack_chk_small); a64_emit_stack_chk_small(a); }
    a64_dispatch(a, m, func_lbls, dispatch, a.traps[4]);
    return true;
}

fn a64_link_helper(a: A64Asm&, m: const wdec::Module&, funcs: const i64[:], bytes: const u8[:], numbers: bool,
    lib: wdec::Module&, labels: i64[>..]&, trap: i64, host: bool = false) -> wtype::Error {
    let features = wtype::features_all_phase3_core();
    let limits = wtype::limits_default();
    let decoded = wdec::decode_module(bytes,features,limits,lib);
    if !wtype::err_is_ok(decoded) { return decoded; }
    let valid = wval::validate_for_codegen(lib,features,limits);
    if !wtype::err_is_ok(valid) { return valid; }
    if host {
        let known = check_host_module(lib,a.macos);
        if !wtype::err_is_ok(known) { return known; }
    }
    for i in wdec::mod_total_funcs(lib) { labels.push(a64_new_label(a)); }
    var reserve: i64 = -1;
    var wide = false;
    for ex in m.exports {
        if ex.kind != wtype::ExternalKind.Func || ex.index < m.imported_funcs ||
            wdec::mod_slice(m,ex.name) != "goose.reserve" { continue; }
        let idx,_ = wdec::mod_func_type_idx(m,ex.index);
        let ty = m.subtypes[idx];
        if ty.len1 != 2 || ty.len2 != 1 { continue; }
        let k = m.val_types[ty.start1].kind;
        if (k == wtype::ValKind.I32 || k == wtype::ValKind.I64) &&
            m.val_types[ty.start1+1].kind == k && m.val_types[ty.start2].kind == k {
            reserve = funcs[ex.index];
            wide = k == wtype::ValKind.I64;
        }
    }
    var needed_f: u8[>..] = [];
    var keep_bodies: u8[>..] = [];
    if !numbers && lib.tables.len == 0 && lib.elements.len == 0 && !lib.has_start {
        let tot = wdec::mod_total_funcs(lib);
        needed_f.resize(tot, 0);
        var queue: i64[>..] = [];
        for ex in lib.exports {
            if ex.kind != wtype::ExternalKind.Func { continue; }
            let ename = wdec::mod_slice(lib, ex.name);
            if host && ex.index as! i64 == host_start(lib) && needed_f[ex.index] == 0 {
                needed_f[ex.index] = 1;
                queue.push(ex.index as i64);
            }
            for imp in m.imports {
                if (imp.kind == wdec::ImportKindTag.Func || imp.kind == wdec::ImportKindTag.ExactFunc)
                    && wdec::mod_slice(m, imp.module_span) == "env"
                    && wdec::mod_slice(m, imp.name_span) == ename {
                    if needed_f[ex.index] == 0 {
                        needed_f[ex.index] = 1;
                        queue.push(ex.index as i64);
                    }
                    break;
                }
            }
        }
        var qi: i64 = 0;
        let imp_n = lib.imported_funcs as i64;
        while qi < queue.len {
            let fi = queue[qi]; qi += 1;
            if fi < imp_n { continue; }
            let b = lib.bodies[fi - imp_n];
            for ip in b.insns_start..b.insns_start + b.insns_len {
                let ins = lib.insns[ip];
                if (ins.opcode == 0x10 || ins.opcode == 0x12 || ins.opcode == 0xD2)
                    && (ins.a as i64) < tot && needed_f[ins.a] == 0 {
                    needed_f[ins.a] = 1;
                    queue.push(ins.a as i64);
                }
            }
        }
        keep_bodies.resize(lib.bodies.len, 0);
        for bi in 0..lib.bodies.len {
            keep_bodies[bi] = needed_f[imp_n + bi];
        }
    }
    for imp,i in lib.imports {
        if needed_f.len > 0 && needed_f[i] == 0 { continue; }
        a64_bind(a,labels[i]);
        if numbers { a64_number_primitive(a,wdec::mod_slice(lib,imp.name_span),trap); }
        else if host { a64_host_primitive(a,wdec::mod_slice(lib,imp.name_span),trap); }
        else { a64_primitive(a,lib,imp,reserve,wide,trap); }
    }
    var ignored = GuestDebug {};
    var private_pgo = Pgo {};
    return a64_definitions(a,lib,labels,ignored,false,private_pgo,null,true,false,keep_bodies);
}

// Library and program targets have no ARM64 Store services for these
// proposals. Match the reference admission check even on unused types.
fn a64_gc_heap(h: wtype::HeapType) -> bool {
    let k = h.kind;
    return k == wtype::HeapKind.Any || k == wtype::HeapKind.Eq || k == wtype::HeapKind.I31 ||
        k == wtype::HeapKind.Struct || k == wtype::HeapKind.Array || k == wtype::HeapKind.None ||
        k == wtype::HeapKind.NoFunc || k == wtype::HeapKind.NoExtern || k == wtype::HeapKind.NoExn;
}

fn a64_needs_gc(m: const wdec::Module&) -> bool {
    for group in m.type_groups { if group.explicit { return true; } }
    for ty in m.subtypes {
        if ty.has_super || !ty.final_ || ty.comp_kind == wtype::CompositeKind.Struct ||
            ty.comp_kind == wtype::CompositeKind.Array { return true; }
    }
    for v in m.val_types {
        if v.kind == wtype::ValKind.Ref && a64_gc_heap(v.ref_type.heap) { return true; }
    }
    for v in m.local_types {
        if v.kind == wtype::ValKind.Ref && a64_gc_heap(v.ref_type.heap) { return true; }
    }
    for g in m.globals {
        if g.ty.value.kind == wtype::ValKind.Ref && a64_gc_heap(g.ty.value.ref_type.heap) { return true; }
    }
    for table in m.tables { if a64_gc_heap(table.ty.element.heap) { return true; } }
    for el in m.elements { if a64_gc_heap(el.ref_type.heap) { return true; } }
    for ins in m.insns {
        if (ins.opcode>>8) == 0xfb || (ins.opcode == 0xd0 && a64_gc_heap(wdec::heap_immediate(ins))) { return true; }
    }
    return false;
}

fn a64_needs_threads(m: const wdec::Module&) -> bool {
    for mt in m.memories { if mt.shared { return true; } }
    for ins in m.insns { if (ins.opcode>>8) == 0xfe { return true; } }
    return false;
}

// Conditional branches reach 1 MiB. A forward one that turns out to need more
// sets far, and a second pass branches around an unconditional one instead.
fn a64_out_of_range(a: const A64Asm&, far: bool&) -> wtype::Error {
    far = a.long_forward;
    return wtype::err_new(wtype::ErrorKind.ResourceLimit,"AArch64 relocation out of range");
}

fn compile_aarch64_elf(m: const wdec::Module&, cdylib: bool, numbers: const u8[:], process: const u8[:], pgo: Pgo&, out: u8[>..]&, debug_info: bool = false, small: bool = false,
    spectre: bool = false, platform: const u32[:] = [], compress: bool = false, blobs: A64ParallelBlobs&? = null, macos: bool = false) -> wtype::Error {
    // The parallel workers validate the bodies that they compile.
    if !blobs {
        let known = wval::require_widths(m);
        if !wtype::err_is_ok(known) { return known; }
    }
    var far = false;
    let first = compile_aarch64_pass(m,cdylib,numbers,process,pgo,out,debug_info,small,spectre,platform,compress,blobs,macos,far);
    // Bodies from the parallel compiler are already encoded.
    if !far || blobs { return first; }
    out.clear();
    pgo.next_site = 0;
    return compile_aarch64_pass(m,cdylib,numbers,process,pgo,out,debug_info,small,spectre,platform,compress,blobs,macos,far);
}

fn compile_aarch64_pass(m: const wdec::Module&, cdylib: bool, numbers: const u8[:], process: const u8[:], pgo: Pgo&, out: u8[>..]&, debug_info: bool, small: bool,
    spectre: bool, platform: const u32[:], compress: bool, blobs: A64ParallelBlobs&?, macos: bool, far: bool&) -> wtype::Error {
    let can_guards = !cdylib && (platform.len == 0 || macos) && !spectre && m.imported_memories == 0
        && m.memories.len > 0 && !m.memories[0].shared && m.memories[0].page_size_log2 == 16;
    let implicit_g32 = can_guards && m.memories[0].index_type == wtype::IndexType.I32;
    let implicit_g64 = can_guards && m.memories[0].index_type == wtype::IndexType.I64;
    var a = A64Asm { spectre: spectre, implicit_guards32: implicit_g32, implicit_guards64: implicit_g64, compress: compress, macos: macos, long_forward: far, .. };
    if platform.len != 0 {
        a.platform_call = a64_new_label(a);
        a64_bind(a,a.platform_call);
        a.words.append(platform);
    }
    if !cdylib { a.extra_base = 8192; }
    if !cdylib && a64_has_workers(m,process) {
        a.worker = a64_new_label(a);
        a.worker_exit = a64_new_label(a);
    }
    if cdylib { a.profile_base = 72; } // after LIB_DEPTH, before the views
    let total_funcs: i64 = wdec::mod_total_funcs(m);
    var func_lbls: i64[>..] = [];
    for _ in 0..total_funcs { func_lbls.push(a64_new_label(a)); }
    let trap_lbl = a64_new_label(a);
    let entry_lbl = a64_new_label(a);

    let landing = a64_new_label(a);
    if cdylib {
        for i in a.traps.len {
            let code = a64_new_label(a);
            a.traps[i] = code;
            a64_bind(a,code);
            a64_mov_imm64(a,16,i as u64);
            a64_b(a,landing);
        }
        a.memory_trap = a.traps[2];
        a64_bind(a,trap_lbl);
        a64_b(a,a.traps[1]);
    } else {
        // Match the separate Linux signal diagnostic only where the
        // reference standalone emitter uses memory32 guard pages.
        let finish = a64_new_label(a);
        let write = a64_new_label(a);
        for i in a.traps.len {
            if (i >= 1 && i <= 8) || i == 11 {
                a.traps[i] = a64_message(a,LIBRARY_TRAPS[i-1],write);
            } else { a.traps[i] = trap_lbl; }
        }
        a.memory_trap = a.traps[2];
        if !spectre && m.memories.len != 0 && m.memories[0].index_type == wtype::IndexType.I32 &&
            m.memories[0].page_size_log2 == 16 {
            a.memory_trap = a64_message(a,"out of bounds memory access",write);
        }
        a64_bind(a,write);
        a64_write_fd(a,2,finish);
        a64_bind(a,finish);
        a64_mov_imm64(a,0,1);
        a64_exit(a);
        a64_brk(a);
        a64_bind(a,trap_lbl);
        a64_mov_imm64(a,0,3);
        a64_exit(a);
        a64_brk(a);
    }

    if m.imported_funcs != (m.imports.len as u32) || m.memories.len > 65 || m.globals.len > 4096 {
        return wtype::err_new(wtype::ErrorKind.Link,"unsupported AArch64 instance layout");
    }
    var roles: u8[>..] = [];
    if cdylib {
        let views = library_views(m,roles);
        if !wtype::err_is_ok(views) { return views; }
    }
    // Validate host view declarations before checking target features.
    if a64_needs_gc(m) {
        return wtype::err_new(wtype::ErrorKind.Link,"aarch64: Wasm GC is only supported for StoreCdylib target");
    }
    if a64_needs_threads(m) {
        return wtype::err_new(wtype::ErrorKind.Link,"aarch64: Wasm Threads / shared memory is only supported for StoreCdylib target");
    }
    let wide = m.memories.len > 0 && m.memories[0].index_type == wtype::IndexType.I64;
    var lib = wdec::Module {};
    var labels: i64[>..] = [];
    var num = wdec::Module {};
    var num_labels: i64[>..] = [];
    var extra = wdec::Module {};
    var extra_labels: i64[>..] = [];
    var host_ready: i64 = -1;
    if !cdylib && HOST_MODULE.len > 0 {
        let linked = a64_link_helper(a,m,func_lbls,HOST_MODULE,false,extra,extra_labels,trap_lbl,true);
        if !wtype::err_is_ok(linked) { return linked; }
        if host_start(extra) >= 0 {
            host_ready = a64_new_label(a);
            a64_bind(a,host_ready);
            a64_host_start(a,extra_labels[host_start(extra)]);
        }
    }
    for imp in m.imports {
        if cdylib { break; }
        let group = wdec::mod_slice(m,imp.module_span);
        if number_import(group,wdec::mod_slice(m,imp.name_span)) {
            if num_labels.len > 0 { continue; }
            let linked = a64_link_helper(a,m,func_lbls,numbers,true,num,num_labels,trap_lbl);
            if !wtype::err_is_ok(linked) { return linked; }
        } else if group == "env" && labels.len == 0 && !host_import(wdec::mod_slice(m,imp.name_span)) {
            let linked = a64_link_helper(a,m,func_lbls,process,false,lib,labels,trap_lbl);
            if !wtype::err_is_ok(linked) { return linked; }
        }
    }
    for imp,i in m.imports {
        a64_bind(a,func_lbls[i]);
        if cdylib {
            if !a64_callback(a,m,imp,i as u32,a.traps[19],roles) {
                return wtype::err_new(wtype::ErrorKind.Link,"unsupported AArch64 callback signature");
            }
            continue;
        }
        if num_labels.len > 0 && number_import(wdec::mod_slice(m,imp.module_span),wdec::mod_slice(m,imp.name_span)) &&
            a64_number_call(a,m,imp,num,num_labels,trap_lbl) { continue; }
        if extra_labels.len > 0 && wdec::mod_slice(m,imp.module_span) == "env" && host_import(wdec::mod_slice(m,imp.name_span)) &&
            a64_process_call(a,m,imp,extra,extra_labels,trap_lbl,true) { continue; }
        if extra_labels.len > 0 && wdec::mod_slice(m,imp.module_span) == "env" && host_import(wdec::mod_slice(m,imp.name_span)) {
            return wtype::err_new(wtype::ErrorKind.Link,"the program and the --host module declare a function differently");
        }
        if labels.len > 0 && wdec::mod_slice(m,imp.module_span) == "env" &&
            a64_process_call(a,m,imp,lib,labels,trap_lbl) { continue; }
        if !a64_host_import(a,m,imp,wide,trap_lbl) {
            return wtype::err_new(wtype::ErrorKind.Link,"unsupported AArch64 host import");
        }
    }

    var debug = GuestDebug {};
    if blobs {
        if !a64_merge_parallel_chunks(a, m, func_lbls, blobs) {
            return wtype::err_new(wtype::ErrorKind.ResourceLimit,"a piece of the module is missing");
        }
    } else {
        var opt_m = wdec::Module {};
        let use_opt = !debug_info && !spectre && pgo.path.len == 0 && pgo.preferred.len == 0 && pgo.order.len == 0
            && x64_optimize_module(m, opt_m, cdylib, small);
        let emitted = if use_opt {
            a64_definitions(a, opt_m, func_lbls, debug, debug_info, pgo, null, cdylib, small)
        } else {
            a64_definitions(a, m, func_lbls, debug, debug_info, pgo, null, cdylib, small)
        };
        if !wtype::err_is_ok(emitted) { return emitted; }
    }
    if cdylib {
        var sym_names: u8[>..] = [];
        var syms: ElfSym[>..] = [];
        if !a64_library(a,m,func_lbls,landing,roles,sym_names,syms,pgo) {
            return wtype::err_new(wtype::ErrorKind.Link,"unsupported AArch64 library layout");
        }
        let frame = guest_frames(debug,a.rodata);
        if !a64_patch(a,false,0,ELF_ARM_GAP) { return a64_out_of_range(a,far); }
        emit_cdylib_elf64(EM_AARCH64, a64_code(a), a.rodata, sym_names, syms, out,false,debug.defs,frame,small);
        return wtype::err_ok();
    }

    // Standalone Linux AArch64 _start
    let context: u64 = if extra_labels.len > 0 { 16384 } else { 8192+24*(m.memories.len as u64) };
    a64_bind(a, entry_lbl);
    a64_get_sp(a,25);
    if a.worker >= 0 {
        let common = a64_new_label(a);
        let fatal = a64_new_label(a);
        let options = a64_new_label(a);
        let ready = a64_new_label(a);
        a64_mov_imm64(a,9,0);
        a64_b(a,common);
        a64_worker_enter(a,common);
        a64_bind(a,fatal);
        a64_mov_imm64(a,0,3);
        a64_syscall(a,94);
        a64_bind(a,common);
        a64_map(a,context,fatal);
        a64_mov_rr(a,true,26,0);
        a64_worker_context(a,options);
        a64_b(a,ready);
        a64_bind(a,options);
        a64_options(a);
        a64_bind(a,ready);
    } else {
        a64_map(a,context,trap_lbl);
        a64_mov_rr(a,true,26,0);
        a64_options(a);
    }
    if (labels.len > 0 && !a64_private_init(a,lib,32,ARM_GLOBALS,trap_lbl)) ||
        (num_labels.len > 0 && !a64_private_init(a,num,ARM_NUM_CTX,4096,trap_lbl)) ||
        (extra_labels.len > 0 && !a64_private_init(a,extra,ARM_HOST_CTX,ARM_HOST_CTX+64,trap_lbl)) {
        return wtype::err_new(wtype::ErrorKind.Link,"unsupported AArch64 process layout");
    }
    if pgo.path.len != 0 { a64_profile_init(a,pgo,trap_lbl); }
    if !a64_tables(a,m,trap_lbl,false) || !a64_start(a,m,func_lbls,trap_lbl,host_ready) {
        return wtype::err_new(wtype::ErrorKind.Link,"unsupported AArch64 memory or entry point");
    }
    if pgo.path.len != 0 { a64_profile_finish(a,pgo,26); }
    if a.worker >= 0 {
        let tail: u64 = if a.implicit_guards64 { A64_MEM64_GUARD_TAIL } else { 0 };
        a64_worker_memory(a,tail);
        a64_exit(a);
        a64_brk(a);
        var slots: u32[..2] = [];
        if labels.len > 0 { slots.push(32); }
        if num_labels.len > 0 { slots.push(ARM_NUM_CTX); }
        let stack = a64_native_stack(a);
        a64_worker_leave(a,stack,stack+16777216+native_state_bytes(m),context,slots[..],tail);
    } else {
        a64_syscall(a,94);
        a64_brk(a);
    }
    let frame = guest_frames(debug,a.rodata);
    let flat_tool = platform.len != 0;
    let payload = a64_here(a)*4 + a.rodata.len;
    let try_compress = compress && !flat_tool && !debug_info && frame < 0 && a.tls_table < 0
        && (a64_here(a)*4 >= 8192 || (payload >= 1536 && payload <= 65536));
    if try_compress {
        let c_code_vaddr: u64 = 0x410000;
        let code_len: u64 = (a64_here(a) * 4) as u64;
        let c_ro_vaddr = align_up(c_code_vaddr + code_len + 64, 65536);
        let c_gap = (c_ro_vaddr - c_code_vaddr) - align_up(code_len, 4096);
        var saved_ro: u32[>..] = [];
        for i in a.ro_refs.len / 2 {
            let w = a.ro_refs[i * 2];
            saved_ro.push(a64_word(a, w));
            saved_ro.push(a64_word(a, w + 1));
        }
        if a64_patch(a, false, 0, c_gap) {
            var c_bytes: u8[>..] = [];
            c_bytes.append(a.joined);
            c_bytes.append(bytes_of(a.words[..]));
            if a64_emit_compressed_elf64(c_bytes, a.rodata, (a.labels[entry_lbl] * 4) as u64, c_code_vaddr, c_ro_vaddr, out, small) {
                return wtype::err_ok();
            }
            for i in a.ro_refs.len / 2 {
                let w = a.ro_refs[i * 2];
                a64_set_word(a, w, saved_ro[i * 2]);
                a64_set_word(a, w + 1, saved_ro[i * 2 + 1]);
            }
        } else {
            return a64_out_of_range(a,far);
        }
    }
    let gap: u64 = if flat_tool { 0 } else { ELF_ARM_GAP };
    let pack = !flat_tool && a.tls_table < 0;
    if a.tls_table >= 0 { a.ro_refs[a.tls_table] = (align_up(a.rodata.len as u64,4096)+gap) as i64; }
    let ro = static_ro_offset((a64_here(a)*4) as u64,a.rodata.len as u64,pack);
    if !a64_patch(a,ro == ELF_PACKED_RO,0,gap) { return a64_out_of_range(a,far); }
    let _ = emit_static_elf64(EM_AARCH64, a64_code(a), a.rodata, (a.labels[entry_lbl] * 4) as u64, out,debug.defs,frame,pack,0,a.tls_table >= 0,flat_tool);
    return wtype::err_ok();
}

fn a64_message(a: A64Asm&, message: const u8[:], write: i64) -> i64 {
    let label = a64_new_label(a);
    a64_bind(a,label);
    a64_rodata(a,1,message);
    a.rodata.push('\n');
    a64_mov_imm64(a,2,(message.len+1) as u64);
    a64_b(a,write);
    return label;
}
