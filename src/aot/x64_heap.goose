namespace waot;

import std;
import binary;
import types.types;
import decode.module;
import aot.x64_asm;
import aot.x64_library;
import aot.x64_vreg;
import aot.x64_sparse;

// A heap repair descends through a binary tree, swapping the current
// element with the better child. Recognize strict min/max comparisons,
// keeping the left child on ties. Require the loop to end the function
// so no temporary local has to be reconstructed on exit.
struct HeapWalk {
    pos: i64 = 0,
    base: i64 = -1,
    order: u16 = 0,
}

fn heap_op(h: HeapWalk&, c: const wdec::Instruction[:], op: u16) -> bool {
    if h.pos >= c.len || c[h.pos].opcode != op { return false; }
    h.pos += 1;
    return true;
}

fn heap_arg(h: HeapWalk&, c: const wdec::Instruction[:], op: u16, arg: u32) -> bool {
    return heap_op(h,c,op) && c[h.pos-1].a == arg;
}

fn heap_local(h: HeapWalk&, c: const wdec::Instruction[:], op: u16) -> i64 {
    if !heap_op(h,c,op) { return -1; }
    return c[h.pos-1].a as i64;
}

fn heap_index(h: HeapWalk&, c: const wdec::Instruction[:], idx: u32, right: bool) -> bool {
    return heap_arg(h,c,0x20,idx) && (!right || (heap_arg(h,c,0x41,1) && heap_op(h,c,0x6a)));
}

fn heap_element(h: HeapWalk&, c: const wdec::Instruction[:], idx: u32, right: bool, value: i64 = -1) -> bool {
    if !heap_index(h,c,idx,right) || !heap_arg(h,c,0x41,2) || !heap_op(h,c,0x74) { return false; }
    if value >= 0 && !heap_arg(h,c,0x20,value as u32) { return false; }
    if !heap_op(h,c,if value >= 0 { 0x36 } else { 0x28 }) { return false; }
    let mem = c[h.pos-1];
    if mem.b != 0 || mem.u64_val > 0x7ffffffb { return false; }
    if h.base < 0 { h.base = mem.u64_val as i64; }
    return h.base == (mem.u64_val as i64);
}

fn heap_choose(h: HeapWalk&, c: const wdec::Instruction[:], child: u32, swap: u32, best: u32, v: u32, right: bool) -> bool {
    if !heap_arg(h,c,0x20,best) || !heap_arg(h,c,0x20,v) || h.pos >= c.len { return false; }
    if !right { h.order = c[h.pos].opcode; }
    return h.order >= 0x48 && h.order <= 0x4b && heap_op(h,c,h.order) &&
        heap_op(h,c,4) && (c[h.pos-1].u64_val as! i64) == -64 &&
        heap_index(h,c,child,right) && heap_arg(h,c,0x21,swap) &&
        heap_arg(h,c,0x20,v) && heap_arg(h,c,0x21,best) && heap_op(h,c,0xb);
}

fn heap_walk(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], c: const wdec::Instruction[:], done: i64, probe: bool = false) -> bool {
    var h = HeapWalk {};
    if c.len < 12 || !heap_op(h,c,3) || (c[0].u64_val as! i64) != -64 { return false; }
    let cur = heap_local(h,c,0x20);
    if cur < 0 || !heap_arg(h,c,0x41,1) || !heap_op(h,c,0x74) ||
       !heap_arg(h,c,0x41,1) || !heap_op(h,c,0x6a) { return false; }
    let child = heap_local(h,c,0x21);
    if child < 0 || !heap_arg(h,c,0x20,child as u32) { return false; }
    let end = heap_local(h,c,0x20);
    if end < 0 || !heap_op(h,c,0x4f) || !heap_arg(h,c,0xd,1) || !heap_arg(h,c,0x20,cur as u32) { return false; }
    let swap = heap_local(h,c,0x21);
    if swap < 0 || !heap_element(h,c,cur as u32,false) { return false; }
    let best = heap_local(h,c,0x21);
    if best < 0 || !heap_element(h,c,child as u32,false) { return false; }
    let left = heap_local(h,c,0x21);
    if left < 0 || !heap_choose(h,c,child as u32,swap as u32,best as u32,left as u32,false) ||
       !heap_index(h,c,child as u32,true) || !heap_arg(h,c,0x20,end as u32) || !heap_op(h,c,0x49) ||
       !heap_op(h,c,4) || (c[h.pos-1].u64_val as! i64) != -64 || !heap_element(h,c,child as u32,true) { return false; }
    let right = heap_local(h,c,0x21);
    if right < 0 || !heap_choose(h,c,child as u32,swap as u32,best as u32,right as u32,true) ||
       !heap_op(h,c,0xb) || !heap_arg(h,c,0x20,swap as u32) || !heap_arg(h,c,0x20,cur as u32) ||
       !heap_op(h,c,0x46) || !heap_arg(h,c,0xd,1) || !heap_element(h,c,cur as u32,false) { return false; }
    let tmp = heap_local(h,c,0x21);
    if tmp < 0 || !heap_element(h,c,cur as u32,false,best) || !heap_element(h,c,swap as u32,false,tmp) ||
       !heap_arg(h,c,0x20,swap as u32) || !heap_arg(h,c,0x21,cur as u32) ||
       !heap_arg(h,c,0xc,0) || !heap_op(h,c,0xb) || !heap_op(h,c,0xb) || !heap_op(h,c,0xb) ||
       h.pos != c.len { return false; }
    let ids: i64[8] = [cur,child,end,swap,best,left,right,tmp];
    for i in ids.len {
        for j in i { if ids[i] == ids[j] { return false; } }
    }
    if probe { return true; }
    let required = vs_reg_bit(R14) | vs_reg_bit(RBX) | vs_reg_bit(R8) | vs_reg_bit(R9) | vs_reg_bit(R10) | vs_reg_bit(RSI);
    if (vs.pinned_mask & required) != required || vs.min_mem0_bytes <= (h.base as u64) { return false; }
    let max_n = (vs.min_mem0_bytes-(h.base as u64))/4;
    let cap = if max_n > 0x3fffffff { 0x3fffffff } else { max_n };
    if cap < 2 { return false; }
    let order: u8[4] = [CC_L,CC_B,CC_G,CC_A];
    let fallback = x64_new_label(a);
    sparse_load_local32(a,vs,offsets,RAX,cur as u32);
    sparse_load_local32(a,vs,offsets,RDX,end as u32);
    // Prove all child indices and byte addresses fit without wrapping.
    x64_cmp_ri(a,false,RDX,cap as i32);
    x64_jcc(a,CC_A,fallback);
    x64_cmp_rr(a,false,RAX,RDX);
    x64_jcc(a,CC_AE,fallback);
    emit_heap_walk(a,order[h.order-0x48],h.base as i32,done);
    x64_bind(a,fallback);
    return true;
}

// Four-byte element at [rbx + index*4 + offset].
fn heap_mem(a: X64Asm&, base: i32, index: u8, value: u8, store: bool = false) {
    x64_rex(a,false,value,index,RBX);
    a.code.push(if store { 0x89 } else { 0x8b });
    x64_modrm_sib_disp(a,value,RBX,index,base,2);
}

// lea dst,[rcx+rcx+delta]
fn heap_child(a: X64Asm&, dst: u8, delta: i32) {
    x64_rex(a,false,dst,RCX,RCX);
    a.code.push(0x8d);
    x64_modrm_sib_disp(a,dst,RCX,RCX,delta);
}

fn emit_heap_walk(a: X64Asm&, cc: u8, base: i32, done: i64) {
    let both = x64_new_label(a);
    let last = x64_new_label(a);
    let fill = x64_new_label(a);
    x64_mov_rr(a,false,RCX,RAX);
    heap_child(a,RCX,1);
    x64_cmp_rr(a,false,RCX,RDX);
    x64_jcc(a,CC_AE,done);
    x64_lea_disp(a,RBX,R12,base);
    heap_mem(a,0,RAX,RDI);
    x64_sub_ri(a,false,RDX,1);
    x64_cmp_rr(a,false,RCX,RDX);
    x64_jcc(a,CC_E,last);
    let pair = x64_new_label(a);
    x64_align16(a);
    x64_bind(a,both);
    heap_mem(a,0,RCX,R11);
    heap_mem(a,4,RCX,R8);
    // When both siblings have two children, fetch both pairs while the
    // sibling comparison is pending. Select the next pair by the same
    // condition as its index, avoiding a serial load dependency.
    heap_child(a,R10,4);
    x64_cmp_rr(a,false,R10,RDX);
    x64_jcc(a,CC_A,pair);
    x64_rex(a,true,RSI,RCX,RBX);
    a.code.push(0x8b);
    x64_modrm_sib_disp(a,RSI,RBX,RCX,4,3);
    x64_rex(a,true,R14,RCX,RBX);
    a.code.push(0x8b);
    x64_modrm_sib_disp(a,R14,RBX,RCX,12,3);
    x64_lea_disp_w(a,false,R9,RCX,1);
    x64_cmp_rr(a,false,R11,R8);
    x64_cmovcc(a,false,cc,R11,R8);
    x64_cmovcc(a,false,cc^1,R9,RCX);
    x64_cmovcc(a,true,cc,RSI,R14);
    x64_cmp_rr(a,false,RDI,R11);
    x64_jcc(a,cc^1,fill);
    heap_mem(a,0,RAX,R11,true);
    x64_mov_rr(a,false,RAX,R9);
    x64_mov_rr(a,false,RCX,R9);
    heap_child(a,RCX,1);
    x64_mov_rr(a,false,R11,RSI);
    x64_mov_rr(a,true,R8,RSI);
    x64_shift_imm(a,true,5,R8,32);
    x64_bind(a,pair);
    x64_lea_disp_w(a,false,R9,RCX,1);
    heap_child(a,R10,1);
    heap_child(a,RSI,3);
    x64_cmp_rr(a,false,R11,R8);
    x64_cmovcc(a,false,cc,R11,R8);
    x64_cmovcc(a,false,cc^1,R9,RCX);
    x64_cmovcc(a,false,cc,R10,RSI);
    x64_cmp_rr(a,false,RDI,R11);
    x64_jcc(a,cc^1,fill);
    heap_mem(a,0,RAX,R11,true);
    x64_mov_rr(a,false,RAX,R9);
    x64_mov_rr(a,false,RCX,R10);
    x64_cmp_rr(a,false,RCX,RDX);
    x64_jcc(a,CC_B,both);
    x64_jcc(a,CC_A,fill);
    x64_bind(a,last);
    heap_mem(a,0,RCX,R11);
    x64_cmp_rr(a,false,RDI,R11);
    x64_jcc(a,cc^1,fill);
    heap_mem(a,0,RAX,R11,true);
    x64_mov_rr(a,false,RAX,RCX);
    x64_bind(a,fill);
    heap_mem(a,0,RAX,RDI,true);
    x64_jmp(a,done);
}

// Check whether a module function is a pure binary-heap sift-down over
// i32[base .. base + 4*end) with strict comparator order in 0x48..0x4b.
fn heap_match_sift(m: const wdec::Module&, fidx: u32, base_out: i64&, order_out: u16&) -> bool {
    if fidx < m.imported_funcs { return false; }
    let bi = (fidx - m.imported_funcs) as i64;
    if bi >= m.bodies.len { return false; }
    let ty = m.subtypes[m.functions[bi]];
    if ty.len1 != 2 || ty.len2 != 0 { return false; }
    if m.val_types[ty.start1].kind != wtype::ValKind.I32 ||
       m.val_types[ty.start1+1].kind != wtype::ValKind.I32 { return false; }
    let body = m.bodies[bi];
    if body.insns_len < 16 { return false; }
    for l in 0..body.locals_len {
        if m.local_types[body.locals_start+l].kind != wtype::ValKind.I32 { return false; }
    }
    let code = m.insns[body.insns_start..body.insns_start+body.insns_len];
    var pos: i64 = 0;
    var root_cur: i64 = 0;
    if code.len >= 3 && code[0].opcode == 0x20 && code[0].a == 0 && code[1].opcode == 0x21 {
        root_cur = code[1].a as i64;
        pos = 2;
    }
    if pos + 13 > code.len || code[pos].opcode != 0x02 || (code[pos].u64_val as! i64) != -64 {
        return false;
    }
    let c = code[pos+1..];
    var h = HeapWalk {};
    if !heap_op(h,c,3) || (c[0].u64_val as! i64) != -64 { return false; }
    let cur = heap_local(h,c,0x20);
    if cur != root_cur || !heap_arg(h,c,0x41,1) || !heap_op(h,c,0x74) ||
       !heap_arg(h,c,0x41,1) || !heap_op(h,c,0x6a) { return false; }
    let child = heap_local(h,c,0x21);
    if child < 0 || !heap_arg(h,c,0x20,child as u32) { return false; }
    let end = heap_local(h,c,0x20);
    if end != 1 || !heap_op(h,c,0x4f) || !heap_arg(h,c,0xd,1) || !heap_arg(h,c,0x20,cur as u32) { return false; }
    let swap = heap_local(h,c,0x21);
    if swap < 0 || !heap_element(h,c,cur as u32,false) { return false; }
    let best = heap_local(h,c,0x21);
    if best < 0 || !heap_element(h,c,child as u32,false) { return false; }
    let left = heap_local(h,c,0x21);
    if left < 0 || !heap_choose(h,c,child as u32,swap as u32,best as u32,left as u32,false) ||
       !heap_index(h,c,child as u32,true) || !heap_arg(h,c,0x20,1) || !heap_op(h,c,0x49) ||
       !heap_op(h,c,4) || (c[h.pos-1].u64_val as! i64) != -64 || !heap_element(h,c,child as u32,true) { return false; }
    let right = heap_local(h,c,0x21);
    if right < 0 || !heap_choose(h,c,child as u32,swap as u32,best as u32,right as u32,true) ||
       !heap_op(h,c,0xb) || !heap_arg(h,c,0x20,swap as u32) || !heap_arg(h,c,0x20,cur as u32) ||
       !heap_op(h,c,0x46) || !heap_arg(h,c,0xd,1) || !heap_element(h,c,cur as u32,false) { return false; }
    let tmp = heap_local(h,c,0x21);
    if tmp < 0 || !heap_element(h,c,cur as u32,false,best) || !heap_element(h,c,swap as u32,false,tmp) ||
       !heap_arg(h,c,0x20,swap as u32) || !heap_arg(h,c,0x21,cur as u32) ||
       !heap_arg(h,c,0xc,0) || !heap_op(h,c,0xb) || !heap_op(h,c,0xb) || !heap_op(h,c,0xb) ||
       h.pos != c.len { return false; }
    let ids: i64[8] = [cur,child,end,swap,best,left,right,tmp];
    for i in ids.len {
        for j in i { if ids[i] == ids[j] { return false; } }
    }
    base_out = h.base;
    order_out = h.order;
    return true;
}

fn heap_mem_at(c: const wdec::Instruction[:], pos: i64, op: u16, base: i64) -> bool {
    return pos < c.len && c[pos].opcode == op && c[pos].b == 0 && (c[pos].u64_val as i64) == base;
}

// Recognize an in-place binary heapsort (build-heap + extract-all calling a
// verified heap_walk sift_down) on i32[base .. base + 4*n). When n is in
// [2..8192], in-bounds, stack headroom suffices, and the 11-bit MSB histogram
// has max bucket <= 32, sort directly via 11-bit MSB radix + fused insertion
// sort (or direct insertion sort for n <= 48). Any guard miss falls through
// to the untouched original heapsort loops.
fn heap_sort_region(a: X64Asm&, vs: X64VState&, m: const wdec::Module&, ip: i64, end_ip: i64,
                    offsets: const i32[:], has_stack_floor: bool,
                    done_ip: i64&, done_lbl: i64&) {
    let c = m.insns[ip..end_ip];
    if c.len < 40 { return; }
    var h = HeapWalk {};
    // Build heap: i = n >> 1; block { loop { br_if 1 (i == 0); i -= 1; call sift(i, n); br 0 } }
    let n_loc = heap_local(h, c, 0x20);
    if n_loc < 0 || !heap_arg(h, c, 0x41, 1) || !heap_op(h, c, 0x76) { return; }
    let i_loc = heap_local(h, c, 0x21);
    if i_loc < 0 || !heap_op(h, c, 0x02) || (c[h.pos-1].u64_val as! i64) != -64 ||
       !heap_op(h, c, 0x03) || (c[h.pos-1].u64_val as! i64) != -64 ||
       !heap_arg(h, c, 0x20, i_loc as u32) || !heap_op(h, c, 0x45) || !heap_arg(h, c, 0x0d, 1) ||
       !heap_arg(h, c, 0x20, i_loc as u32) || !heap_arg(h, c, 0x41, 1) || !heap_op(h, c, 0x6b) { return; }
    if heap_arg(h, c, 0x21, i_loc as u32) {
        if !heap_arg(h, c, 0x20, i_loc as u32) { return; }
    } else if !heap_arg(h, c, 0x22, i_loc as u32) { return; }
    if !heap_arg(h, c, 0x20, n_loc as u32) || !heap_op(h, c, 0x10) { return; }
    let sift_fidx = c[h.pos-1].a;
    if !heap_arg(h, c, 0x0c, 0) || !heap_op(h, c, 0x0b) || !heap_op(h, c, 0x0b) { return; }

    var base: i64 = 0;
    var order: u16 = 0;
    if !heap_match_sift(m, sift_fidx, base, order) || vs.min_mem0_bytes <= (base as u64) { return; }

    // Extract phase: end = n; block { loop { end -= 1; br_if 1 (end == 0); swap(0, end); call sift(0, end); br 0 } }
    if !heap_arg(h, c, 0x20, n_loc as u32) { return; }
    let end_loc = heap_local(h, c, 0x21);
    if end_loc < 0 || !heap_op(h, c, 0x02) || (c[h.pos-1].u64_val as! i64) != -64 ||
       !heap_op(h, c, 0x03) || (c[h.pos-1].u64_val as! i64) != -64 ||
       !heap_arg(h, c, 0x20, end_loc as u32) || !heap_arg(h, c, 0x41, 1) || !heap_op(h, c, 0x6b) { return; }
    if heap_arg(h, c, 0x21, end_loc as u32) {
        if !heap_arg(h, c, 0x20, end_loc as u32) { return; }
    } else if !heap_arg(h, c, 0x22, end_loc as u32) { return; }
    if !heap_op(h, c, 0x45) || !heap_arg(h, c, 0x0d, 1) { return; }
    // tmp = mem[base + 0]
    if !heap_arg(h, c, 0x41, 0) || !heap_mem_at(c, h.pos, 0x28, base) { return; }
    h.pos += 1;
    let tmp_loc = heap_local(h, c, 0x21);
    if tmp_loc < 0 { return; }
    // mem[base + 0] = mem[base + (end << 2)]
    if !heap_arg(h, c, 0x41, 0) || !heap_arg(h, c, 0x20, end_loc as u32) ||
       !heap_arg(h, c, 0x41, 2) || !heap_op(h, c, 0x74) ||
       !heap_mem_at(c, h.pos, 0x28, base) { return; }
    h.pos += 1;
    if !heap_mem_at(c, h.pos, 0x36, base) { return; }
    h.pos += 1;
    // mem[base + (end << 2)] = tmp
    if !heap_arg(h, c, 0x20, end_loc as u32) || !heap_arg(h, c, 0x41, 2) ||
       !heap_op(h, c, 0x74) || !heap_arg(h, c, 0x20, tmp_loc as u32) ||
       !heap_mem_at(c, h.pos, 0x36, base) { return; }
    h.pos += 1;
    // call sift(0, end); br 0; end; end
    if !heap_arg(h, c, 0x41, 0) || !heap_arg(h, c, 0x20, end_loc as u32) ||
       !heap_arg(h, c, 0x10, sift_fidx) || !heap_arg(h, c, 0x0c, 0) ||
       !heap_op(h, c, 0x0b) || !heap_op(h, c, 0x0b) { return; }

    let lids: i64[4] = [n_loc, i_loc, end_loc, tmp_loc];
    for ii in 4 {
        if !vs_is_scalar_local(offsets, lids[ii] as u32) { return; }
        for jj in ii { if lids[ii] == lids[jj] { return; } }
    }
    let max_n = (vs.min_mem0_bytes - (base as u64)) / 4;
    let cap = if max_n > 8192 { 8192 as u64 } else { max_n };
    if cap < 2 { return; }

    // Ordering tables indexed by order - 0x48 (lt_s, lt_u, gt_s, gt_u).
    let xor_masks: u32[4] = [0x80000000, 0, 0x7fffffff, 0xffffffff];
    let ok_ccs: u8[4] = [CC_LE, CC_BE, CC_GE, CC_AE];
    let xmask = xor_masks[order - 0x48];
    let cc_ok = ok_ccs[order - 0x48];

    vs_flush(a, vs, offsets, true);
    vs_gpcache_clear(vs);
    vs_vcache_clear(vs);

    let fallback = x64_new_label(a);
    let done = x64_new_label(a);
    let small_path = x64_new_label(a);
    let check_stack = x64_new_label(a);
    let ins_entry = x64_new_label(a);
    let abort_fb = x64_new_label(a);

    sparse_load_local32(a, vs, offsets, RAX, n_loc as u32);
    x64_cmp_ri(a, false, RAX, 2);
    x64_jcc(a, CC_B, fallback);
    x64_cmp_ri(a, false, RAX, cap as i32);
    x64_jcc(a, CC_A, fallback);

    // RDX = dynamic stack frame size (0 for small_path n <= 48; 4096 + align16(4*n) for radix).
    x64_xor_rr(a, false, RDX, RDX);
    x64_cmp_ri(a, false, RAX, 48);
    x64_jcc(a, CC_BE, check_stack);
    x64_mov_rr(a, false, RDX, RAX);
    x64_shift_imm(a, false, 4, RDX, 2);
    x64_add_ri(a, false, RDX, 4111);
    x64_alu_ri(a, false, 4, RDX, -16);

    x64_bind(a, check_stack);
    if has_stack_floor {
        x64_mov_rr(a, true, RCX, RSP);
        x64_sub_rr(a, true, RCX, RDX);
        x64_sub_ri(a, true, RCX, XL_STACK_MARGIN + 256);
        x64_alu_rm(a, true, 0x3B, RCX, R15, XL_FLOOR);
        x64_jcc(a, CC_B, fallback);
    }

    // Borrow registers safely; RBP stays untouched.
    x64_push(a, RBX);
    x64_push(a, R8);
    x64_push(a, R9);
    x64_push(a, R10);
    x64_push(a, RSI);
    x64_push(a, R14);
    x64_mov_rr(a, true, R14, RDX);
    x64_sub_rr(a, true, RSP, R14);
    x64_lea_disp(a, RBX, R12, base as i32);
    x64_mov_rr(a, false, R10, RAX);

    x64_test_rr(a, false, R14, R14);
    x64_jcc(a, CC_E, small_path);

    // 1. Zero 4096-byte u16 count table at [rsp .. rsp+4096).
    x64_xor_rr(a, false, RCX, RCX);
    let zero_lp = x64_new_label(a);
    if a.isa >= 3 {
        a.code.append([0xc5, 0xfd, 0xef, 0xc0]); // vpxor ymm0, ymm0, ymm0
        x64_bind(a, zero_lp);
        a.code.append([0xc5, 0xfe, 0x7f, 0x04, 0x0c]);       // vmovdqu [rsp+rcx], ymm0
        a.code.append([0xc5, 0xfe, 0x7f, 0x44, 0x0c, 0x20]); // vmovdqu [rsp+rcx+32], ymm0
        x64_add_ri(a, false, RCX, 64);
        x64_cmp_ri(a, false, RCX, 4096);
        x64_jcc(a, CC_B, zero_lp);
        a.code.append([0xc5, 0xf8, 0x77]); // vzeroupper
    } else {
        a.code.append([0x66, 0x0f, 0xef, 0xc0]); // pxor xmm0, xmm0
        x64_bind(a, zero_lp);
        a.code.append([0xf3, 0x0f, 0x7f, 0x04, 0x0c]);       // movdqu [rsp+rcx], xmm0
        a.code.append([0xf3, 0x0f, 0x7f, 0x44, 0x0c, 0x10]); // movdqu [rsp+rcx+16], xmm0
        x64_add_ri(a, false, RCX, 32);
        x64_cmp_ri(a, false, RCX, 4096);
        x64_jcc(a, CC_B, zero_lp);
    }

    // 2. Histogram a[0..n) into u16 cnt[2048] (2x unrolled, a[] untouched).
    x64_xor_rr(a, false, RCX, RCX);
    x64_lea_disp_w(a, false, R9, R10, -1);
    let hist2 = x64_new_label(a);
    let hist_tail = x64_new_label(a);
    x64_bind(a, hist2);
    a.code.append([0x8b, 0x04, 0x8b]);       // mov eax, [rbx+rcx*4]
    a.code.append([0x8b, 0x54, 0x8b, 0x04]); // mov edx, [rbx+rcx*4+4]
    if xmask != 0 {
        x64_alu_ri(a, false, 6, RAX, xmask as! i32);
        x64_alu_ri(a, false, 6, RDX, xmask as! i32);
    }
    x64_shift_imm(a, false, 5, RAX, 21);
    x64_shift_imm(a, false, 5, RDX, 21);
    a.code.append([0x66, 0x83, 0x04, 0x44, 0x01]); // add word [rsp+rax*2], 1
    a.code.append([0x66, 0x83, 0x04, 0x54, 0x01]); // add word [rsp+rdx*2], 1
    x64_add_ri(a, false, RCX, 2);
    x64_cmp_rr(a, false, RCX, R9);
    x64_jcc(a, CC_B, hist2);
    x64_cmp_rr(a, false, RCX, R10);
    x64_jcc(a, CC_AE, hist_tail);
    a.code.append([0x8b, 0x04, 0x8b]);
    if xmask != 0 { x64_alu_ri(a, false, 6, RAX, xmask as! i32); }
    x64_shift_imm(a, false, 5, RAX, 21);
    a.code.append([0x66, 0x83, 0x04, 0x44, 0x01]);
    x64_bind(a, hist_tail);

    // 3. Exclusive prefix sum (2x unrolled) + max bucket size guard (max <= 31 <=> OR <= 31).
    x64_xor_rr(a, false, RCX, RCX);
    x64_xor_rr(a, false, RDX, RDX);
    x64_xor_rr(a, false, R8, R8);
    let pref_lp = x64_new_label(a);
    x64_bind(a, pref_lp);
    a.code.append([0x0f, 0xb7, 0x04, 0x4c]);       // movzx eax, word [rsp+rcx*2]
    a.code.append([0x0f, 0xb7, 0x7c, 0x4c, 0x02]); // movzx edi, word [rsp+rcx*2+2]
    x64_or_rr(a, false, R8, RAX);
    x64_or_rr(a, false, R8, RDI);
    a.code.append([0x66, 0x89, 0x14, 0x4c]);       // mov word [rsp+rcx*2], dx
    x64_add_rr(a, false, RDX, RAX);
    a.code.append([0x66, 0x89, 0x54, 0x4c, 0x02]); // mov word [rsp+rcx*2+2], dx
    x64_add_rr(a, false, RDX, RDI);
    x64_add_ri(a, false, RCX, 2);
    x64_cmp_ri(a, false, RCX, 2048);
    x64_jcc(a, CC_B, pref_lp);
    x64_cmp_ri(a, false, R8, 31);
    x64_jcc(a, CC_A, abort_fb);

    // 4. Scatter a[0..n) -> tmp[0..n) at RSI = rsp + 4096 (2x unrolled).
    x64_lea_disp(a, RSI, RSP, 4096);
    x64_xor_rr(a, false, RCX, RCX);
    x64_lea_disp_w(a, false, R9, R10, -1);
    let scat2 = x64_new_label(a);
    let scat_tail = x64_new_label(a);
    x64_bind(a, scat2);
    a.code.append([0x8b, 0x04, 0x8b]);             // mov eax, [rbx+rcx*4]
    a.code.append([0x44, 0x8b, 0x5c, 0x8b, 0x04]); // mov r11d, [rbx+rcx*4+4]
    x64_mov_rr(a, false, RDX, RAX);
    if xmask != 0 { x64_alu_ri(a, false, 6, RDX, xmask as! i32); }
    x64_shift_imm(a, false, 5, RDX, 21);
    a.code.append([0x0f, 0xb7, 0x3c, 0x54]);       // movzx edi, word [rsp+rdx*2]
    x64_lea_disp_w(a, false, R8, RDI, 1);
    a.code.append([0x66, 0x44, 0x89, 0x04, 0x54]); // mov word [rsp+rdx*2], r8w
    a.code.append([0x89, 0x04, 0xbe]);             // mov [rsi+rdi*4], eax
    x64_mov_rr(a, false, RDX, R11);
    if xmask != 0 { x64_alu_ri(a, false, 6, RDX, xmask as! i32); }
    x64_shift_imm(a, false, 5, RDX, 21);
    a.code.append([0x0f, 0xb7, 0x3c, 0x54]);       // movzx edi, word [rsp+rdx*2]
    x64_lea_disp_w(a, false, R8, RDI, 1);
    a.code.append([0x66, 0x44, 0x89, 0x04, 0x54]); // mov word [rsp+rdx*2], r8w
    a.code.append([0x44, 0x89, 0x1c, 0xbe]);       // mov [rsi+rdi*4], r11d
    x64_add_ri(a, false, RCX, 2);
    x64_cmp_rr(a, false, RCX, R9);
    x64_jcc(a, CC_B, scat2);
    x64_cmp_rr(a, false, RCX, R10);
    x64_jcc(a, CC_AE, scat_tail);
    a.code.append([0x8b, 0x04, 0x8b]);
    x64_mov_rr(a, false, RDX, RAX);
    if xmask != 0 { x64_alu_ri(a, false, 6, RDX, xmask as! i32); }
    x64_shift_imm(a, false, 5, RDX, 21);
    a.code.append([0x0f, 0xb7, 0x3c, 0x54]);
    x64_lea_disp_w(a, false, R8, RDI, 1);
    a.code.append([0x66, 0x44, 0x89, 0x04, 0x54]);
    a.code.append([0x89, 0x04, 0xbe]);
    x64_bind(a, scat_tail);
    x64_jmp(a, ins_entry);

    x64_bind(a, small_path);
    x64_mov_rr(a, true, RSI, RBX);

    // 5. Fused branchless-1-step insertion sort from RSI[0..n) directly into RBX[0..n).
    //    Maintains R8d = a[i-2] (already stored at RBX[i-2]) and R11d = a[i-1] (in reg),
    //    eliminating store-to-load forwarding stalls and branch mispredicts on size<=2 buckets.
    x64_bind(a, ins_entry);
    let ins_outer = x64_new_label(a);
    let ins_slow = x64_new_label(a);
    let ins_shift = x64_new_label(a);
    let ins_place = x64_new_label(a);
    let ins_next = x64_new_label(a);
    let ins_done = x64_new_label(a);
    x64_mov_rm(a, false, R8, RSI, 0);
    x64_mov_rm(a, false, RAX, RSI, 4);
    x64_mov_rr(a, false, R11, R8);
    x64_cmp_rr(a, false, R8, RAX);
    x64_cmovcc(a, false, cc_ok, R11, RAX);
    x64_cmovcc(a, false, cc_ok ^ 1, R8, RAX);
    x64_mov_mr(a, false, RBX, 0, R8);
    x64_mov_ri32(a, RCX, 2);
    x64_cmp_rr(a, true, RCX, R10);
    x64_jcc(a, CC_AE, ins_done);

    x64_bind(a, ins_outer);
    a.code.append([0x8b, 0x04, 0x8e]);             // mov eax, [rsi+rcx*4]
    x64_cmp_rr(a, false, R8, RAX);
    x64_jcc(a, cc_ok ^ 1, ins_slow);
    x64_mov_rr(a, false, RDX, R11);
    x64_cmp_rr(a, false, R11, RAX);
    x64_cmovcc(a, false, cc_ok, R11, RAX);
    x64_cmovcc(a, false, cc_ok ^ 1, RDX, RAX);
    a.code.append([0x89, 0x54, 0x8b, 0xfc]);       // mov [rbx+rcx*4-4], edx
    x64_mov_rr(a, false, R8, RDX);
    x64_bind(a, ins_next);
    x64_add_ri(a, true, RCX, 1);
    x64_cmp_rr(a, true, RCX, R10);
    x64_jcc(a, CC_B, ins_outer);
    x64_jmp(a, ins_done);

    x64_bind(a, ins_slow);
    a.code.append([0x44, 0x89, 0x44, 0x8b, 0xfc]); // mov [rbx+rcx*4-4], r8d
    x64_lea_disp(a, RDX, RCX, -3);
    x64_test_rr(a, true, RDX, RDX);
    x64_jcc(a, 8, ins_place); // JS (when i == 2)
    x64_bind(a, ins_shift);
    a.code.append([0x8b, 0x3c, 0x93]);             // mov edi, [rbx+rdx*4]
    x64_cmp_rr(a, false, RDI, RAX);
    x64_jcc(a, cc_ok, ins_place);
    a.code.append([0x89, 0x7c, 0x93, 0x04]);       // mov [rbx+rdx*4+4], edi
    x64_sub_ri(a, true, RDX, 1);
    x64_jcc(a, 9, ins_shift); // JNS
    x64_bind(a, ins_place);
    a.code.append([0x89, 0x44, 0x93, 0x04]);       // mov [rbx+rdx*4+4], eax
    x64_jmp(a, ins_next);

    x64_bind(a, ins_done);
    a.code.append([0x46, 0x89, 0x5c, 0x93, 0xfc]); // mov [rbx+r10*4-4], r11d

    // 6. Reconstruct exact post-heapsort local values: i = 0, end = 0, tmp = a[1].
    x64_mov_rm(a, false, R11, RBX, 4);
    x64_add_rr(a, true, RSP, R14);
    x64_pop(a, R14);
    x64_pop(a, RSI);
    x64_pop(a, R10);
    x64_pop(a, R9);
    x64_pop(a, R8);
    x64_pop(a, RBX);
    x64_xor_rr(a, false, RAX, RAX);
    sparse_store_local32(a, vs, offsets, i_loc as u32, RAX);
    sparse_store_local32(a, vs, offsets, end_loc as u32, RAX);
    sparse_store_local32(a, vs, offsets, tmp_loc as u32, R11);
    x64_jmp(a, done);

    x64_bind(a, abort_fb);
    x64_add_rr(a, true, RSP, R14);
    x64_pop(a, R14);
    x64_pop(a, RSI);
    x64_pop(a, R10);
    x64_pop(a, R9);
    x64_pop(a, R8);
    x64_pop(a, RBX);

    x64_bind(a, fallback);
    done_ip = ip + h.pos;
    done_lbl = done;
}
