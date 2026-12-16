namespace waot;

import types.types;
import decode.module;
import aot.a64_asm;
import aot.a64_host;
import aot.a64_segments;
import aot.a64_store_abi;
import aot.a64_store_cont;
import aot.store_layout;

// Reserve a struct or array in the Store nursery. Keep all operands
// in their original slots until the collecting call has returned.
fn arm_reserve(a: A64Asm&, bytes: u32, slot: u32, frame: u32, dynamic_width: u8 = 0) {
    let fits = a64_new_label(a);
    for pass in 2 {
        a64_ldr64_uoff(a,0,28,144);
        a64_ldr64_uoff(a,9,0,0);
        a64_ldr64_uoff(a,10,0,8);
        if dynamic_width == 0 { a64_mov_imm64(a,1,bytes); }
        else {
            // align8(8 + unsigned_length * element_size), recomputed
            // after any collection while the root map still matches X22.
            a64_emit(a,0xb94002c1); // ldr w1,[x22]
            a64_mov_imm64(a,11,dynamic_width);
            a64_mul(a,true,1,1,11);
            a64_add_imm(a,true,1,1,15);
            a64_mov_imm64(a,11,0xfffffffffffffff8);
            a64_and(a,true,1,1,11);
        }
        a64_add_rr(a,true,11,9,1);
        a64_cmp(a,11,9,3,a.traps[9]);
        if frame == 0 || pass == 1 { a64_cmp(a,11,10,8,a.traps[9]); break; }
        a64_cmp(a,11,10,9,fits);
        a64_ldr64_uoff(a,10,0,136);
        a64_cmp(a,10,31,0,a.traps[9]);
        a64_frame(a,64,true);
        a64_add_imm(a,true,2,31,56);
        a64_emit(a,0x1000006b); // adr x11, .+12
        a64_str64_uoff(a,11,2,0);
        a64_emit(a,0xd63f0140); // blr x10
        arm_return_site(a,frame);
        a64_frame(a,64,false);
        a64_cmp(a,0,31,1,a.traps[9]);
    }
    a64_bind(a,fits);
    a64_spec_barrier(a);
    a64_str64_uoff(a,11,0,0);
    if slot == 0xffffffff {
        // Extern boxes have a fixed header independent of module types.
        a64_mov_imm64(a,11,4);
        a64_str64_uoff(a,11,9,0);
        return;
    }
    a64_ldr64_uoff(a,10,28,152);
    a64_mov_imm64(a,11,slot*4);
    a64_add_rr(a,true,10,10,11);
    a64_emit(a,0xb940014b); // ldr w11,[x10]
    a64_str64_uoff(a,11,9,0);
}

fn arm_expand(a: A64Asm&, external: bool) {
    let done = a64_new_label(a);
    a64_cmp(a,11,31,0,done);
    a64_mov_imm64(a,13,3);
    a64_and(a,true,13,11,13);
    if external {
        let heap = a64_new_label(a);
        let tag = a64_new_label(a);
        a64_cmp(a,13,31,0,heap);
        a64_mov_imm64(a,14,1);
        a64_and(a,true,13,13,14);
        a64_mov_imm64(a,14,0x5754493300000000);
        a64_cmp(a,13,31,1,tag);
        a64_mov_imm64(a,14,0x5754455800000000);
        a64_bind(a,tag);
        a64_orr(a,true,11,11,14);
        a64_b(a,done);
        a64_bind(a,heap);
    } else { a64_cmp(a,13,31,1,done); }
    a64_ldr64_uoff(a,13,28,144);
    a64_ldr64_uoff(a,13,13,16);
    a64_add_rr(a,true,11,11,11);
    a64_add_rr(a,true,11,13,11);
    a64_bind(a,done);
}

// The generational Store scans an old object's header card, even when
// the changed array element is on a different page. X9 is the header.
fn arm_mark_card(a: A64Asm&) {
    let done = a64_new_label(a);
    a64_ldr64_uoff(a,13,28,144);
    a64_ldr64_uoff(a,14,13,40);
    a64_cmp(a,9,14,2,done);
    a64_ldr64_uoff(a,14,13,16);
    a64_sub_rr(a,true,14,9,14);
    a64_emit(a,0xd349fdce); // lsr x14,x14,#9
    a64_ldr64_uoff(a,13,13,32);
    a64_add_rr(a,true,13,13,14);
    a64_mov_imm64(a,14,1);
    a64_emit(a,0x390001ae); // strb w14,[x13]
    a64_bind(a,done);
}

// X10 holds the field address. X11 and X12 carry the low and high
// words. Packed integer loads extend to i32.
fn arm_field(a: A64Asm&, width: u8, write: bool, zero: bool, signed: bool, compressed: bool, external: bool) {
    if write {
        if zero {
            a64_mov_imm64(a,11,0);
            if width == 16 { a64_mov_imm64(a,12,0); }
        } else if compressed { arm_compress(a); }
        if width == 1 { a64_emit(a,0x3900014b); }
        else if width == 2 { a64_emit(a,0x7900014b); }
        else if width == 4 { a64_emit(a,0xb900014b); }
        else {
            a64_str64_uoff(a,11,10,0);
            if width == 16 { a64_str64_uoff(a,12,10,8); }
        }
    } else {
        if width == 1 { a64_emit(a,if signed { 0x39c0014b } else { 0x3940014b }); }
        else if width == 2 { a64_emit(a,if signed { 0x79c0014b } else { 0x7940014b }); }
        else if width == 4 { a64_emit(a,0xb940014b); }
        else {
            a64_ldr64_uoff(a,11,10,0);
            if width == 16 {
                a64_ldr64_uoff(a,12,10,8);
                a64_push_x22(a,12);
            }
        }
        if compressed { arm_expand(a,external); }
        a64_push_x22(a,11);
    }
}

fn arm_store_struct(a: A64Asm&, m: const wdec::Module&, ins: wdec::Instruction,
                    store: const ArmStoreEntries&, frame: u32) {
    let ty = m.subtypes[ins.a];
    if ins.opcode <= 0xfb01 || ins.opcode == 0xfb20 || ins.opcode == 0xfb21 {
        let zero = ins.opcode == 0xfb01 || ins.opcode == 0xfb21;
        if ty.has_descriptor {
            // The collector can relocate the descriptor during allocation.
            // Check it here and reload it from its mapped stack slot below.
            a64_ldr64_uoff(a,11,22,0);
            a64_cmp(a,11,31,0,a.traps[4]);
        }
        var bytes: u32 = if ty.has_descriptor { 16 } else { 8 };
        if ty.len1 > 0 {
            let last = ty.start1+ty.len1-1;
            bytes = (store.fields[last]+gc_width(m,m.fields[last].storage)+7)&0xfffffff8;
        }
        arm_reserve(a,bytes,store.canon_count+store.slots[ins.a],frame);
        if ty.has_descriptor {
            a64_pop_x22(a,11);
            arm_compress(a);
            a64_emit(a,0xb900092b); // str w11,[x9,#8]
        }
        for i in ty.len1 {
            let at = ty.start1+ty.len1-1-i;
            let width = gc_width(m,m.fields[at].storage);
            if !zero {
                a64_pop_x22(a,11);
                if width == 16 { a64_pop_x22(a,12); }
            }
            a64_mov_imm64(a,10,store.fields[at]);
            a64_add_rr(a,true,10,9,10);
            arm_field(a,width,true,zero,false,gc_compressed(m,m.fields[at].storage),false);
        }
        a64_push_x22(a,9);
    } else {
        let at = ty.start1+ins.b;
        let width = gc_width(m,m.fields[at].storage);
        let write = ins.opcode == 0xfb05;
        if write {
            a64_pop_x22(a,11);
            if width == 16 { a64_pop_x22(a,12); }
        }
        a64_pop_x22(a,9);
        a64_cmp(a,9,31,0,a.traps[4]);
        a64_spec_barrier(a);
        let storage = m.fields[at].storage;
        let compressed = gc_compressed(m,storage);
        if write && compressed { arm_mark_card(a); }
        a64_mov_imm64(a,10,store.fields[at]);
        a64_add_rr(a,true,10,9,10);
        arm_field(a,width,write,false,ins.opcode == 0xfb03,compressed,storage.val_type.ref_type.heap.kind == wtype::HeapKind.Extern);
    }
}

// X2 counts elements. Compress a repeated reference only once, before
// filling all slots. Fixed initializers pop the last element first.
fn arm_array_write(a: A64Asm&, width: u8, fixed: bool, compressed: bool) {
    let done = a64_new_label(a);
    let repeat = a64_new_label(a);
    a64_cmp(a,2,31,0,done);
    if fixed {
        a64_mov_imm64(a,13,width);
        a64_mul(a,true,13,2,13);
        a64_add_rr(a,true,10,10,13);
    } else if compressed { arm_compress(a); }
    a64_bind(a,repeat);
    if fixed {
        a64_sub_imm(a,true,10,10,width);
        a64_pop_x22(a,11);
        if width == 16 { a64_pop_x22(a,12); }
    }
    arm_field(a,width,true,false,false,compressed && fixed,false);
    if !fixed { a64_add_imm(a,true,10,10,width); }
    a64_sub_imm(a,true,2,2,1);
    a64_cmp(a,2,31,1,repeat);
    a64_bind(a,done);
}

// Both null checks precede either bounds check in array.copy. Validate
// offsets and count in elements, then scale the address in 64 bits.
fn arm_array_range(a: A64Asm&, width: u8) {
    a64_pop_x22(a,10);
    a64_mov_rr(a,false,10,10);
    a64_pop_x22(a,9);
    a64_cmp(a,9,31,0,a.traps[4]);
    a64_spec_barrier(a);
    a64_emit(a,0xb940052d); // ldr w13,[x9,#4]
    a64_range(a,10,2,a.traps[2],13);
    a64_mov_imm64(a,13,width);
    a64_mul(a,true,10,10,13);
    a64_add_rr(a,true,10,9,10);
    a64_add_imm(a,true,10,10,8);
}

fn arm_store_array(a: A64Asm&, m: const wdec::Module&, ins: wdec::Instruction,
                   store: const ArmStoreEntries&, frame: u32) {
    let op = ins.opcode;
    if op == 0xfb0f {
        a64_pop_x22(a,9);
        a64_cmp(a,9,31,0,a.traps[4]);
        a64_spec_barrier(a);
        a64_emit(a,0xb940052b); // ldr w11,[x9,#4]
        a64_push_x22(a,11);
        return;
    }
    let storage = m.fields[m.subtypes[ins.a].start1].storage;
    let width = gc_width(m,storage);
    let compressed = gc_compressed(m,storage);
    if op <= 0xfb08 {
        let fixed = op == 0xfb08;
        let slot = store.canon_count+store.slots[ins.a];
        if fixed {
            arm_reserve(a,(ins.b*(width as u32)+15)&0xfffffff8,slot,frame);
            a64_mov_imm64(a,2,ins.b);
        } else {
            arm_reserve(a,0,slot,frame,width);
            a64_pop_x22(a,2);
            a64_mov_rr(a,false,2,2);
            if op == 0xfb07 {
                a64_mov_imm64(a,11,0);
                if width == 16 { a64_mov_imm64(a,12,0); }
            } else {
                a64_pop_x22(a,11);
                if width == 16 { a64_pop_x22(a,12); }
            }
        }
        a64_emit(a,0xb9000522); // str w2,[x9,#4]
        a64_add_imm(a,true,10,9,8);
        arm_array_write(a,width,fixed,compressed);
        a64_push_x22(a,9);
    } else if op == 0xfb10 || op == 0xfb11 {
        a64_pop_x22(a,2);
        a64_mov_rr(a,false,2,2);
        if op == 0xfb10 {
            a64_pop_x22(a,11);
            if width == 16 { a64_pop_x22(a,12); }
        } else {
            a64_ldr64_uoff(a,9,22,24);
            a64_cmp(a,9,31,0,a.traps[4]);
            arm_array_range(a,width);
            a64_mov_rr(a,true,1,10);
        }
        arm_array_range(a,width);
        if compressed { arm_mark_card(a); }
        if op == 0xfb10 { arm_array_write(a,width,false,compressed); }
        else {
            a64_mov_rr(a,true,0,10);
            a64_mov_imm64(a,13,width);
            a64_mul(a,true,2,2,13);
            a64_copy(a,false,true);
        }
    } else {
        let write = op == 0xfb0e;
        if write {
            a64_pop_x22(a,11);
            if width == 16 { a64_pop_x22(a,12); }
        }
        a64_mov_imm64(a,2,1);
        arm_array_range(a,width);
        if write && compressed { arm_mark_card(a); }
        arm_field(a,width,write,false,op == 0xfb0c,compressed,storage.val_type.ref_type.heap.kind == wtype::HeapKind.Extern);
    }
}

// Casts and conditional branches keep the original operand in X22.
fn arm_ref_check(a: A64Asm&, m: const wdec::Module&, slots: const u32[:], h: wtype::HeapType,
                 nullable: bool, hit: i64, miss: i64, descriptor: bool = false) {
    if descriptor {
        // Even a nullable cast must trap for a null descriptor.
        a64_pop_x22(a,11);
        a64_cmp(a,11,31,0,a.traps[4]);
        arm_compress(a);
        a64_mov_rr(a,false,8,11);
    }
    a64_ldr64_uoff(a,9,22,0);
    a64_cmp(a,9,31,0,if nullable { hit } else { miss });
    let k = h.kind;
    if k == wtype::HeapKind.Any || k == wtype::HeapKind.Extern || k == wtype::HeapKind.Func ||
        k == wtype::HeapKind.Exn || k == wtype::HeapKind.Cont { a64_b(a,hit); return; }
    if k == wtype::HeapKind.None || k == wtype::HeapKind.NoExtern || k == wtype::HeapKind.NoFunc ||
        k == wtype::HeapKind.NoExn || k == wtype::HeapKind.NoCont { a64_b(a,miss); return; }
    let defined = store_indexed(k);
    if defined && m.subtypes[h.idx].comp_kind == wtype::CompositeKind.Func {
        a64_spec_barrier(a);
        a64_emit(a,0xb940112a); // ldr w10,[x9,#16]
        arm_match_type(a,m,h,slots[h.idx],miss);
        a64_b(a,hit);
        return;
    }
    a64_mov_imm64(a,10,1);
    a64_and(a,false,10,9,10);
    if k == wtype::HeapKind.I31 {
        a64_cmp(a,10,31,1,hit);
        a64_b(a,miss);
        return;
    }
    a64_cmp(a,10,31,1,if k == wtype::HeapKind.Eq { hit } else { miss });
    a64_spec_barrier(a);
    a64_emit(a,0xb940012a); // ldr w10,[x9]
    a64_mov_imm64(a,11,6);
    a64_and(a,false,11,10,11);
    if k == wtype::HeapKind.Eq {
        a64_mov_imm64(a,12,4);
        a64_cmp(a,11,12,0,miss);
    } else {
        let array = k == wtype::HeapKind.Array || (defined && m.subtypes[h.idx].comp_kind == wtype::CompositeKind.Array);
        a64_mov_imm64(a,12,if array { 2 } else { 0 });
        a64_cmp(a,11,12,1,miss);
        if defined {
            a64_emit(a,0x53037d4a); // lsr w10,w10,#3
            arm_match_type(a,m,h,slots[h.idx],miss);
            if descriptor {
                a64_spec_barrier(a);
                a64_emit(a,0xb940092b); // ldr w11,[x9,#8]
                a64_cmp(a,8,11,1,miss);
            }
        }
    }
    a64_b(a,hit);
}

// A data segment offset counts bytes, while the length counts elements.
// Check both ranges before allocating an array or changing any of its slots.
fn arm_array_segment(a: A64Asm&, m: const wdec::Module&, ins: wdec::Instruction,
                     store: const ArmStoreEntries&, frame: u32) -> bool {
    let elem = ins.opcode == 0xfb0a || ins.opcode == 0xfb13;
    let init = ins.opcode >= 0xfb12;
    let storage = m.fields[m.subtypes[ins.a].start1].storage;
    let width = gc_width(m,storage);
    let packed = gc_compressed(m,storage);
    if init {
        a64_pop_x22(a,2);
        a64_pop_x22(a,1);
        a64_mov_rr(a,false,2,2);
        a64_mov_rr(a,false,1,1);
        arm_array_range(a,width);
    } else {
        // Leave the original stack intact for the allocation's root map.
        a64_emit(a,0xb94002c2); // ldr w2,[x22]
        a64_emit(a,0xb9400ac1); // ldr w1,[x22,#8]
    }
    a64_segment_extent(a,m,ins.b,elem);
    if !elem && width > 1 {
        a64_mov_imm64(a,3,width);
        a64_mul(a,true,3,2,3);
        a64_range(a,1,3,a.traps[2],4);
    } else { a64_range(a,1,2,a.traps[2],4); }
    if !init {
        arm_reserve(a,0,store.canon_count+store.slots[ins.a],frame,width);
        a64_pop_x22(a,2);
        a64_pop_x22(a,1);
        a64_mov_rr(a,false,2,2);
        a64_mov_rr(a,false,1,1);
        a64_emit(a,0xb9000522); // str w2,[x9,#4]
        a64_add_imm(a,true,10,9,8);
        a64_push_x22(a,9);
    }
    let done = a64_new_label(a);
    a64_cmp(a,2,31,0,done);
    if init && packed { arm_mark_card(a); }
    if !a64_segment_base(a,m,ins.b,elem) { return false; }
    a64_mov_rr(a,true,0,10);
    if elem {
        a64_emit(a,0xd37df021); // lsl x1,x1,#3
        a64_copy_elements(a,a.store_elements[ins.b] >= 0,packed);
    } else {
        if width > 1 {
            a64_mov_imm64(a,3,width);
            a64_mul(a,true,2,2,3);
        }
        a64_add_rr(a,true,1,1,5);
        a64_copy(a,false,false);
    }
    a64_bind(a,done);
    return true;
}

fn arm_i31(a: A64Asm&, op: u16) {
    a64_pop_x22(a,9);
    if op == 0xfb1c {
        a64_add_rr(a,false,9,9,9);
        a64_add_imm(a,false,9,9,1);
    } else {
        a64_cmp(a,9,31,0,a.traps[4]);
        a64_mov_imm64(a,10,1);
        if op == 0xfb1d { a64_asrv(a,false,9,9,10); }
        else { a64_lsrv(a,false,9,9,10); }
    }
    a64_push_x22(a,9);
}

// The ABI encodes externals as either a tagged host handle, a tagged
// integer, or an aligned heap pointer. Box only the host handle.
fn arm_convert_ref(a: A64Asm&, internalize: bool, frame: u32) {
    let done = a64_new_label(a);
    let integer = a64_new_label(a);
    a64_ldr64_uoff(a,9,22,0);
    a64_cmp(a,9,31,0,done);
    a64_mov_imm64(a,10,1);
    a64_and(a,false,10,9,10);
    a64_cmp(a,10,31,1,integer);
    if internalize {
        a64_mov_imm64(a,10,7);
        a64_and(a,false,10,9,10);
        a64_cmp(a,10,31,0,done);
        arm_reserve(a,16,0xffffffff,frame);
        a64_ldr64_uoff(a,11,22,0);
        a64_str64_uoff(a,11,9,8);
    } else {
        a64_spec_barrier(a);
        a64_emit(a,0xb940012a); // ldr w10,[x9]
        a64_mov_imm64(a,11,4);
        a64_cmp(a,10,11,1,done);
        a64_ldr64_uoff(a,9,9,8);
    }
    a64_str64_uoff(a,9,22,0);
    a64_b(a,done);
    a64_bind(a,integer);
    if internalize { a64_mov_rr(a,false,9,9); }
    else {
        a64_mov_imm64(a,10,0x5754493300000000);
        a64_orr(a,true,9,9,10);
    }
    a64_str64_uoff(a,9,22,0);
    a64_bind(a,done);
}
