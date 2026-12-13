namespace waot;

import std;
import binary;
import types.error;
import types.types;
import decode.module;
import aot.elf;

// Pure-Goose ARMv8-A (AArch64) instruction encoder & ELF64 (ET_EXEC / ET_DYN ABI 8) backend.
// Register conventions:
//   X19 = memory 0 base pointer
//   X20 = memory 0 byte length
//   X21 = globals base pointer
//   X22 = Wasm operand stack pointer (grows downward in 8-byte slots; X22 points to top slot)
//   X29 = frame pointer (locals at [X29 - 8*(i+1)])
//   X30 = link register

struct A64Fixup {
    word_idx: i64 = 0,
    label: i64 = 0,
    kind: u8 = 0, // 0=B imm26, 1=BL imm26, 2=B.cond imm19
    cond: u8 = 0,
}

root struct A64Asm {
    words: u32[>..] = [],
    rodata: u8[>..] = [],
    labels: i64[>..] = [],
    fixups: A64Fixup[>..] = [],
}

fn a64_new_label(a: A64Asm&) -> i64 {
    let id = a.labels.len;
    a.labels.push(-1);
    return id;
}

fn a64_bind(a: A64Asm&, lbl: i64) {
    a.labels[lbl] = a.words.len;
}

fn a64_emit(a: A64Asm&, w: u32) { a.words.push(w); }

fn a64_ret(a: A64Asm&) { a64_emit(a, 0xD65F03C0); }
fn a64_nop(a: A64Asm&) { a64_emit(a, 0xD503201F); }
fn a64_svc0(a: A64Asm&) { a64_emit(a, 0xD4000001); }
fn a64_brk(a: A64Asm&) { a64_emit(a, 0xD4200000); }

fn a64_movz(a: A64Asm&, sf64: bool, rd: u32, imm16: u32, hw: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x52800000 | ((hw & 3) << 21) | ((imm16 & 0xFFFF) << 5) | (rd & 31));
}

fn a64_movk(a: A64Asm&, sf64: bool, rd: u32, imm16: u32, hw: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x72800000 | ((hw & 3) << 21) | ((imm16 & 0xFFFF) << 5) | (rd & 31));
}

fn a64_mov_imm64(a: A64Asm&, rd: u32, v: u64) {
    a64_movz(a, true, rd, (v & 0xFFFF) as u32, 0);
    if ((v >> 16) & 0xFFFF) != 0 { a64_movk(a, true, rd, ((v >> 16) & 0xFFFF) as u32, 1); }
    if ((v >> 32) & 0xFFFF) != 0 { a64_movk(a, true, rd, ((v >> 32) & 0xFFFF) as u32, 2); }
    if ((v >> 48) & 0xFFFF) != 0 { a64_movk(a, true, rd, ((v >> 48) & 0xFFFF) as u32, 3); }
}

fn a64_mov_rr(a: A64Asm&, sf64: bool, rd: u32, rm: u32) {
    // ORR Rd, XZR/WZR, Rm
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x2A0003E0 | ((rm & 31) << 16) | (rd & 31));
}

fn a64_add_rr(a: A64Asm&, sf64: bool, rd: u32, rn: u32, rm: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x0B000000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_sub_rr(a: A64Asm&, sf64: bool, rd: u32, rn: u32, rm: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x4B000000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_subs_rr(a: A64Asm&, sf64: bool, rd: u32, rn: u32, rm: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x6B000000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_add_imm(a: A64Asm&, sf64: bool, rd: u32, rn: u32, imm12: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x11000000 | ((imm12 & 0xFFF) << 10) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_sub_imm(a: A64Asm&, sf64: bool, rd: u32, rn: u32, imm12: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x51000000 | ((imm12 & 0xFFF) << 10) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_mul(a: A64Asm&, sf64: bool, rd: u32, rn: u32, rm: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x1B007C00 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_sdiv(a: A64Asm&, sf64: bool, rd: u32, rn: u32, rm: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x1AC00C00 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_udiv(a: A64Asm&, sf64: bool, rd: u32, rn: u32, rm: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x1AC00800 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_and(a: A64Asm&, sf64: bool, rd: u32, rn: u32, rm: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x0A000000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_orr(a: A64Asm&, sf64: bool, rd: u32, rn: u32, rm: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x2A000000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_eor(a: A64Asm&, sf64: bool, rd: u32, rn: u32, rm: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x4A000000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_lslv(a: A64Asm&, sf64: bool, rd: u32, rn: u32, rm: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x1AC02000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_lsrv(a: A64Asm&, sf64: bool, rd: u32, rn: u32, rm: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x1AC02400 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_asrv(a: A64Asm&, sf64: bool, rd: u32, rn: u32, rm: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x1AC02800 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_rorv(a: A64Asm&, sf64: bool, rd: u32, rn: u32, rm: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x1AC02C00 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_cset(a: A64Asm&, rd: u32, cond: u32) {
    let inv = cond ^ 1;
    a64_emit(a, 0x1A9F07E0 | ((inv & 15) << 12) | (rd & 31));
}

fn a64_ldr64_uoff(a: A64Asm&, rt: u32, rn: u32, off_bytes: u32) {
    let imm12 = (off_bytes >> 3) & 0xFFF;
    a64_emit(a, 0xF9400000 | (imm12 << 10) | ((rn & 31) << 5) | (rt & 31));
}

fn a64_str64_uoff(a: A64Asm&, rt: u32, rn: u32, off_bytes: u32) {
    let imm12 = (off_bytes >> 3) & 0xFFF;
    a64_emit(a, 0xF9000000 | (imm12 << 10) | ((rn & 31) << 5) | (rt & 31));
}

fn a64_push_x22(a: A64Asm&, rt: u32) {
    // STR Rt, [X22, #-8]! (pre-index)
    a64_emit(a, 0xF81F8EC0 | (rt & 31));
}

fn a64_pop_x22(a: A64Asm&, rt: u32) {
    // LDR Rt, [X22], #8 (post-index)
    a64_emit(a, 0xF84086C0 | (rt & 31));
}

fn a64_b(a: A64Asm&, lbl: i64) {
    a.fixups.push(A64Fixup { word_idx: a.words.len, label: lbl, kind: 0, cond: 0 });
    a64_emit(a, 0x14000000);
}

fn a64_bl(a: A64Asm&, lbl: i64) {
    a.fixups.push(A64Fixup { word_idx: a.words.len, label: lbl, kind: 1, cond: 0 });
    a64_emit(a, 0x94000000);
}

fn a64_bcond(a: A64Asm&, cond: u8, lbl: i64) {
    a.fixups.push(A64Fixup { word_idx: a.words.len, label: lbl, kind: 2, cond: cond });
    let c32: u32 = cond;
    a64_emit(a, 0x54000000 | c32);
}

fn a64_patch(a: A64Asm&) {
    for fx in a.fixups {
        let diff = (a.labels[fx.label] - fx.word_idx) as! i32;
        if fx.kind == 0 {
            a.words[fx.word_idx] = 0x14000000 | ((diff as! u32) & 0x03FFFFFF);
        } else if fx.kind == 1 {
            a.words[fx.word_idx] = 0x94000000 | ((diff as! u32) & 0x03FFFFFF);
        } else {
            a.words[fx.word_idx] = 0x54000000 | (((diff as! u32) & 0x7FFFF) << 5) | fx.cond;
        }
    }
}

fn compile_aarch64_elf(m: const wdec::Module&, cdylib: bool, out: u8[>..]&) -> wtype::Error {
    var a = A64Asm {};
    let total_funcs: i64 = wdec::mod_total_funcs(m);
    var func_lbls: i64[>..] = [];
    for _ in 0..total_funcs { func_lbls.push(a64_new_label(a)); }
    let trap_lbl = a64_new_label(a);
    let entry_lbl = a64_new_label(a);

    // Trap stub: exit_group(3) (AArch64 syscall 94)
    a64_bind(a, trap_lbl);
    a64_mov_imm64(a, 0, 3);
    a64_mov_imm64(a, 8, 94);
    a64_svc0(a);
    a64_brk(a);

    // Bind import stubs
    for i in 0..(m.imported_funcs as i64) {
        a64_bind(a, func_lbls[i]);
        a64_ret(a);
    }

    // Compile defined functions
    for bi in m.bodies.len {
        let tidx = m.functions[bi];
        let ft = m.subtypes[tidx];
        let body = m.bodies[bi];
        let total_locs = ft.len1 + body.locals_len;
        let frame_bytes: u32 = (((total_locs + 2) * 8 + 15) & ~15) as u32;

        a64_bind(a, func_lbls[(m.imported_funcs as i64) + bi]);
        // Save X29, X30 and allocate locals on SP
        a64_sub_imm(a, true, 31, 31, frame_bytes);
        a64_str64_uoff(a, 29, 31, 0);
        a64_str64_uoff(a, 30, 31, 8);
        a64_mov_rr(a, true, 29, 31);

        // Pop params from X22 stack (in reverse order) into [SP + 16 + 8*i]
        var p = ft.len1 - 1;
        while p >= 0 {
            a64_pop_x22(a, 0);
            a64_str64_uoff(a, 0, 29, (16 + p * 8) as u32);
            p -= 1;
        }
        // Zero declared locals
        for li in ft.len1..total_locs {
            a64_str64_uoff(a, 31, 29, (16 + li * 8) as u32); // Wait: XZR is 31 in STR rt!
        }

        let epi_lbl = a64_new_label(a);
        var blk_starts: i64[>..<] = [];
        var blk_ends: i64[>..<] = [];
        var blk_elses: i64[>..<] = [];
        var blk_loops: bool[>..<] = [];
        blk_starts.push(func_lbls[(m.imported_funcs as i64) + bi]);
        blk_ends.push(epi_lbl);
        blk_elses.push(-1);
        blk_loops.push(false);

        for ip in body.insns_start..body.insns_start + body.insns_len {
            let ins = m.insns[ip];
            let op = ins.opcode;
            if op == 0x00 { a64_b(a, trap_lbl); }
            else if op == 0x01 { a64_nop(a); }
            else if op == 0x02 || op == 0x03 {
                let sl = a64_new_label(a);
                let el = a64_new_label(a);
                a64_bind(a, sl);
                blk_starts.push(sl); blk_ends.push(el); blk_elses.push(-1); blk_loops.push(op == 0x03);
            } else if op == 0x04 {
                let el = a64_new_label(a);
                let els = a64_new_label(a);
                a64_pop_x22(a, 0);
                a64_subs_rr(a, false, 31, 0, 31);
                a64_bcond(a, 0, els); // EQ (zero)
                blk_starts.push(-1); blk_ends.push(el); blk_elses.push(els); blk_loops.push(false);
            } else if op == 0x05 {
                let idx = blk_ends.len - 1;
                a64_b(a, blk_ends[idx]);
                a64_bind(a, blk_elses[idx]);
                blk_elses[idx] = -1;
            } else if op == 0x0B {
                let _ = blk_starts.pop();
                let el = blk_ends.pop();
                let els = blk_elses.pop();
                let _ = blk_loops.pop();
                if els >= 0 { a64_bind(a, els); }
                if blk_ends.len > 0 { a64_bind(a, el); }
            } else if op == 0x0C || op == 0x0D {
                let tid = blk_ends.len - 1 - (ins.a as i64);
                let tgt = if blk_loops[tid] { blk_starts[tid] } else { blk_ends[tid] };
                if op == 0x0C { a64_b(a, tgt); }
                else {
                    a64_pop_x22(a, 0);
                    a64_subs_rr(a, false, 31, 0, 31);
                    a64_bcond(a, 1, tgt); // NE
                }
            } else if op == 0x0F { a64_b(a, epi_lbl); }
            else if op == 0x10 || op == 0x12 {
                a64_bl(a, func_lbls[ins.a]);
                if op == 0x12 { a64_b(a, epi_lbl); }
            } else if op == 0x1A { a64_pop_x22(a, 0); }
            else if op == 0x20 {
                a64_ldr64_uoff(a, 0, 29, (16 + (ins.a as i64) * 8) as u32);
                a64_push_x22(a, 0);
            } else if op == 0x21 {
                a64_pop_x22(a, 0);
                a64_str64_uoff(a, 0, 29, (16 + (ins.a as i64) * 8) as u32);
            } else if op == 0x22 {
                a64_ldr64_uoff(a, 0, 22, 0);
                a64_str64_uoff(a, 0, 29, (16 + (ins.a as i64) * 8) as u32);
            } else if op == 0x23 {
                a64_ldr64_uoff(a, 0, 21, ((ins.a as i64) * 8) as u32);
                a64_push_x22(a, 0);
            } else if op == 0x24 {
                a64_pop_x22(a, 0);
                a64_str64_uoff(a, 0, 21, ((ins.a as i64) * 8) as u32);
            } else if op == 0x41 || op == 0x43 {
                a64_mov_imm64(a, 0, ins.a);
                a64_push_x22(a, 0);
            } else if op == 0x42 || op == 0x44 {
                a64_mov_imm64(a, 0, ins.u64_val);
                a64_push_x22(a, 0);
            } else if op == 0x45 || op == 0x50 {
                a64_pop_x22(a, 0);
                a64_subs_rr(a, op == 0x50, 31, 0, 31);
                a64_cset(a, 0, 0);
                a64_push_x22(a, 0);
            } else if (op >= 0x46 && op <= 0x4F) || (op >= 0x51 && op <= 0x5A) {
                let w64 = op >= 0x51;
                let k = if w64 { op - 0x51 } else { op - 0x46 };
                a64_pop_x22(a, 1);
                a64_pop_x22(a, 0);
                a64_subs_rr(a, w64, 31, 0, 1);
                var cond: u32 = 0; // EQ
                if k == 0 { cond = 0; } else if k == 1 { cond = 1; }
                else if k == 2 { cond = 11; } else if k == 3 { cond = 3; }
                else if k == 4 { cond = 12; } else if k == 5 { cond = 8; }
                else if k == 6 { cond = 13; } else if k == 7 { cond = 9; }
                else if k == 8 { cond = 10; } else { cond = 2; }
                a64_cset(a, 0, cond);
                a64_push_x22(a, 0);
            } else if (op >= 0x6A && op <= 0x78) || (op >= 0x7C && op <= 0x8A) {
                let w64 = op >= 0x7C;
                let k = if w64 { op - 0x7C } else { op - 0x6A };
                a64_pop_x22(a, 1);
                a64_pop_x22(a, 0);
                if k == 0 { a64_add_rr(a, w64, 0, 0, 1); }
                else if k == 1 { a64_sub_rr(a, w64, 0, 0, 1); }
                else if k == 2 { a64_mul(a, w64, 0, 0, 1); }
                else if k == 3 { a64_sdiv(a, w64, 0, 0, 1); }
                else if k == 4 { a64_udiv(a, w64, 0, 0, 1); }
                else if k == 7 { a64_and(a, w64, 0, 0, 1); }
                else if k == 8 { a64_orr(a, w64, 0, 0, 1); }
                else if k == 9 { a64_eor(a, w64, 0, 0, 1); }
                else if k == 10 { a64_lslv(a, w64, 0, 0, 1); }
                else if k == 11 { a64_asrv(a, w64, 0, 0, 1); }
                else if k == 12 { a64_lsrv(a, w64, 0, 0, 1); }
                else { a64_rorv(a, w64, 0, 0, 1); }
                a64_push_x22(a, 0);
            }
        }

        a64_bind(a, epi_lbl);
        a64_ldr64_uoff(a, 29, 31, 0);
        a64_ldr64_uoff(a, 30, 31, 8);
        a64_add_imm(a, true, 31, 31, frame_bytes);
        a64_ret(a);
    }

    if cdylib {
        var sym_names: u8[>..] = [];
        var syms: ElfSym[>..] = [];
        let abi_off = (a.words.len * 4) as u64;
        a64_mov_imm64(a, 0, 8);
        a64_ret(a);
        let ns0 = sym_names.len;
        sym_names.append("wtime_aot_abi_version");
        syms.push(ElfSym { name_start: ns0, name_len: 21, code_off: abi_off, size: ((a.words.len * 4) as u64) - abi_off });
        for ex in m.exports {
            if ex.kind == wtype::ExternalKind.Func {
                let foff = (a.words.len * 4) as u64;
                a64_b(a, func_lbls[ex.index]);
                let nm = wdec::mod_slice(m, ex.name);
                let nstart = sym_names.len;
                sym_names.append(nm);
                syms.push(ElfSym { name_start: nstart, name_len: nm.len, code_off: foff, size: 4 });
            }
        }
        a64_patch(a);
        var code_bytes: u8[>..] = [];
        for w in a.words { binary::write_u32le(code_bytes, w); }
        emit_cdylib_elf64(EM_AARCH64, code_bytes, a.rodata, sym_names, syms, out);
        return wtype::err_ok();
    }

    // Standalone Linux AArch64 _start
    a64_bind(a, entry_lbl);
    // Reserve operand stack on SP
    a64_mov_rr(a, true, 22, 31);
    a64_sub_imm(a, true, 31, 31, 2048);
    if m.has_start { a64_bl(a, func_lbls[m.start_func]); }
    a64_mov_imm64(a, 0, 0);
    a64_mov_imm64(a, 8, 94); // SYS_exit_group on AArch64
    a64_svc0(a);
    a64_brk(a);

    a64_patch(a);
    var code_bytes: u8[>..] = [];
    for w in a.words { binary::write_u32le(code_bytes, w); }
    let _ = emit_static_elf64(EM_AARCH64, code_bytes, a.rodata, (a.labels[entry_lbl] * 4) as u64, out);
    return wtype::err_ok();
}
