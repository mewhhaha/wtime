namespace waot;

import types.types;
import decode.module;
import aot.a64_asm;
import aot.a64_store_cont;
import aot.store_layout;

struct ArmStoreEntries {
    defs: const i64[:],
    external: const u64[:],
    costs: const u64[:],
    slots: const u32[:],
    fields: const u32[:],
    canon_count: u32,
    vectors: const u32[:],
    refill: i64,
    done: i64,
    frame: u32,
    exceptions: bool,
}

fn a64_slots(m: const wdec::Module&, start: i64, n: i64) -> i64 {
    var count = n;
    for i in n {
        if m.val_types[start+i].kind == wtype::ValKind.V128 { count += 1; }
    }
    return count;
}

// ABI 5 allocates scalar global slots at +256. Imported slots contain
// pointers, while defined vectors have separate 16-byte aligned storage.
fn arm_store_global_addr(a: A64Asm&, m: const wdec::Module&, vectors: const u32[:], i: u32, dest: u32) {
    var offset = 256+i*8;
    if vectors[i] != 0 { offset = vectors[i]; }
    a64_mov_imm64(a,dest,offset);
    a64_add_rr(a,true,dest,28,dest);
    if i < m.imported_globals { a64_ldr64_uoff(a,dest,dest,0); }
}

fn arm_store_global(a: A64Asm&, m: const wdec::Module&, vectors: const u32[:], i: u32, write: bool) {
    arm_store_global_addr(a,m,vectors,i,9);
    if vectors[i] != 0 {
        if write {
            a64_emit(a,0x3cc106c0); // ldr q0,[x22],#16
            a64_emit(a,0x3d800120); // str q0,[x9]
        } else {
            a64_emit(a,0x3dc00120); // ldr q0,[x9]
            a64_sub_imm(a,true,22,22,16);
            a64_emit(a,0x3d8002c0); // str q0,[x22]
        }
    } else if write {
        a64_pop_x22(a,0);
        a64_str64_uoff(a,0,9,0);
    } else {
        a64_ldr64_uoff(a,0,9,0);
        a64_push_x22(a,0);
    }
}

fn arm_store_descriptor(a: A64Asm&, memory: u32, dest: u32) {
    if memory == 0 { a64_ldr64_uoff(a,dest,28,24); }
    else {
        a64_ldr64_uoff(a,dest,28,168);
        a64_ldr64_uoff(a,dest,dest,memory*8);
    }
}

fn arm_store_table_descriptor(a: A64Asm&, table: u32, reg: u32) {
    a64_ldr64_uoff(a,reg,28,200);
    a64_ldr64_uoff(a,reg,reg,table*8);
}

// StoreState handles memory and table growth and atomic waits and
// notifications. Preserve the high halves of the SIMD registers.
fn arm_store_service(a: A64Asm&, slot: u32, wide: bool) {
    a64_ldr64_uoff(a,0,28,144);
    a64_ldr_slot(a,9,0,slot);
    a64_frame(a,128,true);
    arm_store_vectors(a,0,true);
    a64_emit(a,0xd63f0120);
    arm_store_vectors(a,0,false);
    a64_frame(a,128,false);
    if !wide { a64_mov_rr(a,false,0,0); }
}

fn arm_store_pages(a: A64Asm&, op: u16, wide: bool, shift: u8, memory: u32) {
    arm_store_descriptor(a,memory,1);
    if op == 0x40 {
        // Forward the descriptor to StoreState so the owner can apply
        // limits, update aliases, and charge the aggregate memory budget.
        a64_pop_x22(a,2);
        if !wide { a64_mov_rr(a,false,2,2); }
        arm_store_service(a,144,wide);
    } else {
        a64_ldr64_uoff(a,0,1,8);
        a64_mov_imm64(a,2,shift);
        a64_lsrv(a,true,0,0,2);
    }
    a64_push_x22(a,0);
}

fn arm_store_vectors(a: A64Asm&, off: u32, save: bool, first: u32 = 8) {
    var base: u32 = 31;
    var slot = off>>4;
    if slot+8 > 4096 {
        a64_add_imm(a,true,14,31,off);
        base = 14;
        slot = 0;
    }
    let op: u32 = if save { 0x3d800000 } else { 0x3dc00000 };
    for i in 8 { a64_emit(a,op|((slot+(i as u32))<<10)|(base<<5)|(first+(i as u32))); }
}

fn arm_store_save(a: A64Asm&, bytes: u32) {
    arm_store_frame(a,bytes);
    for i in 12 { a64_str_slot(a,19+(i as u32),31,bytes-96+(i as u32)*8); }
}

fn arm_store_restore(a: A64Asm&, bytes: u32) {
    for i in 12 { a64_ldr_slot(a,19+(i as u32),31,bytes-96+(i as u32)*8); }
    a64_frame(a,bytes,false);
    a64_ret(a);
}

// ABI 5 has independent integer and vector register banks. The next
// argument after either bank fills goes on the caller's stack. Overflow
// results have the same layout in the Store's temporary result buffer.
struct ArmStoreLayout {
    flat: u32 = 0,
    spilled: u32 = 0,
    gp: u32 = 0,
    fp: u32 = 0,
}

fn arm_store_slot(l: ArmStoreLayout&, k: wtype::ValKind) -> u32, u32 {
    let v = k == wtype::ValKind.V128;
    let size: u32 = if v { 16 } else { 8 };
    l.flat += size;
    var r = l.gp;
    if v || k == wtype::ValKind.F32 || k == wtype::ValKind.F64 {
        r = l.fp;
        l.fp += 1;
    } else { l.gp += 1; }
    if r < 8 { return r,0; }
    if v { l.spilled = (l.spilled+15)&0xfffffff0; }
    l.spilled += size;
    return r,l.spilled-size;
}

fn arm_store_layout(m: const wdec::Module&, start: i64, n: i64) -> ArmStoreLayout {
    var l = ArmStoreLayout {};
    for i in n { let _, _ = arm_store_slot(l,m.val_types[start+i].kind); }
    l.flat = (l.flat+15)&0xfffffff0;
    l.spilled = (l.spilled+15)&0xfffffff0;
    return l;
}

// Copy between the native ABI and either a flat host buffer or the
// downward-growing operand stack. Both keep the low lane at offset 0.
// X12..14 are scratch. X16 carries the status across result transfers.
fn arm_store_transfer(a: A64Asm&, m: const wdec::Module&, start: i64, n: i64,
                       base: u32, first: u32, spill: u32, spill_off: u32, to_abi: bool) {
    var l = ArmStoreLayout {};
    if base == 22 && to_abi {
        // The operand stack has no padding between calls.
        let words = a64_slots(m,start,n);
        a64_add_imm(a,true,22,22,(words as u32)*8);
    }
    for i in n {
        let k = m.val_types[start+i].kind;
        let vector = k == wtype::ValKind.V128;
        let narrow = k == wtype::ValKind.I32 || k == wtype::ValKind.F32;
        var off = first+l.flat;
        let r,slot = arm_store_slot(l,k);
        var b = base;
        if base == 22 {
            a64_sub_imm(a,true,12,22,l.flat);
            b = 12;
            off = 0;
        }
        if r >= 8 {
            let from = if to_abi { b } else { spill };
            let src = if to_abi { off } else { spill_off+slot };
            let dest = if to_abi { spill } else { b };
            let dst = if to_abi { spill_off+slot } else { off };
            a64_ldr_slot(a,13,from,src);
            if narrow { a64_mov_rr(a,false,13,13); }
            a64_str_slot(a,13,dest,dst);
            if vector {
                a64_ldr_slot(a,13,from,src+8);
                a64_str_slot(a,13,dest,dst+8);
            }
        } else if vector {
            // A flat vector following one scalar can be only 8-byte aligned.
            a64_add_imm(a,true,14,b,off);
            let op: u32 = if to_abi { 0x3dc001c0 } else { 0x3d8001c0 };
            a64_emit(a,op|r); // ldr/str Qr,[x14]
        } else if k == wtype::ValKind.F32 || k == wtype::ValKind.F64 {
            let op: u32 = if to_abi { 0xfd400000 } else { 0xfd000000 };
            if narrow && !to_abi {
                a64_emit(a,0x1e26000d|(r<<5)); // fmov w13,Sr
                a64_str_slot(a,13,b,off);
            } else {
                let reg,disp = a64_slot(a,b,off);
                a64_emit(a,op|((disp>>3)<<10)|(reg<<5)|r); // ldr/str Dr
            }
        } else if to_abi {
            a64_ldr_slot(a,r,b,off);
            if narrow { a64_mov_rr(a,false,r,r); }
        } else {
            if narrow { a64_mov_rr(a,false,13,r); }
            a64_str_slot(a,if narrow { 13 } else { r },b,off);
        }
    }
    if base == 22 && !to_abi { a64_sub_imm(a,true,22,22,l.flat); }
}

fn arm_store_spill_begin(a: A64Asm&, args: u32, results: u32) {
    if results == 0 { return; }
    a64_ldr64_uoff(a,11,28,144);
    a64_ldr64_uoff(a,12,11,192);
    a64_str_slot(a,12,31,args+results);
    a64_add_imm(a,true,12,31,args);
    a64_str64_uoff(a,12,11,192);
}

fn arm_store_spill_end(a: A64Asm&, args: u32, results: u32) {
    if results == 0 { return; }
    a64_ldr64_uoff(a,11,28,144);
    a64_ldr_slot(a,12,31,args+results);
    a64_str64_uoff(a,12,11,192);
}

fn arm_store_definition(a: A64Asm&, m: const wdec::Module&, ty: wtype::SubTypeRec, body: i64, done: i64, frame: u32, exceptions: bool) {
    arm_store_save(a,frame);
    a64_get_sp(a,25);
    if a.store_mapped {
        a64_ldr64_uoff(a,9,28,144);
        a64_ldr64_uoff(a,10,9,64);
        a64_str_slot(a,10,31,frame-112);
        a64_sub_imm(a,true,10,25,8);
        a64_str64_uoff(a,10,9,64);
    }
    arm_store_poll(a,done);
    a64_add_imm(a,true,22,25,if a.store_mapped { frame-112 } else { frame-96 });
    arm_store_transfer(a,m,ty.start1,ty.len1,22,0,31,frame,false);
    a64_bl(a,body);
    if exceptions {
        // A Wasm exception travels through ABI entries as status 255.
        // Leave the caller's result slots untouched on this path.
        a64_mov_imm64(a,16,255);
        a64_cmp(a,15,31,1,done);
    }
    if arm_store_layout(m,ty.start2,ty.len2).spilled != 0 {
        a64_ldr64_uoff(a,11,28,144);
        a64_ldr64_uoff(a,11,11,192);
    }
    arm_store_transfer(a,m,ty.start2,ty.len2,22,0,11,0,true);
    a64_mov_imm64(a,16,0);
    a64_b(a,done);
}

// The host decrements Store fuel at instantiation. Generated code pays
// the block cost before each definition entry and loop iteration.
fn a64_store_debit(a: A64Asm&, cost: u64, refill: i64, failed: i64, frame: u32 = 0) {
    if cost == 0 { return; }
    let retry = a64_new_label(a);
    let paid = a64_new_label(a);
    a64_bind(a,retry);
    a64_ldr64_uoff(a,9,28,144);
    a64_ldr64_uoff(a,10,9,232);
    a64_mov_imm64(a,11,cost);
    a64_subs_rr(a,true,10,10,11);
    a64_bcond(a,10,paid); // ge
    // The host replenishes the slice without charging the block.
    // Retry once resumed, propagating cancellation or actual exhaustion.
    a64_mov_rr(a,true,17,30);
    a64_bl(a,refill);
    if frame != 0 { arm_return_site(a,frame); }
    a64_mov_rr(a,true,30,17);
    a64_cmp(a,16,31,1,failed);
    a64_b(a,retry);
    a64_bind(a,paid);
    a64_str64_uoff(a,10,9,232);
}

// The entry debit precedes argument transfer. Keep both incoming banks
// intact and publish the address of the return PC in the last frame word.
fn arm_store_refill(a: A64Asm&) {
    let park = a64_new_label(a);
    a64_ldr64_uoff(a,10,9,224);
    a64_cmp(a,10,31,1,park);
    a64_mov_imm64(a,16,0x7fff0004);
    a64_ret(a);
    a64_bind(a,park);
    a64_frame(a,352,true);
    for i in 8 {
        a64_str64_uoff(a,i as u32,31,(i as u32)*8);
    }
    arm_store_vectors(a,64,true,0);
    arm_store_vectors(a,192,true);
    a64_str64_uoff(a,15,31,320);
    a64_str64_uoff(a,17,31,336);
    a64_str64_uoff(a,30,31,344);
    a64_mov_rr(a,true,0,9);
    a64_mov_rr(a,true,1,28);
    a64_add_imm(a,true,2,31,344);
    a64_mov_rr(a,true,3,11);
    a64_emit(a,0xd63f0140); // blr x10
    a64_mov_rr(a,false,16,0);
    a64_ldr64_uoff(a,30,31,344);
    a64_ldr64_uoff(a,17,31,336);
    a64_ldr64_uoff(a,15,31,320);
    arm_store_vectors(a,192,false);
    arm_store_vectors(a,64,false,0);
    for i in 8 {
        a64_ldr64_uoff(a,i as u32,31,(i as u32)*8);
    }
    a64_frame(a,352,false);
    a64_ret(a);
}

fn arm_store_invoke(a: A64Asm&, m: const wdec::Module&, ty: wtype::SubTypeRec, index: i64, done: i64, exceptions: bool) {
    let args = arm_store_layout(m,ty.start1,ty.len1).spilled;
    let results = arm_store_layout(m,ty.start2,ty.len2).spilled;
    let save = args+results+16;
    let bridge = if a.store_mapped { save+48 } else { save+16 };
    arm_store_frame(a,bridge);
    a64_str_slot(a,28,31,save);
    a64_str_slot(a,30,31,save+8);
    if a.store_mapped {
        // An imported function or a StoreFuncRef can re-enter the Store
        // or collect the suspended frames. Preserve the whole caller chain.
        a64_ldr64_uoff(a,10,28,144);
        a64_ldr64_uoff(a,11,10,72);
        a64_str_slot(a,11,31,save+16);
        a64_ldr64_uoff(a,11,10,64);
        a64_str_slot(a,11,31,save+24);
        a64_add_imm(a,true,11,31,save+40);
        a64_str64_uoff(a,30,11,0);
        a64_str_slot(a,11,31,save+32);
        a64_add_imm(a,true,11,31,save+16);
        a64_str64_uoff(a,11,10,72);
    }
    arm_store_spill_begin(a,args,results);
    arm_store_transfer(a,m,ty.start1,ty.len1,22,0,31,0,true);
    if index >= 0 {
        a64_ldr64_uoff(a,9,28,160);
        a64_ldr_slot(a,9,9,(index as u32)*8);
    }
    a64_ldr64_uoff(a,28,9,8);
    a64_ldr64_uoff(a,9,9,0);
    a64_emit(a,0xd63f0120);
    a64_ldr_slot(a,28,31,save);
    if a.store_mapped {
        a64_ldr64_uoff(a,10,28,144);
        a64_ldr_slot(a,11,31,save+16);
        a64_str64_uoff(a,11,10,72);
    }
    arm_store_spill_end(a,args,results);
    let resume = a64_new_label(a);
    if exceptions {
        // A foreign definition or host callback can throw. Unwind the
        // bridge frame before entering the caller's lexical handler.
        a64_mov_imm64(a,15,255);
        a64_cmp(a,16,15,0,resume);
    }
    a64_cmp(a,16,31,1,done);
    arm_store_transfer(a,m,ty.start2,ty.len2,22,0,31,args,false);
    if exceptions { a64_mov_imm64(a,15,0); }
    a64_bind(a,resume);
    a64_ldr_slot(a,30,31,save+8);
    a64_frame(a,bridge,false);
    a64_ret(a);
}

// Compare an actual Store-wide canonical type ID in W10 with the
// requested module type. The first ten ancestors live in the display,
// deeper targets require the checked out-of-line ancestor vector.
fn arm_match_type(a: A64Asm&, m: const wdec::Module&, h: wtype::HeapType, slot: u32, miss: i64) {
    if !m.subtypes[h.idx].final_ && h.kind != wtype::HeapKind.ExactDefined {
        let depth = store_type_depth(m.subtypes,h.idx);
        a64_ldr64_uoff(a,11,28,144);
        a64_ldr64_uoff(a,11,11,112);
        a64_emit(a,0x8b0a196b); // add x11,x11,x10,lsl #6
        if depth < DISPLAY_LEN {
            a64_emit(a,0xb940016a|(((depth as u32)+4)<<10));
        } else {
            a64_emit(a,0xb940096a); // ldr w10,[x11,#8]
            a64_mov_imm64(a,12,depth as u64);
            a64_cmp(a,10,12,3,miss);
            a64_spec_barrier(a);
            a64_ldr64_uoff(a,11,11,56);
            a64_emit(a,0xb940016a|((depth as u32)<<10));
        }
    }
    a64_ldr64_uoff(a,11,28,152);
    if slot >= 4096 { a64_add_imm(a,true,11,11,(slot&0xfffff000)*4); }
    a64_emit(a,0xb940016b|((slot&4095)<<10));
    a64_cmp(a,10,11,1,miss);
}

// A table slot holds a StoreFuncRef.
// Final types use the Store's canonical type ID, including across instances.
fn arm_store_lookup(a: A64Asm&, m: const wdec::Module&, idx: u32, slot: u32, table: u32) {
    a64_pop_x22(a,10);
    let tt,_ = wdec::mod_table_type(m,table);
    if tt.index_type == wtype::IndexType.I32 { a64_mov_rr(a,false,10,10); }
    arm_store_table_descriptor(a,table,9);
    a64_emit(a,0xb940092b); // ldr w11,[x9,#8]
    a64_cmp(a,10,11,2,a.traps[3]);
    a64_checked_index(a,10,3);
    a64_ldr64_uoff(a,9,9,0);
    a64_emit(a,0xf86a7929); // ldr x9,[x9,x10,lsl #3]
    a64_cmp(a,9,31,0,a.traps[4]);
    a64_spec_barrier(a);
    a64_emit(a,0xb940112a); // ldr w10,[x9,#16]
    arm_match_type(a,m,wtype::HeapType { wtype::HeapKind.Defined,idx },slot,a.traps[4]);
    a64_spec_barrier(a);
}

// A tail call through a local StoreFuncRef can reuse the caller's operand
// area. Compare identities only after the canonical signature check. Share
// one dispatcher across all sites and signatures. A miss returns to the
// site's native ABI bridge for host functions and other instances.
fn arm_store_tail_dispatch(a: A64Asm&, m: const wdec::Module&, store: const ArmStoreEntries&,
                           bodies: const i64[:]) {
    a64_ldr64_uoff(a,10,28,160);
    for bi in m.functions.len {
        let idx = m.imported_funcs+(bi as u32);
        let miss = a64_new_label(a);
        a64_ldr_slot(a,11,10,idx*8);
        a64_cmp(a,9,11,1,miss);
        a64_spec_barrier(a);
        a64_mov_rr(a,true,30,17);
        a64_store_debit(a,store.external[bi],store.refill,store.done);
        a64_b(a,bodies[idx]);
        a64_bind(a,miss);
    }
    a64_ret(a);
}

// The Store publishes a nonzero trap code in the interrupt word. Keep
// that code intact on the way out of the guest.
fn arm_store_poll(a: A64Asm&, done: i64) {
    a64_ldr64_uoff(a,16,28,216);
    a64_emit(a,0xb9400210); // ldr w16,[x16]
    a64_cmp(a,16,31,1,done);
}

// Managed and external refs occupy one 32-bit field in the ABI 5 heap.
// The low two bits distinguish tagged immediates from aligned addresses.
fn arm_compress(a: A64Asm&) {
    let done = a64_new_label(a);
    a64_mov_imm64(a,13,3);
    a64_and(a,true,13,11,13);
    a64_cmp(a,13,31,1,done);
    a64_emit(a,0xd341fd6b); // lsr x11,x11,#1
    a64_bind(a,done);
}
