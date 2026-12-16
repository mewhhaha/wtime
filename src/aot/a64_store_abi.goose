namespace waot;

import types.types;
import aot.a64_asm;

struct ArmStoreEntries {
    defs: const i64[:],
    external: const u64[:],
    costs: const u64[:],
    slots: const u32[:],
    fuel_trap: i64,
    done: i64,
}

fn arm_store_memory(a: A64Asm&) {
    a64_ldr64_uoff(a,9,28,24);
    a64_ldr64_uoff(a,19,9,0);
    a64_ldr64_uoff(a,20,9,8);
}

fn arm_store_save(a: A64Asm&, bytes: u32) {
    a64_frame(a,bytes,true);
    for i in 12 { a64_str64_uoff(a,19+(i as u32),31,bytes-96+(i as u32)*8); }
}

fn arm_store_restore(a: A64Asm&, bytes: u32) {
    for i in 12 { a64_ldr64_uoff(a,19+(i as u32),31,bytes-96+(i as u32)*8); }
    a64_frame(a,bytes,false);
    a64_ret(a);
}

fn arm_store_definition(a: A64Asm&, ty: wtype::SubTypeRec, body: i64, done: i64) {
    arm_store_save(a,160);
    a64_get_sp(a,25);
    arm_store_poll(a,done);
    a64_add_imm(a,true,22,25,64);
    for i in ty.len1 { a64_push_x22(a,i as u32); }
    arm_store_memory(a);
    a64_bl(a,body);
    if ty.len2 > 0 { a64_pop_x22(a,0); }
    a64_mov_imm64(a,16,0);
    a64_b(a,done);
}

// The host decrements Store fuel at instantiation. Generated code pays
// the block cost before each definition entry and loop iteration.
fn a64_store_debit(a: A64Asm&, cost: u64, trap: i64) {
    if cost == 0 { return; }
    a64_ldr64_uoff(a,9,28,144);
    a64_ldr64_uoff(a,10,9,232);
    a64_mov_imm64(a,11,cost);
    a64_subs_rr(a,true,10,10,11);
    a64_bcond(a,11,trap); // lt
    a64_str64_uoff(a,10,9,232);
}

fn arm_store_invoke(a: A64Asm&, ty: wtype::SubTypeRec, index: i64, done: i64) {
    a64_frame(a,16,true);
    a64_str64_uoff(a,28,31,0);
    a64_str64_uoff(a,30,31,8);
    for i in ty.len1 { a64_pop_x22(a,(ty.len1-1-i) as u32); }
    if index >= 0 {
        a64_ldr64_uoff(a,9,28,160);
        a64_ldr64_uoff(a,9,9,(index as u32)*8);
    }
    a64_ldr64_uoff(a,28,9,8);
    a64_ldr64_uoff(a,9,9,0);
    a64_emit(a,0xd63f0120);
    a64_cmp(a,16,31,1,done);
    a64_ldr64_uoff(a,28,31,0);
    a64_ldr64_uoff(a,30,31,8);
    a64_frame(a,16,false);
    arm_store_memory(a);
    if ty.len2 > 0 { a64_push_x22(a,0); }
    if index >= 0 { a64_ret(a); }
}

// A table slot is a StoreFuncRef, not a local function ordinal.
// Final types use the Store's canonical type ID, including across instances.
fn arm_store_indirect(a: A64Asm&, ty: wtype::SubTypeRec, slot: u32, done: i64) {
    a64_pop_x22(a,10);
    a64_mov_rr(a,false,10,10);
    a64_ldr64_uoff(a,9,28,200);
    a64_ldr64_uoff(a,9,9,0);
    a64_emit(a,0xb940092b); // ldr w11,[x9,#8]
    a64_cmp(a,10,11,2,a.traps[3]);
    a64_checked_index(a,10,3);
    a64_ldr64_uoff(a,9,9,0);
    a64_emit(a,0xf86a7929); // ldr x9,[x9,x10,lsl #3]
    a64_cmp(a,9,31,0,a.traps[4]);
    a64_spec_barrier(a);
    a64_emit(a,0xb940112a); // ldr w10,[x9,#16]
    a64_ldr64_uoff(a,11,28,152);
    a64_emit(a,0xb940016b | (slot<<10));
    a64_cmp(a,10,11,1,a.traps[4]);
    a64_spec_barrier(a);
    arm_store_invoke(a,ty,-1,done);
}

// The Store publishes a nonzero trap code in the interrupt word. Keep
// that code intact on the way out of the guest.
fn arm_store_poll(a: A64Asm&, done: i64) {
    a64_ldr64_uoff(a,16,28,216);
    a64_emit(a,0xb9400210); // ldr w16,[x16]
    a64_cmp(a,16,31,1,done);
}
