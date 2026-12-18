namespace waot;

import types.types;
import decode.module;
import aot.x64_asm;

struct X64CheckReuse {
    // A loop may borrow a slot only if the entire body ignores its local.
    spare_disp: i32 = 0,
    cached_ip: i64 = -1,
    clear_ip: i64 = -1,
    source: i64 = -1,
    repeat_ip: i64 = -1,
    repeat_disp: i32 = 0,
}

// Recognize small checked helpers in both the worker lookahead and the
// validated serial module. The owner still validates all types and indices.
fn vs_guarded_leaf(code: const wdec::Instruction[:]) -> bool {
    if code.len < 4 || code.len > 64 || code[code.len-1].opcode != 0x0B { return false; }
    var i: i64 = 0;
    var has_trap = false;
    while i < code.len-1 {
        let op = code[i].opcode;
        if op == 4 && (code[i].u64_val as! i64) == -64 && i+2 < code.len-1 &&
            code[i+1].opcode == 0 && code[i+2].opcode == 0x0B {
            has_trap = true;
            i += 3;
            continue;
        }
        if !(op >= 0x20 && op <= 0x22) && op != 0x28 && op != 0x41 &&
           !(op >= 0x45 && op <= 0x4F) && op != 0x6A && op != 0x6B &&
           !(op >= 0x71 && op <= 0x74) && op != 0x76 { return false; }
        i += 1;
    }
    return has_trap;
}

// A guarded leaf only depends on its arguments and private memory. Shared
// memory can change even across two adjacent calls.
// Record the same facts in the parallel lookahead and in serial builds.
fn vs_note_checked(a: X64Asm&, m: const wdec::Module&, fidx: i64, ty: wtype::SubTypeRec,
                   code: const wdec::Instruction[:]) {
    if ty.len1 != 2 || m.memories.len != 1 || m.imported_memories != 0 || m.memories[0].shared ||
        m.memories[0].index_type != wtype::IndexType.I32 ||
        m.val_types[ty.start1].kind != wtype::ValKind.I32 || m.val_types[ty.start1+1].kind != wtype::ValKind.I32 ||
        m.val_types[ty.start2].kind != wtype::ValKind.I32 || !vs_guarded_leaf(code) { return; }
    if a.checked_leaves.len == 0 { a.checked_leaves.resize(wdec::mod_total_funcs(m),false); }
    a.checked_leaves[fidx] = true;
}

// Recognize a lazy getter with an initialized fast path. Every normal
// return leaves the flag set. With no intervening global writes, another
// call skips its initializer and reads only globals or freshly set locals.
// Keep both getter calls, including their stack checks.
fn vs_note_provider(a: X64Asm&, m: const wdec::Module&, fidx: i64, ty: wtype::SubTypeRec,
                    code: const wdec::Instruction[:]) {
    if m.imported_globals != 0 || code.len < 10 || code.len > 64 ||
        m.val_types[ty.start2].kind != wtype::ValKind.I32 ||
        m.val_types[ty.start2+1].kind != wtype::ValKind.I32 { return; }
    let i: i64 = if code[0].opcode == 2 && (code[0].u64_val as! i64) == -64 { 1 } else { 0 };
    if code[i].opcode != 0x23 || code[i+1].opcode != 0x41 || code[i+2].opcode != 0x47 ||
        code[i+3].opcode != 4 || (code[i+3].u64_val as! i64) != -64 { return; }
    var j = i+4;
    var depth: i64 = 0;
    while j < code.len {
        let op = code[j].opcode;
        if op == 0x0b {
            if depth == 0 { break; }
            depth -= 1;
        } else if op == 4 || op == 2 { depth += 1; }
        else if op != 0 && op != 0x10 && !(op >= 0x20 && op <= 0x24) &&
            !(op >= 0x28 && op <= 0x3e) && !(op >= 0x41 && op <= 0xc4) { return; }
        j += 1;
    }
    // No branches, returns or outer else can bypass this assignment.
    if j >= code.len || j < i+6 || code[j-2].opcode != 0x41 || code[j-2].a != code[i+1].a ||
        code[j-1].opcode != 0x24 || code[j-1].a != code[i].a { return; }
    var written: u64 = 0;
    for v in code[j+1..] {
        if v.opcode == 0x21 || v.opcode == 0x20 {
            if v.a >= 64 { return; }
            let bit = (1 as u64) << v.a;
            if v.opcode == 0x21 { written |= bit; }
            else if (written & bit) == 0 { return; }
        } else if v.opcode != 0x23 && v.opcode != 0x0b && v.opcode != 0x41 { return; }
    }
    if a.stable_pairs.len == 0 { a.stable_pairs.resize(wdec::mod_total_funcs(m),false); }
    a.stable_pairs[fidx] = true;
}

// Both arguments must come directly from the same two-result call.
// Constant assignments to unrelated locals may separate the sets and gets.
fn vs_pair_source(m: const wdec::Module&, start: i64, ip: i64) -> i64 {
    if ip < start+5 || m.insns[ip-1].opcode != 0x20 || m.insns[ip-2].opcode != 0x20 { return -1; }
    let x = m.insns[ip-2].a;
    let y = m.insns[ip-1].a;
    var j = ip-3;
    while j >= start+2 && ip-j <= 16 && m.insns[j].opcode == 0x21 {
        if m.insns[j-1].opcode == 0x21 && m.insns[j-2].opcode == 0x10 && x != y &&
            m.insns[j].a == x && m.insns[j-1].a == y { return j-2; }
        if m.insns[j-1].opcode != 0x41 || m.insns[j].a == x || m.insns[j].a == y { break; }
        j -= 2;
    }
    return -1;
}

// The first call must have returned successfully. Track the stack above
// its arguments so the next call cannot require a deeper stack check.
fn vs_repeat_target(a: const X64Asm&, m: const wdec::Module&, ip: i64, end: i64, src: i64) -> i64 {
    if ip+4 >= end || m.insns[ip-2].opcode != 0x20 || m.insns[ip-1].opcode != 0x20 ||
        m.insns[ip+1].opcode != 0x22 { return -1; }
    let x = m.insns[ip-2].a;
    let y = m.insns[ip-1].a;
    let dst = m.insns[ip+1].a;
    if dst == x || dst == y { return -1; }
    var depth: i64 = 1;
    var j = ip+2;
    while j < end && j-ip <= 48 {
        let v = m.insns[j];
        let op = v.opcode;
        if op == 0x10 {
            if depth == 0 && src >= 0 && v.a == src {
                var k = j+1;
                while k < end && k-j <= 16 && m.insns[k].opcode != 0x10 { k += 1; }
                if k < end && m.insns[k].opcode == 0x10 && m.insns[k].a == m.insns[ip].a &&
                    vs_pair_source(m,j,k) == j {
                    for u in m.insns[j+1..k] {
                        if u.opcode == 0x21 && u.a == dst { return -1; }
                    }
                    return k;
                }
                return -1;
            }
            if depth == 2 && v.a == m.insns[ip].a && m.insns[j-2].opcode == 0x20 &&
                m.insns[j-1].opcode == 0x20 && m.insns[j-2].a == x && m.insns[j-1].a == y { return j; }
            if v.a >= a.checked_leaves.len || !a.checked_leaves[v.a] || depth < 2 { return -1; }
            depth -= 1;
        } else if op == 0x20 || op == 0x41 { depth += 1; }
        else if op == 0x21 || op == 0x22 {
            if v.a == x || v.a == y || v.a == dst || depth < 1 { return -1; }
            if op == 0x21 { depth -= 1; }
        } else if op == 0x28 || op == 0x45 {
            if depth < 1 { return -1; }
        } else if (op >= 0x46 && op <= 0x4f) || (op >= 0x6a && op <= 0x78) {
            if depth < 2 { return -1; }
            depth -= 1;
        } else if op == 4 && depth > 0 {
            if j+2 >= end || (v.u64_val as! i64) != -64 ||
                m.insns[j+1].opcode != 0 || m.insns[j+2].opcode != 0x0b { return -1; }
            j += 2;
            depth -= 1;
        } else { return -1; }
        j += 1;
    }
    return -1;
}

// Cache one invariant checked leaf per innermost loop. A write or an
// unknown call is only allowed in a single straight-line then arm. Its
// fallthrough clears the cache before the false edge rejoins the loop.
fn vs_plan_checked_loop(a: X64Asm&, vs: X64CheckReuse&, code: const wdec::Instruction[:], start: i64) {
    if vs.spare_disp == 0 || a.checked_leaves.len == 0 { return; }
    var depth: i64 = 0;
    var check: i64 = -1;
    var arm = false;
    var dirty = false;
    var clear: i64 = -1;
    let limit = if code.len < 160 { code.len } else { 160 };
    for j in 1..limit {
        let v = code[j];
        let op = v.opcode;
        if op == 0x0b {
            if depth == 0 {
                if check < 0 { return; }
                let x = code[check-2].a;
                let y = code[check-1].a;
                for u in code[1..j] {
                    if (u.opcode == 0x21 || u.opcode == 0x22) && (u.a == x || u.a == y) { return; }
                }
                vs.cached_ip = start+check;
                vs.clear_ip = if clear < 0 { -1 } else { start+clear };
                x64_mov_mi32(a,true,RBP,vs.spare_disp,0);
                return;
            }
            if dirty { clear = j; dirty = false; }
            depth -= 1;
            arm = false;
        } else if op == 2 || op == 4 {
            if dirty { return; }
            arm = depth == 0 && op == 4 && (v.u64_val as! i64) == -64;
            depth += 1;
        } else if op == 5 || (op >= 0x0c && op <= 0x0f) {
            if dirty { return; }
            arm = false;
        } else if op == 0x10 && v.a < a.checked_leaves.len && a.checked_leaves[v.a] {
            if check >= 0 || j < 3 || code[j-2].opcode != 0x20 || code[j-1].opcode != 0x20 { return; }
            check = j;
        } else if op == 0x10 || (op >= 0x36 && op <= 0x3e) {
            if !arm || check < 0 || clear >= 0 { return; }
            dirty = true;
        } else if op > 1 && op != 0x1a && op != 0x1b && !(op >= 0x20 && op <= 0x23) &&
            !(op >= 0x28 && op <= 0x35) && !(op >= 0x41 && op <= 0xc4) { return; }
    }
}
