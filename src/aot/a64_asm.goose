namespace waot;

import std;
import binary;
import aot.elf;

// Pure-Goose ARMv8-A (AArch64) instruction encoder & ELF64 (ET_EXEC / ET_DYN ABI 8) backend.
// Register conventions:
//   X19 = memory 0 base pointer
//   X20 = memory 0 byte length
//   X21 = globals base pointer
//   X22 = Wasm operand stack pointer (grows downward in 8-byte slots; X22 points to top slot)
//   X23 = memory reservation, X24 = table descriptors
//   X25 = Linux entry stack, X26 = private host context
//   X27 = lower bound of the operand stack
//   X29 = frame pointer (locals at [X29 + 16 + 8*i])
//   X30 = link register

// Library Protocol v1. The first page in the mapping belongs to the
// handle. Guest frames descend from X27 and operands descend from X21.
// Neither stack aliases the host stack or linear memory.
let LIB_MEMORY: u32 = 0;
let LIB_LENGTH: u32 = 8;
let LIB_CAPACITY: u32 = 16;
let LIB_TABLES: u32 = 24;
let LIB_USER: u32 = 32;
let LIB_CALLBACK: u32 = 40;
let LIB_STATE: u32 = 48; // 0 idle, 1 guest, 2 host callback
let LIB_LIMIT: u32 = 56;
let LIB_DEPTH: u32 = 64;
let LIB_GUEST_TOP: u64 = 4096+8388608;
let LIB_GLOBALS: u64 = LIB_GUEST_TOP+16777216;

struct A64Fixup {
    word_idx: i64 = 0,
    label: i64 = 0,
    kind: u8 = 0, // 0=B imm26, 1=BL imm26, 2=B.cond imm19, 3=CBZ/CBNZ imm19, 4=ADR imm21
    cond: u8 = 0,
}

root struct A64Asm {
    platform_call: i64 = -1,
    worker: i64 = -1, // entry of a worker thread, see a64_threads.goose
    worker_exit: i64 = -1,
    tls_table: i64 = -1,
    spectre: bool = false,
    implicit_guards32: bool = false,
    implicit_guards64: bool = false,
    compress: bool = false,
    macos: bool = false, // a guest program for macOS, unlike the private Mac tools
    // A function can tail-call the host, so its callers must not keep locals
    // in X11 to X14.
    host_tail: bool = false,
    use_local_traps: bool = false,
    local_trap_words: i64[21] = [-1; 21],
    store_memory: bool = false,
    long_forward: bool = false,
    long_traps_end: i64 = 0,
    streaming: bool = false,
    store_elements: i64[>..] = [],
    store_mapped: bool = false,
    store_trace_only: bool = false,
    store_maps: u8[>..] = [],
    store_roots: u32[>..] = [],
    store_locals: u32[>..] = [],
    store_operands: u32[>..] = [],
    store_map_failed: bool = false,
    store_drop_base: u32 = 0,
    segment_offsets: i64[>..] = [],
    extra_base: u32 = 80,
    profile_base: u32 = 976,
    memory_trap: i64 = -1,
    traps: i64[20] = [0; 20],
    // Everything up to the bodies of the parallel compiler as bytes, in `joined`
    // from word 0 to `joined_words`. The words after that are in `words`.
    joined: u8[>..] = [],
    joined_words: i64 = 0,
    words: u32[>..] = [],
    rodata: u8[>..] = [],
    ro_refs: i64[>..] = [],
    labels: i64[>..] = [],
    fixups: A64Fixup[>..] = [],
}

fn a64_new_label(a: A64Asm&) -> i64 {
    let id = a.labels.len;
    a.labels.push(-1);
    return id;
}

fn a64_bind(a: A64Asm&, lbl: i64) {
    a.labels[lbl] = a64_here(a);
}

// The index of the next word.
inline fn a64_here(a: const A64Asm&) -> i64 { return a.joined_words + a.words.len; }

fn a64_word(a: const A64Asm&, at: i64) -> u32 {
    return if at < a.joined_words { binary::u32le(a.joined, at * 4) } else { a.words[at - a.joined_words] };
}

fn a64_set_word(a: A64Asm&, at: i64, word: u32) {
    if at >= a.joined_words { a.words[at - a.joined_words] = word; return; }
    let bytes = a.joined[at * 4..];
    assert(bytes.len >= 4);
    bytes[0] = word as! u8;
    bytes[1] = (word >> 8) as! u8;
    bytes[2] = (word >> 16) as! u8;
    bytes[3] = (word >> 24) as! u8;
}

// All of the code. Nothing can be added after this.
fn a64_code(a: A64Asm&) -> const u8[:] {
    a.joined.append(bytes_of(a.words[..]));
    a.joined_words += a.words.len;
    a.words.clear();
    return a.joined[..];
}

fn a64_emit(a: A64Asm&, w: u32) { a.words.push(w); }

fn a64_ret(a: A64Asm&) { a64_emit(a, 0xD65F03C0); }
fn a64_nop(a: A64Asm&) { a64_emit(a, 0xD503201F); }
fn a64_svc0(a: A64Asm&) {
    if a.platform_call < 0 { a64_emit(a,0xd4000001); return; }
    a64_emit(a,0xf81f0ffe); // str x30,[sp,#-16]!
    a64_bl(a,a.platform_call);
    a64_emit(a,0xf84107fe); // ldr x30,[sp],#16
}
fn a64_brk(a: A64Asm&) { a64_emit(a, 0xD4200000); }

fn a64_movz(a: A64Asm&, sf64: bool, rd: u32, imm16: u32, hw: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x52800000 | ((hw & 3) << 21) | ((imm16 & 0xFFFF) << 5) | (rd & 31));
}

fn a64_movk(a: A64Asm&, sf64: bool, rd: u32, imm16: u32, hw: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x72800000 | ((hw & 3) << 21) | ((imm16 & 0xFFFF) << 5) | (rd & 31));
}

fn a64_movn(a: A64Asm&, sf64: bool, rd: u32, imm16: u32, hw: u32) {
    let sf: u32 = if sf64 { 0x80000000 } else { 0 };
    a64_emit(a, sf | 0x12800000 | ((hw & 3) << 21) | ((imm16 & 0xFFFF) << 5) | (rd & 31));
}

fn a64_mov_imm64(a: A64Asm&, rd: u32, v: u64) {
    if v == 0 {
        a64_movz(a, false, rd, 0, 0);
        return;
    }
    if v <= 0xFFFFFFFF {
        let v32 = v as! u32;
        let inv32 = ~v32;
        if inv32 <= 0xFFFF {
            a64_movn(a, false, rd, inv32, 0);
            return;
        }
        if (inv32 & 0xFFFF) == 0 {
            a64_movn(a, false, rd, inv32 >> 16, 1);
            return;
        }
        let lo = v32 & 0xFFFF;
        let hi = (v32 >> 16) & 0xFFFF;
        if lo == 0 {
            a64_movz(a, false, rd, hi, 1);
        } else {
            a64_movz(a, false, rd, lo, 0);
            if hi != 0 { a64_movk(a, false, rd, hi, 1); }
        }
        return;
    }
    let inv = ~v;
    var inv_nz: i64 = 0;
    var inv_first: u32 = 0;
    var val_nz: i64 = 0;
    var val_first: u32 = 0;
    for hw in 0..4 {
        let h = ((v >> ((hw * 16) as u64)) & 0xFFFF) as u32;
        if h != 0 {
            if val_nz == 0 { val_first = hw as u32; }
            val_nz += 1;
        }
        if h != 0xFFFF {
            if inv_nz == 0 { inv_first = hw as u32; }
            inv_nz += 1;
        }
    }
    if inv_nz < val_nz {
        let h0 = ((inv >> ((inv_first * 16) as u64)) & 0xFFFF) as u32;
        a64_movn(a, true, rd, h0, inv_first);
        for hw in (inv_first + 1)..4 {
            let h = ((v >> ((hw * 16) as u64)) & 0xFFFF) as u32;
            if h != 0xFFFF { a64_movk(a, true, rd, h, hw); }
        }
        return;
    }
    let h0 = ((v >> ((val_first * 16) as u64)) & 0xFFFF) as u32;
    a64_movz(a, true, rd, h0, val_first);
    for hw in (val_first + 1)..4 {
        let h = ((v >> ((hw * 16) as u64)) & 0xFFFF) as u32;
        if h != 0 { a64_movk(a, true, rd, h, hw); }
    }
}

fn a64_cmp_imm12_sh12(a: A64Asm&, sf64: bool, rn: u32, imm12: u32) {
    let base: u32 = if sf64 { 0xF140001F } else { 0x7140001F };
    a64_emit(a, base | ((imm12 & 0xFFF) << 10) | ((rn & 31) << 5));
}

fn a64_adr(a: A64Asm&, rd: u32, lbl: i64) {
    a.fixups.push(A64Fixup { word_idx: a64_here(a), label: lbl, kind: 4, cond: 0 });
    a64_emit(a, 0x10000000 | (rd & 31));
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

fn a64_subs_imm(a: A64Asm&, sf64: bool, rd: u32, rn: u32, imm12: u32) {
    let base: u32 = if sf64 { 0xF1000000 } else { 0x71000000 };
    a64_emit(a, base | ((imm12 & 0xFFF) << 10) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_lsl_imm(a: A64Asm&, sf64: bool, rd: u32, rn: u32, shift: u32) {
    let w: u32 = if sf64 { 64 } else { 32 };
    let s = shift & (w - 1);
    if s == 0 {
        if !sf64 || rd != rn { a64_mov_rr(a, sf64, rd, rn); }
        return;
    }
    let base: u32 = if sf64 { 0xD3400000 } else { 0x53000000 };
    a64_emit(a, base | (((w - s) & 63) << 16) | (((w - 1 - s) & 63) << 10) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_lsr_imm(a: A64Asm&, sf64: bool, rd: u32, rn: u32, shift: u32) {
    let w: u32 = if sf64 { 64 } else { 32 };
    let s = shift & (w - 1);
    if s == 0 {
        if !sf64 || rd != rn { a64_mov_rr(a, sf64, rd, rn); }
        return;
    }
    let base: u32 = if sf64 { 0xD3400000 } else { 0x53000000 };
    a64_emit(a, base | ((s & 63) << 16) | (((w - 1) & 63) << 10) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_asr_imm(a: A64Asm&, sf64: bool, rd: u32, rn: u32, shift: u32) {
    let w: u32 = if sf64 { 64 } else { 32 };
    let s = shift & (w - 1);
    if s == 0 {
        if !sf64 || rd != rn { a64_mov_rr(a, sf64, rd, rn); }
        return;
    }
    let base: u32 = if sf64 { 0x93400000 } else { 0x13000000 };
    a64_emit(a, base | ((s & 63) << 16) | (((w - 1) & 63) << 10) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_ror_imm(a: A64Asm&, sf64: bool, rd: u32, rn: u32, shift: u32) {
    let w: u32 = if sf64 { 64 } else { 32 };
    let s = shift & (w - 1);
    if s == 0 {
        if !sf64 || rd != rn { a64_mov_rr(a, sf64, rd, rn); }
        return;
    }
    let base: u32 = if sf64 { 0x93C00000 } else { 0x13800000 };
    a64_emit(a, base | ((rn & 31) << 16) | ((s & 63) << 10) | ((rn & 31) << 5) | (rd & 31));
}

fn a64_stp64(a: A64Asm&, rt1: u32, rt2: u32, rn: u32, off_bytes: u32) {
    let imm7 = (off_bytes >> 3) & 0x7F;
    a64_emit(a, 0xA9000000 | (imm7 << 15) | ((rt2 & 31) << 10) | ((rn & 31) << 5) | (rt1 & 31));
}

fn a64_ldp64(a: A64Asm&, rt1: u32, rt2: u32, rn: u32, off_bytes: u32) {
    let imm7 = (off_bytes >> 3) & 0x7F;
    a64_emit(a, 0xA9400000 | (imm7 << 15) | ((rt2 & 31) << 10) | ((rn & 31) << 5) | (rt1 & 31));
}

// The shifted form of ADD/SUB can advance up to 4095 pages. Keep
// register 31 as SP, including when both parts of the offset are used.
fn a64_offset(a: A64Asm&, op: u32, rd: u32, rn: u32, bytes: u32) {
    var src = rn;
    var pages = bytes>>12;
    while pages != 0 {
        let step = if pages > 4095 { 4095 } else { pages };
        a64_emit(a,op|0x00400000|(step<<10)|(src<<5)|rd);
        pages -= step;
        src = rd;
    }
    let low = bytes&4095;
    if low != 0 || bytes == 0 { a64_emit(a,op|(low<<10)|(src<<5)|rd); }
}

fn a64_add_imm(a: A64Asm&, sf64: bool, rd: u32, rn: u32, bytes: u32) {
    a64_offset(a,if sf64 { 0x91000000 } else { 0x11000000 },rd,rn,bytes);
}

fn a64_sub_imm(a: A64Asm&, sf64: bool, rd: u32, rn: u32, bytes: u32) {
    a64_offset(a,if sf64 { 0xd1000000 } else { 0x51000000 },rd,rn,bytes);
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

// Large local and ABI buffers can exceed the scaled 12-bit displacement.
// Only callers that reserve X14 as a temporary use these slot helpers.
fn a64_slot(a: A64Asm&, base: u32, offset: u32) -> u32, u32 {
    if offset < 32768 { return base,offset; }
    a64_add_imm(a,true,14,base,offset & 0xffff8000);
    return 14,offset & 32767;
}

fn a64_ldr_slot(a: A64Asm&, rt: u32, base: u32, offset: u32) {
    let reg,disp = a64_slot(a,base,offset);
    a64_ldr64_uoff(a,rt,reg,disp);
}

fn a64_str_slot(a: A64Asm&, rt: u32, base: u32, offset: u32) {
    let reg,disp = a64_slot(a,base,offset);
    a64_str64_uoff(a,rt,reg,disp);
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
    a.fixups.push(A64Fixup { word_idx: a64_here(a), label: lbl, kind: 0, cond: 0 });
    a64_emit(a, 0x14000000);
}

fn a64_bl(a: A64Asm&, lbl: i64) {
    a.fixups.push(A64Fixup { word_idx: a64_here(a), label: lbl, kind: 1, cond: 0 });
    a64_emit(a, 0x94000000);
}

// Place a long branch at the first use and share it with subsequent sites
// while their signed imm19 can reach it. This also handles very large bodies.
fn a64_local_trap(a: A64Asm&, lbl: i64, branch: u32, inverse: u32) -> bool {
    if !a.use_local_traps || lbl < 0 { return false; }
    var slot: i64 = 20;
    if lbl != a.memory_trap {
        for i in 0..20 {
            if lbl == a.traps[i] { slot = i; break; }
        }
        if slot == 20 { return false; }
    }
    let previous = a.local_trap_words[slot];
    let distance = a64_here(a) - previous;
    if previous >= 0 && distance <= 262144 {
        a64_emit(a, branch | ((((-distance) as! u32) & 0x7FFFF) << 5));
    } else {
        a64_emit(a, inverse | (2 << 5));
        a.local_trap_words[slot] = a64_here(a);
        a64_b(a, lbl);
    }
    return true;
}

fn a64_bcond(a: A64Asm&, cond: u8, lbl: i64) {
    let branch = 0x54000000 | (cond as u32);
    if a64_local_trap(a, lbl, branch, branch ^ 1) { return; }
    // A conditional branch has only 19 displacement bits. Trap landings
    // near the beginning of a large image can require a full B immediate.
    if (a.long_traps_end > 0 && lbl < a.long_traps_end) ||
        (a.labels[lbl] < 0 && a.long_forward) ||
        (a.labels[lbl] >= 0 && a64_here(a)-a.labels[lbl] > 262144) {
        a64_emit(a,0x54000040 | ((cond as u32)^1));
        a64_b(a,lbl);
        return;
    }
    a.fixups.push(A64Fixup { word_idx: a64_here(a), label: lbl, kind: 2, cond: cond });
    let c32: u32 = cond;
    a64_emit(a, 0x54000000 | c32);
}

fn a64_cbz(a: A64Asm&, sf64: bool, rt: u32, nz: bool, lbl: i64) {
    let base: u32 = (if sf64 { 0xB4000000 } else { 0x34000000 }) | (if nz { 0x01000000 } else { 0 });
    let branch = base | (rt & 31);
    if a64_local_trap(a, lbl, branch, branch ^ 0x01000000) { return; }
    if (a.long_traps_end > 0 && lbl < a.long_traps_end) ||
        (a.labels[lbl] < 0 && a.long_forward) ||
        (a.labels[lbl] >= 0 && a64_here(a)-a.labels[lbl] > 262144) {
        let inv: u32 = base ^ 0x01000000;
        a64_emit(a, inv | (2 << 5) | (rt & 31));
        a64_b(a, lbl);
        return;
    }
    a.fixups.push(A64Fixup { word_idx: a64_here(a), label: lbl, kind: 3, cond: 0 });
    a64_emit(a, base | (rt & 31));
}

// Position-independent addresses for data in the next ELF segment.
// ADD uses the low 12 bits. ADRP uses the distance in 4 KiB pages.
fn a64_rodata(a: A64Asm&, rd: u32, data: const u8[:]) {
    a64_rodata_at(a,rd,a.rodata.len);
    a.rodata.append(data);
}

fn a64_rodata_at(a: A64Asm&, rd: u32, offset: i64) {
    a.ro_refs.push(a64_here(a));
    a.ro_refs.push(offset);
    a64_emit(a,0x90000000 | rd);
    a64_add_imm(a,true,rd,rd,0);
}

fn a64_patch(a: A64Asm&, packed: bool = false, store_code: i64 = 0, gap: u64 = 0) -> bool {
    // ADRP addresses 4 KiB pages even on a 64 KiB kernel. Packed
    // constants precede the text segment, regular constants follow it.
    let distance = (gap as i64)/4096;
    let ro = if store_code != 0 { -store_code/4096 } else if packed { -1-distance }
        else { (a64_here(a)*4+4095)/4096+distance };
    for i in a.ro_refs.len/2 {
        let w = a.ro_refs[i*2];
        let offset = a.ro_refs[i*2+1] + (if packed { ELF_PACKED_RO as i64 } else { 0 });
        let pages = ro + offset/4096 - w/1024;
        if pages < -1048576 || pages >= 1048576 { return false; }
        let imm = (pages as! u32)&0x1fffff;
        a64_set_word(a,w,a64_word(a,w) | ((imm&3)<<29) | ((imm>>2)<<5));
        a64_set_word(a,w+1,a64_word(a,w+1) | (((offset%4096) as u32)<<10));
    }
    for fx in a.fixups {
        let target = a.labels[fx.label];
        let range = if fx.kind == 4 { 262144 } else if fx.kind >= 2 { 262144 } else { 33554432 };
        if target < 0 || target-fx.word_idx < -range || target-fx.word_idx >= range {
            if fx.kind >= 2 && fx.kind != 4 && target-fx.word_idx >= range { a.long_forward = true; }
            return false;
        }
        let diff = (target - fx.word_idx) as! i32;
        if fx.kind == 0 {
            a64_set_word(a,fx.word_idx,0x14000000 | ((diff as! u32) & 0x03FFFFFF));
        } else if fx.kind == 1 {
            a64_set_word(a,fx.word_idx,0x94000000 | ((diff as! u32) & 0x03FFFFFF));
        } else if fx.kind == 2 {
            a64_set_word(a,fx.word_idx,0x54000000 | (((diff as! u32) & 0x7FFFF) << 5) | fx.cond);
        } else if fx.kind == 3 {
            a64_set_word(a,fx.word_idx,(a64_word(a,fx.word_idx) & 0xFF00001F) | (((diff as! u32) & 0x7FFFF) << 5));
        } else {
            let bdiff = ((target - fx.word_idx) * 4) as! i32 as! u32;
            a64_set_word(a,fx.word_idx,(a64_word(a,fx.word_idx) & 0x1F) | 0x10000000 | ((bdiff & 3) << 29) | (((bdiff >> 2) & 0x7FFFF) << 5));
        }
    }
    return true;
}

// Requests from macOS programs without a Linux equivalent.
let MAC_SIGACTION: u32 = 0x7005;
let MAC_FD_PATH: u32 = 0x7006;
let MAC_SYMBOL: u32 = 0x7007;
let MAC_CALL: u32 = 0x7008;

fn a64_syscall(a: A64Asm&, nr: u32) {
    a64_movz(a,true,8,nr,0);
    a64_svc0(a);
}

fn a64_cmp(a: A64Asm&, lhs: u32, rhs: u32, cond: u8, target: i64) {
    a64_subs_rr(a,true,31,lhs,rhs);
    a64_bcond(a,cond,target);
}

fn a64_spec_barrier(a: A64Asm&) {
    if !a.spectre { return; }
    a64_emit(a,0xd503379f); // dsb nsh
    a64_emit(a,0xd5033fdf); // isb
}

// The conditional trap branch leaves NZCV intact. Select the checked
// index on success and zero otherwise before computing a host address.
fn a64_checked_index(a: A64Asm&, reg: u32, success: u32) {
    if !a.spectre { return; }
    a64_emit(a,0x9a9f0000 | (success<<12) | (reg<<5) | reg); // csel Xd,Xd,xzr,cond
    a64_emit(a,0xd503229f); // csdb
}

// ADD with zero is the register move that reads SP. ORR reads XZR.
fn a64_get_sp(a: A64Asm&, rd: u32) {
    a64_add_imm(a,true,rd,31,0);
}

fn a64_frame(a: A64Asm&, size: u32, enter: bool) {
    if size != 0 { a64_offset(a,if enter { 0xd1000000 } else { 0x91000000 },31,31,size); }
}

// Probe large ABI frames in the same page-sized steps as function bodies.
// X0..7, X9 and the incoming vector registers are live across entry.
fn arm_store_frame(a: A64Asm&, bytes: u32) {
    if bytes <= 4096 { a64_frame(a,bytes,true); return; }
    a64_mov_imm64(a,14,(bytes as u64)/4096);
    let probe = a64_new_label(a);
    a64_bind(a,probe);
    a64_frame(a,4096,true);
    a64_str64_uoff(a,31,31,0);
    a64_sub_imm(a,true,14,14,1);
    a64_cmp(a,14,31,1,probe);
    a64_frame(a,bytes&4095,true);
}
