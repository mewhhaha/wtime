namespace waot;

import std;
import types.types;
import decode.module;
import aot.x64_asm;
import aot.x64_vreg;
import aot.x64_sparse;

// Independent escape-time recurrences. Each pixel initializes its own f32
// state and contributes only the iteration at which it escaped. A block
// can contain several unrolled checks, one per increment of the counter.
const ESCAPE_TAIL: i64 = 23;

struct EscapeLoop {
    cursor: u32,
    sum: u32,
    iter: u32,
    bound: u32,
    constant: bool,
    trips: u32,
    slots: u32[8] = [0; 8],
    count: i64 = 0,
}

fn escape_slot(p: const EscapeLoop&, idx: u32) -> i64 {
    for j in p.count { if p.slots[j] == idx { return j; } }
    return -1;
}

// A zero-based inner counter hits its positive bound exactly. The outer
// vector path already checks that cursor < bound <= INT32_MAX and leaves
// a scalar tail. On those ranges both less-than tests agree with !=.
fn escape_continue(op: u16) -> bool {
    return op == 0x47 || op == 0x48 || op == 0x49;
}

fn escape_match(m: const wdec::Module&, bi: i64, c: const wdec::Instruction[:], p: EscapeLoop&) -> bool {
    // Match the two latches backwards. No intermediate local is live
    // after the outer loop, and neither counter is used as float state.
    let tail = c[c.len-ESCAPE_TAIL..];
    if tail[0].opcode != 0x20 || tail[1].opcode != 0x41 || tail[2].opcode != 0x6a ||
       tail[3].opcode != 0x22 || tail[3].a != p.iter || tail[4].opcode != 0x41 ||
       !escape_continue(tail[5].opcode) || tail[6].opcode != 0x0d || tail[6].a != 0 ||
       tail[7].opcode != 0x0b || tail[8].opcode != 0x41 || tail[8].a != p.trips ||
       tail[9].opcode != 0x0b || tail[10].opcode != 0x20 || tail[11].opcode != 0x6a ||
       tail[12].opcode != 0x21 || tail[12].a != p.sum || tail[13].opcode != 0x20 ||
       tail[14].opcode != 0x41 || tail[14].a != 1 || tail[15].opcode != 0x6a ||
       tail[16].opcode != 0x22 || tail[16].a != p.cursor ||
       (tail[17].opcode != 0x20 && tail[17].opcode != 0x41) || !escape_continue(tail[18].opcode) ||
       tail[19].opcode != 0x0d || tail[19].a != 0 || tail[20].opcode != 0x0b ||
       tail[21].opcode != 0x20 || tail[21].a != p.sum || tail[22].opcode != 0x0b { return false; }
    if p.iter == p.cursor || p.iter == p.sum || p.sum == p.cursor ||
       (!p.constant && (p.bound == p.iter || p.bound == p.sum || p.bound == p.cursor)) { return false; }
    if tail[5].opcode == 0x48 && p.trips > 0x7fffffff { return false; }
    let stride = tail[1].a;
    if stride == 0 || p.trips == 0 || p.trips % stride != 0 { return false; }
    let ty = m.subtypes[m.functions[bi]];
    let body = m.bodies[bi];
    let end = c.len-ESCAPE_TAIL;
    // Reserve a vector for each assigned f32 local. An input read before
    // the first write would carry state between pixels, so reject it.
    for i in 3..end {
        if c[i].opcode != 0x21 || c[i].a == p.iter || escape_slot(p,c[i].a) >= 0 { continue; }
        if p.count == 8 { return false; }
        p.slots[p.count] = c[i].a;
        p.count += 1;
    }
    var initialized: u32 = 0;
    var zero = false;
    var inner = false;
    var checks: u32 = 0;
    var depth: i64 = 1; // converted cursor
    var i: i64 = 3;
    while i < end {
        let ins = c[i];
        let op = ins.opcode;
        if op == 0x20 || op == 0x21 {
            let j = ins.a as i64;
            let vt = if j < ty.len1 { m.val_types[ty.start1+j] } else { m.local_types[body.locals_start+j-ty.len1] };
            if vt.kind != wtype::ValKind.F32 { return false; }
            let slot = escape_slot(p,ins.a);
            if op == 0x20 {
                if slot >= 0 && (initialized & (1 << slot)) == 0 { return false; }
                depth += 1;
            } else {
                if depth != 1 || slot < 0 { return false; }
                initialized |= 1 << slot;
                depth = 0;
            }
        } else if op == 0x43 { depth += 1; }
        else if op >= 0x92 && op <= 0x95 {
            if depth < 2 { return false; }
            depth -= 1;
        } else if op == 0x41 && !zero && !inner && i+1 < end && ins.a == 0 &&
                  c[i+1].opcode == 0x21 && c[i+1].a == p.iter {
            zero = true;
            i += 1;
        } else if op == 2 && zero && !inner && depth == 0 && i+1 < end &&
                  (ins.u64_val as! i64) == -1 && c[i+1].opcode == 3 && (c[i+1].u64_val as! i64) == -64 {
            inner = true;
            i += 1;
        } else if op >= 0x5b && op <= 0x60 && inner && depth == 2 {
            if i+4 >= end || c[i+1].opcode != 4 || (c[i+1].u64_val as! i64) != -64 ||
               c[i+2].opcode != 0x20 || c[i+2].a != p.iter { return false; }
            if checks > 0 {
                if i+6 >= end || c[i+3].opcode != 0x41 || c[i+3].a != checks || c[i+4].opcode != 0x6a { return false; }
                i += 2;
            }
            if c[i+3].opcode != 0x0c || c[i+3].a != 2 || c[i+4].opcode != 0x0b { return false; }
            checks += 1;
            depth = 0;
            i += 4;
        } else { return false; }
        if depth > 4 { return false; }
        i += 1;
    }
    return depth == 0 && checks == stride;
}

// Register-only packed instructions use the same low 16 registers and
// opcode maps at both widths. The masking operations differ below.
fn escape_vec(a: X64Asm&, map: u8, pp: u8, op: u8, dst: u8, left: u8, right: u8) {
    if a.isa < 4 {
        x64_vex_rrr(a,map,pp|4,false,op,dst,left,right);
        return;
    }
    a.code.push(0x62);
    a.code.push((0xf0 ^ ((dst & 8) << 4) ^ ((right & 8) << 2)) | map);
    a.code.push(((left ^ 15) << 3) | 4 | pp);
    a.code.push(0x48);
    a.code.push(op);
    x64_modrm_reg(a,dst,right);
}

fn escape_splat(a: X64Asm&, x: u8, reg: u8) {
    x64_vex_rrr(a,1,1,false,0x6e,x,0,reg); // vmovd
    escape_vec(a,2,1,0x58,x,0,x); // vpbroadcastd
}

// Registers 0..3 form the expression stack, 4..11 hold float locals, 12 the
// coordinates, 13 the mask or -1, 14 the counts, 15 the lane offsets.
fn x64_match_escape(m: const wdec::Module&, bi: i64, c: const wdec::Instruction[:], p: EscapeLoop&) -> bool {
    if c.len < 34 || c.len > 180 || (c[0].u64_val as! i64) != -64 || c[1].opcode != 0x20 ||
       (c[2].opcode != 0xb2 && c[2].opcode != 0xb3) { return false; }
    let t = c[c.len-ESCAPE_TAIL..];
    p = EscapeLoop { cursor: t[13].a, sum: t[10].a, iter: t[0].a, bound: t[17].a,
                         constant: t[17].opcode == 0x41, trips: t[4].a, .. };
    return c[1].a == p.cursor && escape_match(m,bi,c,p);
}

fn x64_escape_loop(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], m: const wdec::Module&,
                   bi: i64, c: const wdec::Instruction[:]) {
    var p = EscapeLoop { .. };
    if !x64_match_escape(m,bi,c,p) { return; }
    let t = c[c.len-ESCAPE_TAIL..];
    let lanes: i32 = if a.isa >= 4 { 16 } else { 8 };
    let scalar = x64_new_label(a);
    let batch = x64_new_label(a);
    let inner = x64_new_label(a);
    let reduce = x64_new_label(a);
    sparse_load_local32(a,vs,offsets,RAX,p.cursor);
    if p.constant { x64_mov_ri32(a,RCX,p.bound); }
    else { sparse_load_local32(a,vs,offsets,RCX,p.bound); }
    // Signed packed conversion agrees with either conversion opcode in
    // this range. Leave at least one pixel to the bottom-tested loop.
    x64_cmp_ri(a,false,RCX,0x7fffffff);
    x64_jcc(a,CC_A,scalar);
    x64_cmp_ri(a,false,RCX,lanes);
    x64_jcc(a,CC_BE,scalar);
    x64_sub_ri(a,false,RCX,lanes);
    x64_cmp_rr(a,false,RAX,RCX);
    x64_jcc(a,CC_AE,scalar);
    var indices: u8[64] = [0; 64];
    for j in lanes { indices[j*4] = j as u8; }
    let off = x64_add_rodata(a,indices[..lanes*4]);
    x64_mov_rodata_addr(a,RDX,off);
    if a.isa >= 4 { a.code.append([0x62,0x71,0x7e,0x48,0x6f,0x3a]); } // vmovdqu32 zmm15,[rdx]
    else { a.code.append([0xc5,0x7e,0x6f,0x3a]); } // vmovdqu ymm15,[rdx]
    escape_vec(a,1,1,0xef,14,14,14);
    x64_bind(a,batch);
    escape_splat(a,12,RAX);
    escape_vec(a,1,1,0xfe,12,12,15);
    escape_vec(a,1,0,0x5b,0,0,12); // vcvtdq2ps
    var depth: u8 = 1;
    var i: i64 = 3;
    while i < c.len-ESCAPE_TAIL {
        let ins = c[i];
        let op = ins.opcode;
        if op == 0x20 {
            let slot = escape_slot(p,ins.a);
            if slot < 0 {
                sparse_load_local32(a,vs,offsets,RDX,ins.a);
                escape_splat(a,depth,RDX);
            } else { escape_vec(a,1,0,0x28,depth,0,4+(slot as u8)); }
            depth += 1;
        } else if op == 0x21 {
            depth -= 1;
            escape_vec(a,1,0,0x28,4+(escape_slot(p,ins.a) as u8),0,depth);
        } else if op == 0x43 {
            x64_mov_ri32(a,RDX,ins.a);
            escape_splat(a,depth,RDX);
            depth += 1;
        } else if op >= 0x92 && op <= 0x95 {
            let ops: u8[4] = [0x58,0x5c,0x59,0x5e];
            depth -= 1;
            escape_vec(a,1,0,ops[op-0x92],depth-1,depth-1,depth);
        } else if op == 0x41 { i += 1; }
        else if op == 2 {
            x64_mov_ri32(a,RCX,p.trips/t[1].a);
            if a.isa >= 4 {
                a.code.append([0x62,0x53,0x15,0x48,0x25,0xed,0xff]); // vpternlogd zmm13,...,-1
                a.code.append([0xc5,0xf4,0x46,0xc9]); // kxnorw k1,k1,k1
            } else { escape_vec(a,1,1,0x76,13,13,13); }
            x64_bind(a,inner);
            i += 1;
        } else {
            // Ordered Wasm comparisons except ne, which includes NaNs.
            let cmp: u8[6] = [0,4,1,14,2,13];
            if a.isa >= 4 {
                // Invert the escape predicate (including unordered). Masked
                // comparisons clear inactive bits, so escaped lanes stay off.
                a.code.append([0x62,0xf1,0x7c,0x49,0xc2,0xc9]); // vcmpps k1{k1},zmm0,zmm1
                a.code.push(cmp[op-0x5b] ^ 4);
                a.code.append([0x62,0x51,0x0d,0x49,0xfa,0xf5]); // vpsubd zmm14{k1},zmm14,zmm13
                a.code.append([0xc5,0xf8,0x98,0xc9]); // kortestw k1,k1
            } else {
                escape_vec(a,1,0,0xc2,0,0,1);
                a.code.push(cmp[op-0x5b]);
                escape_vec(a,1,1,0xdf,13,0,13); // live &= ~escaped
                escape_vec(a,1,1,0xfa,14,14,13); // count -= live
                escape_vec(a,2,1,0x17,13,0,13); // vptest
            }
            x64_jcc(a,CC_E,reduce);
            depth = 0;
            if c[i+3].opcode == 0x41 { i += 2; }
            i += 4;
        }
        i += 1;
    }
    x64_sub_ri(a,false,RCX,1);
    x64_jcc(a,CC_NE,inner);
    x64_bind(a,reduce);
    x64_add_ri(a,false,RAX,lanes);
    if p.constant { x64_mov_ri32(a,RCX,p.bound); }
    else { sparse_load_local32(a,vs,offsets,RCX,p.bound); }
    x64_sub_ri(a,false,RCX,lanes);
    x64_cmp_rr(a,false,RAX,RCX);
    x64_jcc(a,CC_B,batch);
    sparse_store_local32(a,vs,offsets,p.cursor,RAX);
    if a.isa >= 4 {
        a.code.append([0x62,0x73,0xfd,0x48,0x3b,0xf0,1]); // vextracti64x4 ymm0,zmm14,1
        x64_vex_rrr(a,1,5,false,0xfe,14,0,14);
    }
    a.code.append([0xc4,0x63,0x7d,0x39,0xf0,1]); // vextracti128 xmm0,ymm14,1
    x64_vex_rrr(a,1,1,false,0xfe,0,0,14);
    x64_vex_rrr(a,2,1,false,2,0,0,0); // vphaddd
    x64_vex_rrr(a,2,1,false,2,0,0,0);
    x64_movd_gpr_xmm(a,RDX,0);
    sparse_load_local32(a,vs,offsets,RCX,p.sum);
    x64_add_rr(a,false,RDX,RCX);
    sparse_store_local32(a,vs,offsets,p.sum,RDX);
    a.code.append([0xc5,0xf8,0x77]); // vzeroupper
    x64_bind(a,scalar);
}
