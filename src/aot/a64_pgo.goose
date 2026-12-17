namespace waot;

import std;
import aot.pgo;
import aot.a64_asm;
import aot.a64_host;

// One private mapping per instance. The immutable template includes the
// module digest, zeroed site counters and all edge descriptors.
fn a64_profile_init(a: A64Asm&, p: const Pgo&, trap: i64) {
    a64_map(a,p.image.len as u64,trap);
    a64_str64_uoff(a,0,26,a.profile_base);
    a64_rodata(a,1,p.image);
    a64_mov_imm64(a,2,p.image.len as u64);
    a64_copy(a,false,false);
}

// Preserve X0 (exit status or library handle) across openat/write/close.
fn a64_profile_finish(a: A64Asm&, p: const Pgo&, context: u32) {
    let done = a64_new_label(a);
    let again = a64_new_label(a);
    let close = a64_new_label(a);
    a64_mov_rr(a,true,7,0);
    a64_ldr64_uoff(a,6,context,a.profile_base);
    a64_mov_imm64(a,0,0xffffffffffffff9c);
    a64_rodata(a,1,p.path);
    a.rodata.push(0);
    a64_mov_imm64(a,2,0x241);
    a64_mov_imm64(a,3,420);
    a64_syscall(a,56);
    a64_cmp(a,0,31,11,done);
    a64_mov_rr(a,true,5,0);
    a64_mov_rr(a,true,1,6);
    a64_mov_imm64(a,2,p.image.len as u64);
    a64_bind(a,again);
    a64_mov_rr(a,true,0,5);
    a64_syscall(a,64);
    a64_mov_imm64(a,3,0xfffffffffffffffc);
    a64_cmp(a,0,3,0,again);
    a64_cmp(a,0,31,13,close);
    a64_add_rr(a,true,1,1,0);
    a64_sub_rr(a,true,2,2,0);
    a64_cmp(a,2,31,1,again);
    a64_bind(a,close);
    a64_mov_rr(a,true,0,5);
    a64_syscall(a,57);
    a64_bind(a,done);
    a64_mov_rr(a,true,0,7);
}

// Edge entries have a 20-byte stride. Form the byte address before
// loading, since the instruction's immediate scales in units of eight.
fn a64_count(a: A64Asm&, offset: i64) {
    if offset < 0 { return; }
    a64_ldr64_uoff(a,9,26,a.profile_base);
    a64_mov_imm64(a,10,offset as u64);
    a64_add_rr(a,true,9,9,10);
    a64_ldr64_uoff(a,10,9,0);
    a64_add_imm(a,true,10,10,1);
    a64_str64_uoff(a,10,9,0);
}

fn a64_site_load(a: A64Asm&, reg: u32, offset: u32) {
    a64_emit(a,0xB9400000 | ((offset/4)<<10) | (9<<5) | reg);
}

fn a64_site_store(a: A64Asm&, reg: u32, offset: u32) {
    a64_emit(a,0xB9000000 | ((offset/4)<<10) | (9<<5) | reg);
}

// X0 holds the one-based funcref used by the dispatcher. Keep the three
// live candidates in descending weight order, cancelling one vote from
// each occupied slot when a fourth target arrives.
fn a64_count_target(a: A64Asm&, offset: i64) {
    a64_count(a,offset);
    a64_sub_imm(a,false,11,0,1);
    let rank = a64_new_label(a);
    var matches: i64[>..] = [];
    var empty: i64[>..] = [];
    for i in 3 {
        matches.push(a64_new_label(a));
        empty.push(a64_new_label(a));
        let next = a64_new_label(a);
        a64_ldr64_uoff(a,10,9,40+8*(i as u32));
        a64_cmp(a,10,31,0,next);
        a64_site_load(a,10,24+4*(i as u32));
        a64_cmp(a,10,11,0,matches[i]);
        a64_bind(a,next);
    }
    for i in 3 {
        a64_ldr64_uoff(a,10,9,40+8*(i as u32));
        a64_cmp(a,10,31,0,empty[i]);
    }
    for i in 3 {
        let pos = 40+8*(i as u32);
        a64_ldr64_uoff(a,10,9,pos);
        a64_sub_imm(a,true,10,10,1);
        a64_str64_uoff(a,10,9,pos);
    }
    a64_b(a,rank);
    for i in 3 {
        a64_bind(a,empty[i]);
        a64_site_store(a,11,24+4*(i as u32));
        a64_bind(a,matches[i]);
        let pos = 40+8*(i as u32);
        a64_ldr64_uoff(a,10,9,pos);
        a64_add_imm(a,true,10,10,1);
        a64_str64_uoff(a,10,9,pos);
        a64_b(a,rank);
    }
    a64_bind(a,rank);
    for i in [0,1,0] {
        let pos = 40+8*(i as u32);
        let id = 24+4*(i as u32);
        let next = a64_new_label(a);
        a64_ldr64_uoff(a,10,9,pos);
        a64_ldr64_uoff(a,11,9,pos+8);
        a64_cmp(a,10,11,2,next);
        a64_str64_uoff(a,11,9,pos);
        a64_str64_uoff(a,10,9,pos+8);
        a64_site_load(a,10,id);
        a64_site_load(a,11,id+4);
        a64_site_store(a,11,id);
        a64_site_store(a,10,id+4);
        a64_bind(a,next);
    }
    a64_ldr64_uoff(a,10,9,40);
    a64_str64_uoff(a,10,9,8);
    a64_site_load(a,10,24);
    a64_site_store(a,10,16);
    a64_mov_imm64(a,11,0);
    for i in 3 {
        let next = a64_new_label(a);
        a64_ldr64_uoff(a,10,9,40+8*(i as u32));
        a64_cmp(a,10,31,0,next);
        a64_add_imm(a,false,11,11,1);
        a64_bind(a,next);
    }
    a64_site_store(a,11,20);
}
