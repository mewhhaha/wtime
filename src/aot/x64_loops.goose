namespace waot;

import std;
import decode.module;
import aot.x64_asm;

// A straight-line loop of in-place integer additions and subtractions.
// Each destination is written once. A source may be invariant or advance
// by an invariant delta each iteration. No memory, calls or trapping ops.
struct LocalUpdate {
    dst: u32 = 0,
    src: u32 = 0,
    immediate: bool = false,
    value: u64 = 0,
    subtract: bool = false,
    source_update: i64 = -1,
}

fn local_offset(idx: u32) -> i32 {
    (0 - ((idx as i64) + 1) * 8) as! i32
}

fn load_delta(a: X64Asm&, update: LocalUpdate, reg: u8) {
    if update.immediate {
        x64_mov_ri64(a, reg, update.value);
    } else {
        x64_mov_rm(a, true, reg, RBP, local_offset(update.src));
    }
}

fn update_slot(a: X64Asm&, wide: bool, update: LocalUpdate) {
    x64_mov_rm(a, wide, RAX, RBP, local_offset(update.dst));
    if update.subtract { x64_sub_rr(a, wide, RAX, RCX); }
    else { x64_add_rr(a, wide, RAX, RCX); }
    x64_mov_mr(a, true, RBP, local_offset(update.dst), RAX);
}

// Return the first instruction after the loop, or zero without emitting
// anything when the dependencies or exit test require ordinary lowering.
fn x64_try_counted_loop(a: X64Asm&, m: const wdec::Module&, ip: i64, end: i64) -> i64 {
    if (m.insns[ip].u64_val as! i64) != -64 { return 0; }
    var updates: LocalUpdate[>..<] = [];
    var pos = ip + 1;
    var wide = false;
    while pos + 4 < end && m.insns[pos].opcode == 0x20 && m.insns[pos + 3].opcode == 0x21 {
        let dst = m.insns[pos].a;
        let src = m.insns[pos + 1];
        let op = m.insns[pos + 2].opcode;
        if updates.len == 0 { wide = op == 0x7C || op == 0x7D; }
        let add: u16 = if wide { 0x7C } else { 0x6A };
        if op != add && op != add + 1 { return 0; }
        if src.opcode != 0x20 && src.opcode != (if wide { 0x42 } else { 0x41 }) { return 0; }
        if dst != m.insns[pos + 3].a || updates.len >= 16 { return 0; }
        for u in updates { if u.dst == dst { return 0; } }
        updates.push(LocalUpdate {
            dst: dst, src: src.a, immediate: src.opcode != 0x20,
            value: if wide { src.u64_val } else { src.a as u64 },
            subtract: op != add, ..
        });
        pos += 4;
    }
    if updates.len == 0 || pos + 4 >= end || m.insns[pos].opcode != 0x20
        || m.insns[pos + 1].opcode != (if wide { 0x42 } else { 0x41 })
        || m.insns[pos + 2].opcode != (if wide { 0x54 } else { 0x49 })
        || m.insns[pos + 3].opcode != 0x0D || m.insns[pos + 3].a != 0
        || m.insns[pos + 4].opcode != 0x0B { return 0; }

    let counter = m.insns[pos].a;
    let bound = if wide { m.insns[pos + 1].u64_val } else { m.insns[pos + 1].a as u64 };
    var stride: u64 = 0;
    for i in updates.len {
        let u = updates[i];
        if u.dst == counter && u.immediate && !u.subtract { stride = u.value; }
        if !u.immediate {
            for j in updates.len {
                if updates[j].dst == u.src { updates[i].source_update = j; }
            }
        }
    }
    // A wrapping backedge might never terminate. The first update may
    // wrap freely, but all subsequent updates must be monotone.
    let max: u64 = if wide { 0xFFFFFFFFFFFFFFFF } else { 0xFFFFFFFF };
    if stride == 0 || bound == 0 || bound - 1 > max - stride { return 0; }
    var need_triangle = false;
    for u in updates {
        if u.source_update >= 0 {
            if updates[u.source_update].source_update >= 0 { return 0; }
            need_triangle = true;
        }
    }

    // Peel the mandatory first iteration to preserve do-while semantics.
    for u in updates {
        load_delta(a, u, RCX);
        update_slot(a, wide, u);
    }
    let done = x64_new_label(a);
    x64_mov_rm(a, wide, RCX, RBP, local_offset(counter));
    x64_mov_ri64(a, R8, bound);
    x64_cmp_rr(a, wide, RCX, R8);
    x64_jcc(a, CC_AE, done);
    x64_sub_rr(a, wide, R8, RCX);
    if stride != 1 {
        // n = ceil((bound - counter) / stride)
        x64_mov_rr(a, wide, RAX, R8);
        x64_sub_ri(a, wide, RAX, 1);
        x64_xor_rr(a, false, RDX, RDX);
        x64_mov_ri64(a, RCX, stride);
        x64_div(a, wide, RCX);
        x64_add_ri(a, wide, RAX, 1);
        x64_mov_rr(a, wide, R8, RAX);
    }
    if need_triangle {
        // R9 = n*(n-1)/2 mod 2^width. Halve the even factor before
        // multiplying so the high bit of the result is preserved.
        let odd = x64_new_label(a);
        x64_mov_rr(a, wide, R9, R8);
        x64_shift_imm(a, wide, 5, R9, 1);
        x64_mov_rr(a, wide, R10, R8);
        x64_jcc(a, CC_B, odd);
        x64_sub_ri(a, wide, R10, 1);
        x64_bind(a, odd);
        x64_imul_rr(a, wide, R9, R10);
    }

    // Apply sums first, while all source locals still hold their initial
    // values. A source updated earlier in the body contributes one extra
    // delta per iteration. Then advance the independent inductions.
    for i in updates.len {
        let u = updates[i];
        let j = u.source_update;
        if j < 0 { continue; }
        let source = updates[j];
        load_delta(a, u, RCX);
        x64_imul_rr(a, wide, RCX, R8);
        load_delta(a, source, RDX);
        x64_mov_rr(a, wide, R10, R9);
        if j < i { x64_add_rr(a, wide, R10, R8); }
        x64_imul_rr(a, wide, RDX, R10);
        if source.subtract { x64_sub_rr(a, wide, RCX, RDX); }
        else { x64_add_rr(a, wide, RCX, RDX); }
        update_slot(a, wide, u);
    }
    for u in updates {
        if u.source_update >= 0 { continue; }
        load_delta(a, u, RCX);
        x64_imul_rr(a, wide, RCX, R8);
        update_slot(a, wide, u);
    }
    x64_bind(a, done);
    return pos + 5;
}
