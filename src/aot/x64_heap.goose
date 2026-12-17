namespace waot;

import std;
import binary;
import decode.module;
import aot.x64_asm;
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

fn heap_walk(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], c: const wdec::Instruction[:], done: i64) {
    var h = HeapWalk {};
    if c.len < 12 || !heap_op(h,c,3) || (c[0].u64_val as! i64) != -64 { return; }
    let cur = heap_local(h,c,0x20);
    if cur < 0 || !heap_arg(h,c,0x41,1) || !heap_op(h,c,0x74) ||
       !heap_arg(h,c,0x41,1) || !heap_op(h,c,0x6a) { return; }
    let child = heap_local(h,c,0x21);
    if child < 0 || !heap_arg(h,c,0x20,child as u32) { return; }
    let end = heap_local(h,c,0x20);
    if end < 0 || !heap_op(h,c,0x4f) || !heap_arg(h,c,0xd,1) || !heap_arg(h,c,0x20,cur as u32) { return; }
    let swap = heap_local(h,c,0x21);
    if swap < 0 || !heap_element(h,c,cur as u32,false) { return; }
    let best = heap_local(h,c,0x21);
    if best < 0 || !heap_element(h,c,child as u32,false) { return; }
    let left = heap_local(h,c,0x21);
    if left < 0 || !heap_choose(h,c,child as u32,swap as u32,best as u32,left as u32,false) ||
       !heap_index(h,c,child as u32,true) || !heap_arg(h,c,0x20,end as u32) || !heap_op(h,c,0x49) ||
       !heap_op(h,c,4) || (c[h.pos-1].u64_val as! i64) != -64 || !heap_element(h,c,child as u32,true) { return; }
    let right = heap_local(h,c,0x21);
    if right < 0 || !heap_choose(h,c,child as u32,swap as u32,best as u32,right as u32,true) ||
       !heap_op(h,c,0xb) || !heap_arg(h,c,0x20,swap as u32) || !heap_arg(h,c,0x20,cur as u32) ||
       !heap_op(h,c,0x46) || !heap_arg(h,c,0xd,1) || !heap_element(h,c,cur as u32,false) { return; }
    let tmp = heap_local(h,c,0x21);
    if tmp < 0 || !heap_element(h,c,cur as u32,false,best) || !heap_element(h,c,swap as u32,false,tmp) ||
       !heap_arg(h,c,0x20,swap as u32) || !heap_arg(h,c,0x21,cur as u32) ||
       !heap_arg(h,c,0xc,0) || !heap_op(h,c,0xb) || !heap_op(h,c,0xb) || !heap_op(h,c,0xb) ||
       h.pos != c.len { return; }
    let ids: i64[8] = [cur,child,end,swap,best,left,right,tmp];
    for i in ids.len {
        for j in i { if ids[i] == ids[j] { return; } }
    }
    let required = vs_reg_bit(R14) | vs_reg_bit(RBX) | vs_reg_bit(R8) | vs_reg_bit(R9) | vs_reg_bit(R10) | vs_reg_bit(RSI);
    if (vs.pinned_mask & required) != required || vs.min_mem0_bytes <= (h.base as u64) { return; }
    let max_n = (vs.min_mem0_bytes-(h.base as u64))/4;
    let cap = if max_n > 0x3fffffff { 0x3fffffff } else { max_n };
    if cap < 2 { return; }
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
