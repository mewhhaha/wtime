namespace waot;

import std;
import binary;
import types.types;
import decode.module;
import validate.validator;
import aot.x64_asm;
import aot.x64_tables;
import aot.store_layout;
import aot.store_cont;
import aot.store_segments;
import aot.store_gc;
import aot.native_exceptions;

// Standalone modules have no Store callback. The instance owns two
// demand-paged spaces in the same compressed-reference window. State:
// cursor, allocation limit, window base, active base, inactive base.
let NATIVE_HEAP_MAX: u64 = 268435456;
let NATIVE_HEAP_INIT: i32 = 4194304;

fn native_gc_addr(a: X64Asm&, reg: u8, offset: i64) {
    if a.native_program { x64_mov_rodata_addr(a,reg,offset); }
    else { x64_lea_rip(a,reg,2,offset); }
}

// Place a link and two map pointers directly above the operand stack.
// Maps store signed byte offsets from the link. Locals share one map
// across all call sites, even for programs with many large frames.
fn native_gc_enter(a: X64Asm&, slot: i32, locals: const u32[:]) {
    if a.native_collect < 0 { return; }
    let off = a.rodata.len;
    binary::write_u32le(a.rodata,locals.len as u32);
    for root in locals { binary::write_i32le(a.rodata,-slot-(root as i32)); }
    x64_mov_rm(a,true,RAX,R15,a.gc_state+16);
    x64_sub_ri(a,true,RSP,24);
    x64_mov_mr(a,true,RSP,0,RAX);
    native_gc_addr(a,RAX,off);
    x64_mov_mr(a,true,RSP,8,RAX);
    x64_mov_mr(a,true,R15,a.gc_state+16,RSP);
}

fn native_gc_leave(a: X64Asm&, slot: i32) {
    if a.native_collect < 0 { return; }
    x64_mov_rm(a,true,R10,RBP,slot);
    x64_mov_mr(a,true,R15,a.gc_state+16,R10);
}

fn native_gc_map(a: X64Asm&, m: const wdec::Module&, ip: i64, slot: i32) -> bool {
    let ins = m.insns[ip];
    let op = ins.opcode;
    if op != 0x10 && op != 0x11 && op != 0x14 && op != 0xfb00 && op != 0xfb01 &&
       op != 0xfb20 && op != 0xfb21 && op != 0xfb1a && (op < 0xfb06 || op > 0xfb0a) { return true; }
    // Functions can be reordered by the profile. The validator emits
    // maps in original instruction order.
    var lo: i64 = 0;
    var hi = m.root_maps.len;
    while lo < hi {
        let mid = (lo+hi)/2;
        if m.root_maps[mid].instruction < ip { lo = mid+1; } else { hi = mid; }
    }
    if lo == m.root_maps.len || m.root_maps[lo].instruction != ip { return false; }
    let layout = m.root_maps[lo];
    // Defined callees trace their own parameters. A tail transfer can
    // reuse the caller's argument slots for non-reference values.
    var skip: u32 = 0;
    if op == 0x10 && ins.a >= m.imported_funcs {
        let id,_ = wdec::mod_func_type_idx(m,ins.a);
        let ty = m.subtypes[id];
        skip = x64_value_slots(m,ty.start1,ty.len1) as u32;
    } else if op == 0x11 || op == 0x14 {
        let ty = m.subtypes[ins.a];
        skip = 1+(x64_value_slots(m,ty.start1,ty.len1) as u32);
    } else if op == 0xfb1a { skip = 1; } // consumed non-pointer host token
    var first = layout.start;
    while first < layout.end && m.root_words[first] < skip { first += 1; }
    let off = a.rodata.len;
    binary::write_u32le(a.rodata,(layout.end-first) as u32);
    for word in m.root_words[first..layout.end] {
        binary::write_i32le(a.rodata,8*((word as i32)-(layout.words as i32)));
    }
    native_gc_addr(a,RAX,off);
    x64_mov_mr(a,true,RBP,slot+16,RAX);
    return true;
}

// One record per type: fixed bytes, element stride, offset list, count.
// A count of UINT32_MAX means a packed vector of managed references.
fn native_gc_metadata(a: X64Asm&, m: const wdec::Module&, plan: const StorePlan&) -> i64 {
    let base = a.rodata.len;
    var fields: u8[>..] = [];
    for ty in m.subtypes {
        let start = fields.len;
        var size: u32 = 8;
        var stride: u32 = 0;
        var count: u32 = 0;
        if ty.comp_kind == wtype::CompositeKind.Struct {
            size = struct_bytes(m,ty,plan.fields);
            if ty.has_descriptor { binary::write_u32le(fields,8); }
            for j in ty.len1 {
                let idx = ty.start1+j;
                if gc_compressed(m,m.fields[idx].storage) { binary::write_u32le(fields,plan.fields[idx]); }
            }
            count = ((fields.len-start)/4) as u32;
        } else if ty.comp_kind == wtype::CompositeKind.Array {
            let storage = m.fields[ty.start1].storage;
            stride = gc_width(m,storage);
            if gc_compressed(m,storage) { count = 0xffffffff; }
        }
        binary::write_u32le(a.rodata,size);
        binary::write_u32le(a.rodata,stride);
        binary::write_u32le(a.rodata,(16*m.subtypes.len+start) as u32);
        binary::write_u32le(a.rodata,count);
    }
    a.rodata.append(fields);
    return base;
}

// RSI points at an object. Return size in RCX and layout in RDX.
// Only RCX, RDX and RDI are scratch, keeping RAX for the forwarding word.
fn native_gc_size(a: X64Asm&, meta: i64) {
    let typed = x64_new_label(a);
    let done = x64_new_label(a);
    x64_mov_rm(a,false,RDX,RSI,0);
    x64_cmp_ri(a,false,RDX,4);
    x64_jcc(a,CC_NE,typed);
    x64_mov_ri32(a,RCX,16);
    x64_mov_ri32(a,RDX,0);
    x64_ret(a);
    x64_bind(a,typed);
    x64_shift_imm(a,false,5,RDX,3);
    x64_shift_imm(a,true,4,RDX,4);
    native_gc_addr(a,RDI,meta);
    x64_add_rr(a,true,RDX,RDI);
    x64_mov_rm(a,false,RCX,RDX,0);
    x64_mov_rm(a,false,RDI,RDX,4);
    x64_test_rr(a,false,RDI,RDI);
    x64_jcc(a,CC_E,done);
    x64_mov_rm(a,false,RCX,RSI,4);
    x64_imul_rr(a,true,RCX,RDI);
    x64_add_ri(a,true,RCX,15);
    x64_mov_ri64(a,RDI,0xfffffffffffffff8);
    x64_and_rr(a,true,RCX,RDI);
    x64_bind(a,done);
    x64_ret(a);
}

// Forward RAX once. The low bit of a live object header is always zero.
// Preserves R8..R15 so root and field iterators can call it directly.
fn native_gc_forward(a: X64Asm&, size: i64) {
    let done = x64_new_label(a);
    let copy = x64_new_label(a);
    x64_cmp_rr(a,true,RAX,R13);
    x64_jcc(a,CC_B,done);
    x64_cmp_rr(a,true,RAX,R14);
    x64_jcc(a,CC_AE,done);
    x64_mov_ri32(a,RCX,7);
    x64_test_rr(a,false,RAX,RCX);
    x64_jcc(a,CC_NE,done);
    x64_mov_rm(a,true,RDX,RAX,0);
    x64_mov_ri32(a,RCX,1);
    x64_test_rr(a,false,RDX,RCX);
    x64_jcc(a,CC_E,copy);
    x64_lea_disp(a,RAX,RDX,-1);
    x64_ret(a);
    x64_bind(a,copy);
    x64_mov_rr(a,true,RSI,RAX);
    x64_call(a,size);
    x64_mov_rr(a,true,RDI,RBX);
    a.code.append("\xf3\xa4"); // rep movsb
    x64_lea_disp(a,RDX,RBX,1);
    x64_mov_mr(a,true,RAX,0,RDX);
    x64_mov_rr(a,true,RAX,RBX);
    x64_mov_rr(a,true,RBX,RDI);
    x64_bind(a,done);
    x64_ret(a);
}

fn native_gc_root(a: X64Asm&, forward: i64, base: u8, off: i32) {
    x64_mov_rm(a,true,RAX,base,off);
    x64_call(a,forward);
    x64_mov_mr(a,true,base,off,RAX);
}

// R8 is the base of a contiguous range of full-width roots, R9 its count.
fn native_gc_range(a: X64Asm&, forward: i64) {
    let next = x64_new_label(a);
    let done = x64_new_label(a);
    x64_test_rr(a,true,R9,R9);
    x64_jcc(a,CC_E,done);
    x64_bind(a,next);
    native_gc_root(a,forward,R8,0);
    x64_add_ri(a,true,R8,8);
    x64_sub_ri(a,true,R9,1);
    x64_jcc(a,CC_NE,next);
    x64_bind(a,done);
}

fn native_gc_frames(a: X64Asm&, forward: i64) {
    let frame = x64_new_label(a);
    let end = x64_new_label(a);
    x64_mov_rm(a,true,R8,R15,a.gc_state+16);
    x64_bind(a,frame);
    x64_test_rr(a,true,R8,R8);
    x64_jcc(a,CC_E,end);
    for i in 2 {
        let next = x64_new_label(a);
        let done = x64_new_label(a);
        x64_mov_rm(a,true,R9,R8,8+8*(i as i32));
        x64_mov_rm(a,false,R10,R9,0);
        x64_test_rr(a,false,R10,R10);
        x64_jcc(a,CC_E,done);
        x64_bind(a,next);
        x64_mov_rm(a,false,R11,R9,4);
        x64_movsx_r32(a,R11,R11);
        x64_add_rr(a,true,R11,R8);
        native_gc_root(a,forward,R11,0);
        x64_add_ri(a,true,R9,4);
        x64_sub_ri(a,false,R10,1);
        x64_jcc(a,CC_NE,next);
        x64_bind(a,done);
    }
    x64_mov_rm(a,true,R8,R8,0);
    x64_jmp(a,frame);
    x64_bind(a,end);
}

fn native_gc_instance(a: X64Asm&, m: const wdec::Module&, plan: const StorePlan&, forward: i64) {
    let base: i32 = if a.native_program { 1024 } else { 128 };
    for g,i in m.globals {
        if wval::traced_value(m,g.ty.value) {
            native_gc_root(a,forward,R15,base+8*((m.imported_globals+i) as i32));
        }
    }
    for table,i in m.tables {
        if !wval::traced_value(m,wtype::vt_ref(table.ty.element)) { continue; }
        x64_table_base(a,m,i);
        x64_mov_rr(a,true,R8,RDI);
        x64_table_len(a,i as u32,R9);
        native_gc_range(a,forward);
    }
    for el,i in m.elements {
        if plan.elem_offsets[i] < 0 || !wval::traced_value(m,wtype::vt_ref(el.ref_type)) { continue; }
        let dropped = x64_new_label(a);
        x64_mov_ri32(a,RDX,segment_base(a,m)+(i as u32));
        x64_load_idx8_zx(a,RAX,R15,RDX);
        x64_test_rr(a,false,RAX,RAX);
        x64_jcc(a,CC_NE,dropped);
        x64_mov_rm(a,true,R8,R15,a.gc_elements);
        x64_add_ri(a,true,R8,plan.elem_offsets[i] as i32);
        x64_mov_ri32(a,R9,el.items_len as u32);
        native_gc_range(a,forward);
        x64_bind(a,dropped);
    }
    // Exception references are arena offsets. An old exception can be
    // rethrown, so retain all payload roots for the arena's lifetime.
    if !a.exceptions { return; }
    let record = x64_new_label(a);
    let end = x64_new_label(a);
    x64_mov_rm(a,true,R8,R15,a.exception_offset);
    x64_mov_rm(a,true,R9,R8,0);
    x64_add_ri(a,true,R8,NATIVE_EXN_HEADER as i32);
    x64_add_rr(a,true,R9,R8);
    x64_bind(a,record);
    x64_cmp_rr(a,true,R8,R9);
    x64_jcc(a,CC_AE,end);
    x64_mov_rm(a,false,R10,R8,0);
    for i in wdec::mod_total_tags(m) {
        let miss = x64_new_label(a);
        let tag,_ = wdec::mod_tag_type(m,i as u32);
        let ty = m.subtypes[tag.function];
        var offsets: i32[>..] = [];
        let size = store_payload(m,ty,offsets);
        x64_cmp_ri(a,false,R10,i as i32);
        x64_jcc(a,CC_NE,miss);
        for off,j in offsets {
            if wval::traced_value(m,m.val_types[ty.start1+j]) { native_gc_root(a,forward,R8,off); }
        }
        x64_add_ri(a,true,R8,size);
        x64_jmp(a,record);
        x64_bind(a,miss);
    }
    x64_bind(a,end);
}

// Rewrite one compressed field at R11. Null and tagged immediates have
// no outgoing edges. Both spaces use the same compression base.
fn native_gc_field(a: X64Asm&, forward: i64) {
    let done = x64_new_label(a);
    x64_mov_rm(a,false,RAX,R11,0);
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_E,done);
    x64_mov_ri32(a,RCX,3);
    x64_test_rr(a,false,RAX,RCX);
    x64_jcc(a,CC_NE,done);
    x64_mov_rm(a,true,RCX,RBP,16);
    x64_add_rr(a,true,RAX,RAX);
    x64_add_rr(a,true,RAX,RCX);
    x64_call(a,forward);
    x64_shift_imm(a,true,5,RAX,1);
    x64_mov_mr(a,false,R11,0,RAX);
    x64_bind(a,done);
}

fn native_gc_scan(a: X64Asm&, meta: i64, size: i64, forward: i64) {
    let scan = x64_new_label(a);
    let array = x64_new_label(a);
    let elem = x64_new_label(a);
    let field = x64_new_label(a);
    let advance = x64_new_label(a);
    let done = x64_new_label(a);
    x64_bind(a,scan);
    x64_cmp_rr(a,true,R12,RBX);
    x64_jcc(a,CC_AE,done);
    x64_mov_rr(a,true,RSI,R12);
    x64_call(a,size);
    x64_mov_rr(a,true,R10,R12);
    x64_add_rr(a,true,R10,RCX);
    x64_test_rr(a,true,RDX,RDX);
    x64_jcc(a,CC_E,advance);
    x64_mov_rm(a,false,R9,RDX,12);
    x64_test_rr(a,false,R9,R9);
    x64_jcc(a,CC_E,advance);
    x64_cmp_ri(a,false,R9,-1);
    x64_jcc(a,CC_E,array);
    x64_mov_rm(a,false,R8,RDX,8);
    native_gc_addr(a,RCX,meta);
    x64_add_rr(a,true,R8,RCX);
    x64_bind(a,field);
    x64_mov_rm(a,false,R11,R8,0);
    x64_add_rr(a,true,R11,R12);
    native_gc_field(a,forward);
    x64_add_ri(a,true,R8,4);
    x64_sub_ri(a,false,R9,1);
    x64_jcc(a,CC_NE,field);
    x64_jmp(a,advance);
    x64_bind(a,array);
    x64_mov_rm(a,false,R9,R12,4);
    x64_test_rr(a,false,R9,R9);
    x64_jcc(a,CC_E,advance);
    x64_lea_disp(a,R11,R12,8);
    x64_bind(a,elem);
    native_gc_field(a,forward);
    x64_add_ri(a,true,R11,4);
    x64_sub_ri(a,false,R9,1);
    x64_jcc(a,CC_NE,elem);
    x64_bind(a,advance);
    x64_mov_rr(a,true,R12,R10);
    x64_jmp(a,scan);
    x64_bind(a,done);
}

// Non-recursive Cheney traversal. RBX advances as objects are copied,
// R12 scans them in order. The old space [R13,R14) never grows during
// collection, so each object can enter the new space at most once.
fn native_gc_emit(a: X64Asm&, m: const wdec::Module&, plan: const StorePlan&) {
    if a.native_collect < 0 { return; }
    let meta = native_gc_metadata(a,m,plan);
    let forward = x64_new_label(a);
    let size = x64_new_label(a);
    x64_bind(a,size);
    native_gc_size(a,meta);
    x64_bind(a,forward);
    native_gc_forward(a,size);
    x64_bind(a,a.native_collect);
    let regs: u8[11] = [RBX,RBP,R12,R13,R14,RSI,RDI,R8,R9,RAX,RCX];
    for reg in regs { x64_push(a,reg); }
    x64_mov_rm(a,true,RBP,R15,a.gc_state);
    x64_mov_rm(a,true,RBX,RBP,32);
    x64_mov_rr(a,true,R12,RBX);
    x64_mov_rm(a,true,R13,RBP,24);
    x64_mov_rm(a,true,R14,RBP,0);
    native_gc_frames(a,forward);
    native_gc_instance(a,m,plan,forward);
    native_gc_scan(a,meta,size,forward);
    x64_mov_mr(a,true,RBP,0,RBX);
    x64_mov_rm(a,true,RDX,RBP,32);
    x64_mov_mr(a,true,RBP,24,RDX);
    x64_mov_mr(a,true,RBP,32,R13);
    // Leave room for another live set and the current request, up to
    // the same hard limit as the original native runtime.
    x64_mov_rm(a,true,RCX,RSP,0);
    x64_add_rr(a,true,RCX,RBX);
    x64_sub_rr(a,true,RBX,RDX);
    x64_add_rr(a,true,RCX,RBX);
    x64_lea_disp(a,RAX,RDX,NATIVE_HEAP_INIT);
    x64_lea_disp(a,RDI,RDX,NATIVE_HEAP_MAX as i32);
    let grow = x64_new_label(a);
    let ready = x64_new_label(a);
    x64_bind(a,grow);
    x64_cmp_rr(a,true,RAX,RDI);
    x64_jcc(a,CC_AE,ready);
    x64_cmp_rr(a,true,RAX,RCX);
    x64_jcc(a,CC_AE,ready);
    x64_add_rr(a,true,RAX,RAX);
    x64_sub_rr(a,true,RAX,RDX);
    x64_jmp(a,grow);
    x64_bind(a,ready);
    x64_mov_mr(a,true,RBP,8,RAX);
    for i in regs.len { x64_pop(a,regs[regs.len-1-i]); }
    x64_ret(a);
    // Instantiation evaluates const expressions without guest frames.
    a.native_collect = -1;
}
