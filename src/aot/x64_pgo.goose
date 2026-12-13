namespace waot;

import std;
import binary;
import aot.pgo;
import aot.x64_asm;
import aot.x64_host;

let PROFILE_BASE: i32 = 920;

// Keep counters outside guest memory. Initialize from the immutable header
// and edge metadata once, before running the start section.
fn x64_profile_init(a: X64Asm&, p: const Pgo&, trap: i64) {
    let image = x64_add_rodata(a, p.image);
    for i in 4 { a.rodata[image + 24 + i] = ((p.edges >> ((i * 8) as u32)) & 255) as u8; }
    x64_mov_ri32(a, RAX, 9);
    x64_xor_rr(a, false, RDI, RDI);
    x64_mov_ri32(a, RSI, p.image.len as u32);
    x64_mov_ri32(a, RDX, 3);
    x64_mov_ri32(a, R10, 0x22);
    x64_mov_ri64(a, R8, 0xffffffffffffffff);
    x64_xor_rr(a, false, R9, R9);
    x64_syscall(a);
    x64_cmp_ri(a, true, RAX, -4095);
    x64_jcc(a, CC_AE, trap);
    x64_mov_mr(a, true, R15, PROFILE_BASE, RAX);
    x64_mov_rr(a, true, RDI, RAX);
    x64_mov_rodata_addr(a, RSI, image);
    x64_mov_ri32(a, RCX, p.image.len as u32);
    a.code.push(0xf3); a.code.push(0xa4);
}

fn x64_profile_finish(a: X64Asm&, p: const Pgo&) {
    let done = x64_new_label(a);
    let path = x64_add_rodata(a, p.path);
    a.rodata.push(0);
    x64_push(a, RDI);
    x64_mov_rodata_addr(a, RDI, path);
    x64_mov_ri32(a, RSI, 0x241);
    x64_mov_ri32(a, RDX, 420);
    x64_mov_ri32(a, RAX, 2);
    x64_syscall(a);
    x64_cmp_ri(a, true, RAX, 0);
    x64_jcc(a, CC_L, done);
    x64_mov_rr(a, true, RDI, RAX);
    x64_mov_rm(a, true, RSI, R15, PROFILE_BASE);
    x64_mov_ri32(a, RDX, p.image.len as u32);
    host_write(a);
    x64_mov_ri32(a, RAX, 3);
    x64_syscall(a);
    x64_bind(a, done);
    x64_pop(a, RDI);
}

fn x64_count(a: X64Asm&, offset: i64) {
    x64_mov_rm(a, true, RDX, R15, PROFILE_BASE);
    x64_mov_rm(a, true, RCX, RDX, offset as i32);
    x64_add_ri(a, true, RCX, 1);
    x64_mov_mr(a, true, RDX, offset as i32, RCX);
}

// Record branch weights using body-local instruction positions for source
// and destination. Treat a loop header as the target of its backedges.
fn x64_count_edge(a: X64Asm&, p: Pgo&, body: i64, src: i64, dst: i64) {
    if p.edges >= 65536 || p.image.len + 20 > 16777216 { return; }
    binary::write_u32le(p.image, body as u32);
    binary::write_u32le(p.image, src as u32);
    binary::write_u32le(p.image, dst as u32);
    x64_count(a, p.image.len);
    binary::write_u64le(p.image, 0);
    p.edges += 1;
}

// RAX holds a checked, non-null function reference encoded as index + 1.
// Track three candidates and their live weights. On a fourth distinct
// target, cancel one vote from each occupied slot.
fn x64_count_target(a: X64Asm&, offset: i64) {
    let off = offset as i32;
    x64_count(a, offset);
    x64_mov_rr(a, true, R8, RAX);
    x64_sub_ri(a, true, R8, 1);
    let rank = x64_new_label(a);
    var matches: i64[>..] = [];
    var empty: i64[>..] = [];
    for i in 3 {
        matches.push(x64_new_label(a));
        empty.push(x64_new_label(a));
        x64_mov_rm(a, true, RCX, RDX, off + 40 + (8 * i) as i32);
        x64_test_rr(a, true, RCX, RCX);
        let next = x64_new_label(a);
        x64_jcc(a, CC_E, next);
        x64_mov_rm(a, false, RCX, RDX, off + 24 + (4 * i) as i32);
        x64_cmp_rr(a, false, RCX, R8);
        x64_jcc(a, CC_E, matches[i]);
        x64_bind(a, next);
    }
    for i in 3 {
        x64_mov_rm(a, true, RCX, RDX, off + 40 + (8 * i) as i32);
        x64_test_rr(a, true, RCX, RCX);
        x64_jcc(a, CC_E, empty[i]);
    }
    for i in 3 {
        let pos = off + 40 + (8 * i) as i32;
        x64_mov_rm(a, true, RCX, RDX, pos);
        x64_sub_ri(a, true, RCX, 1);
        x64_mov_mr(a, true, RDX, pos, RCX);
    }
    x64_jmp(a, rank);
    for i in 3 {
        x64_bind(a, empty[i]);
        x64_mov_mr(a, false, RDX, off + 24 + (4 * i) as i32, R8);
        x64_bind(a, matches[i]);
        x64_count(a, offset + 40 + 8 * i);
        x64_jmp(a, rank);
    }
    x64_bind(a, rank);
    // Sort candidate slots and update the legacy top target and hit count.
    for i in [0, 1, 0] {
        let left = off + 40 + (8 * i) as i32;
        let id = off + 24 + (4 * i) as i32;
        let next = x64_new_label(a);
        x64_mov_rm(a, true, RCX, RDX, left);
        x64_mov_rm(a, true, R8, RDX, left + 8);
        x64_cmp_rr(a, true, RCX, R8);
        x64_jcc(a, CC_AE, next);
        x64_mov_mr(a, true, RDX, left, R8);
        x64_mov_mr(a, true, RDX, left + 8, RCX);
        x64_mov_rm(a, false, RCX, RDX, id);
        x64_mov_rm(a, false, R8, RDX, id + 4);
        x64_mov_mr(a, false, RDX, id, R8);
        x64_mov_mr(a, false, RDX, id + 4, RCX);
        x64_bind(a, next);
    }
    x64_mov_rm(a, true, RCX, RDX, off + 40);
    x64_mov_mr(a, true, RDX, off + 8, RCX);
    x64_mov_rm(a, false, RCX, RDX, off + 24);
    x64_mov_mr(a, false, RDX, off + 16, RCX);
    x64_xor_rr(a, false, R8, R8);
    for i in 3 {
        let done = x64_new_label(a);
        x64_mov_rm(a, true, RCX, RDX, off + 40 + (8 * i) as i32);
        x64_test_rr(a, true, RCX, RCX);
        x64_jcc(a, CC_E, done);
        x64_add_ri(a, false, R8, 1);
        x64_bind(a, done);
    }
    x64_mov_mr(a, false, RDX, off + 20, R8);
}
