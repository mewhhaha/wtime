namespace waot;

import std;
import types.types;
import decode.module;
import aot.a64_asm;
import aot.elf;
import aot.a64_host;
import aot.a64_process;
import aot.a64_store_host;
import aot.a64_tables;
import aot.table_refs;
import aot.native_exceptions;
import c_api.layout;

// Private Linux ARM64 C entrypoints. The public AOT compiler never
// resolves these imports. The low 8 KiB are the regular process state,
// numeric helper and their globals. The remaining page is DSO-local.
let C_ARM_STACK: u32 = 8200;
let C_ARM_VALUES: u32 = 8208;
let C_ARM_TABLES: u32 = 8216;
let C_ARM_FRAME: u32 = 240;

fn arm_epoch_gate(a: A64Asm&) {
    let retry = a64_new_label(a);
    a64_add_imm(a,true,9,0,wcapi::EPOCH_GATE as u32);
    a64_mov_imm64(a,12,1);
    a64_bind(a,retry);
    a64_emit(a,0x885ffd2a); // ldaxr w10, [x9]
    a64_cmp(a,10,31,1,retry);
    a64_emit(a,0x880b7d2c); // stxr w11, w12, [x9]
    a64_cmp(a,11,31,1,retry);
}

// Independent of the library lock so another thread can interrupt an
// active call. Pair the short engine critical section with wt_c_save32.
fn arm_epoch_entry(a: A64Asm&) {
    let done = a64_new_label(a);
    let unlock = a64_new_label(a);
    a64_cmp(a,0,31,0,done);
    arm_epoch_gate(a);
    a64_ldr64_uoff(a,1,0,wcapi::TICKS as u32);
    a64_add_imm(a,true,1,1,1);
    a64_str64_uoff(a,1,0,wcapi::TICKS as u32);
    a64_ldr64_uoff(a,2,0,wcapi::ARMED as u32);
    a64_cmp(a,2,31,0,unlock);
    a64_ldr64_uoff(a,2,0,wcapi::TARGET as u32);
    a64_cmp(a,1,2,3,unlock);
    a64_add_imm(a,true,9,0,wcapi::INTERRUPT as u32);
    a64_mov_imm64(a,12,0x7fff0002);
    a64_emit(a,0x889ffd2c); // stlr w12, [x9]
    a64_add_imm(a,true,9,0,wcapi::EPOCH_GATE as u32);
    a64_bind(a,unlock);
    a64_emit(a,0x889ffd3f); // stlr wzr, [x9]
    a64_bind(a,done);
    a64_ret(a);
}

fn arm_c_allocate(a: A64Asm&) {
    let fail = a64_new_label(a);
    let done = a64_new_label(a);
    a64_add_imm(a,true,1,0,16);
    a64_cmp(a,1,0,3,fail);
    a64_mov_imm64(a,0,0);
    a64_mov_imm64(a,2,3);
    a64_mov_imm64(a,3,0x22);
    a64_mov_imm64(a,4,0xffffffffffffffff);
    a64_mov_imm64(a,5,0);
    a64_syscall(a,222);
    a64_cmp(a,0,31,13,fail);
    a64_str64_uoff(a,1,0,0);
    a64_add_imm(a,true,0,0,16);
    a64_b(a,done);
    a64_bind(a,fail);
    a64_mov_imm64(a,0,0);
    a64_bind(a,done);
}

fn arm_c_context(a: A64Asm&, save: bool) {
    a64_context(a,0,save);
    if save {
        a64_str64_uoff(a,22,26,C_ARM_VALUES);
        a64_str64_uoff(a,24,26,C_ARM_TABLES);
    } else {
        a64_ldr64_uoff(a,22,26,C_ARM_VALUES);
        a64_ldr64_uoff(a,24,26,C_ARM_TABLES);
    }
}

fn arm_c_binding(a: A64Asm&, m: const wdec::Module&, imp: wdec::ImportRec, fault: i64, spawn: i64) -> bool {
    let name = wdec::mod_slice(m,imp.name_span);
    if wdec::mod_slice(m,imp.module_span) != "env" || !starts_with(name,"wt_c_") { return false; }
    let ty = m.subtypes[imp.type_idx];
    if ty.len1 > 6 || ty.len2 > 1 { return false; }
    for i in ty.len1 { a64_pop_x22(a,(ty.len1-1-i) as u32); }
    if name == "wt_c_spawn" { a64_b(a,spawn); return true; }
    if name == "wt_c_wait" { a64_syscall(a,98); }
    else if name == "wt_c_read_signal" { a64_syscall(a,63); }
    else if name == "wt_c_signal_mask" { a64_syscall(a,135); }
    else if name == "wt_c_open_dir" { a64_open_flags(a); a64_syscall(a,56); }
    else if name == "wt_c_map" { a64_syscall(a,222); }
    else if name == "wt_c_protect" { a64_syscall(a,226); }
    else if name == "wt_c_advise" { a64_syscall(a,233); }
    else if name == "wt_c_unmap" { a64_syscall(a,215); }
    else if name == "wt_c_cpu" || name == "wt_c_pku" { a64_mov_imm64(a,0,0); }
    else if name == "wt_c_pkey_alloc" || name == "wt_c_pkey_free" || name == "wt_c_pkey_protect" ||
            name == "wt_c_read_pkru" || name == "wt_c_write_pkru" { a64_mov_imm64(a,0,0xffffffffffffffda); }
    else if name == "wt_c_copy" { a64_copy(a,false,false); }
    else if name == "wt_c_enter" { a64_store_switch(a,fault); }
    else if name == "wt_c_gate" { arm_epoch_gate(a); }
    else if name == "wt_c_callback" || name == "wt_c_finalize" {
        // C can re-enter wtime, including constructing or freeing an
        // error in a callback. Keep the active operand stack intact.
        a64_frame(a,16,true);
        a64_str64_uoff(a,30,31,0);
        arm_c_context(a,true);
        a64_mov_rr(a,true,9,0);
        for i in ty.len1-1 { a64_mov_rr(a,true,i as u32,(i+1) as u32); }
        a64_emit(a,0xd63f0120); // blr x9
        arm_c_context(a,false);
        a64_ldr64_uoff(a,30,31,0);
        a64_frame(a,16,false);
    } else if name == "wt_c_alloc" { arm_c_allocate(a); }
    else if name == "wt_c_free" {
        let done = a64_new_label(a);
        a64_cmp(a,0,31,0,done);
        a64_sub_imm(a,true,0,0,16);
        a64_ldr64_uoff(a,1,0,0);
        a64_syscall(a,215);
        a64_bind(a,done);
    } else if name == "wt_c_load" { a64_ldr64_uoff(a,0,0,0); }
    else if name == "wt_c_save" { a64_str64_uoff(a,1,0,0); }
    else if name == "wt_c_save32" { a64_emit(a,0x889ffc01); } // stlr w1, [x0]
    else if name == "wt_c_strlen" {
        let again = a64_new_label(a);
        a64_mov_rr(a,true,1,0);
        a64_bind(a,again);
        a64_emit(a,0x38401422); // ldrb w2, [x1], #1
        a64_cmp(a,2,31,1,again);
        a64_sub_rr(a,true,0,1,0);
        a64_sub_imm(a,true,0,0,1);
    } else if name == "wt_c_in" || name == "wt_c_out" || name == "wt_c_address" {
        if name == "wt_c_address" {
            a64_range(a,0,1,fault);
            a64_add_rr(a,true,0,19,0);
        } else {
            a64_range(a,1,2,fault);
            if name == "wt_c_in" {
                a64_mov_rr(a,true,3,0);
                a64_add_rr(a,true,0,19,1);
                a64_mov_rr(a,true,1,3);
            } else { a64_add_rr(a,true,1,19,1); }
            a64_copy(a,false,false);
        }
    } else { return false; }
    if ty.len2 == 1 { a64_push_x22(a,0); }
    a64_host_return(a);
    return true;
}

// X25 points to the host frame. The first call owns a separate machine
// and operand stack for the lifetime of this context. Nested entries
// from a callback keep both active stacks instead of resetting either.
fn arm_c_init(a: A64Asm&, m: const wdec::Module&, lib: const wdec::Module&, num: const wdec::Module&,
              init: i64, start: i64, fault: i64) -> bool {
    a64_bind(a,init);
    a64_str64_uoff(a,30,25,232);
    a64_map(a,8388608+16777216+native_state_bytes(m),fault);
    a64_mov_imm64(a,1,8388608);
    a64_add_rr(a,true,27,0,1);
    a64_add_imm(a,true,31,27,0);
    a64_mov_imm64(a,1,16777216);
    a64_add_rr(a,true,22,27,1);
    if !a64_private_init(a,lib,32,ARM_GLOBALS,fault) ||
        !a64_private_init(a,num,ARM_NUM_CTX,4096,fault) { return false; }
    a64_mov_rr(a,true,21,22);
    if !a64_tables(a,m,fault,false) || !a64_init_memory(a,m,fault,false) { return false; }
    a64_bl(a,start);
    if m.tags.len > 0 { a64_cmp(a,15,31,1,fault); }
    a64_mov_rr(a,true,22,21);
    a64_str64_uoff(a,27,26,C_ARM_STACK);
    arm_c_context(a,true);
    a64_ldr64_uoff(a,30,25,232);
    a64_ret(a);
    return true;
}

fn arm_c_acquire(a: A64Asm&, init: i64) {
    let retry = a64_new_label(a);
    let nested = a64_new_label(a);
    let claim = a64_new_label(a);
    let ready = a64_new_label(a);
    a64_syscall(a,178); // gettid
    a64_mov_rr(a,false,12,0);
    a64_emit(a,0x91400b49); // add x9, x26, #8192
    a64_bind(a,retry);
    a64_emit(a,0x885ffd2a); // ldaxr w10, [x9]
    a64_cmp(a,10,31,0,claim);
    a64_cmp(a,10,12,0,nested);
    a64_emit(a,0xd503203f); // yield
    a64_b(a,retry);
    a64_bind(a,claim);
    a64_emit(a,0x880b7d2c); // stxr w11, w12, [x9]
    a64_cmp(a,11,31,1,retry);
    a64_str64_uoff(a,31,25,224);
    a64_ldr64_uoff(a,27,26,C_ARM_STACK);
    a64_cmp(a,27,31,0,init);
    a64_add_imm(a,true,31,27,0);
    a64_b(a,ready);
    a64_bind(a,nested);
    a64_emit(a,0xd5033f5f); // clrex
    a64_str64_uoff(a,12,25,224);
    a64_ldr64_uoff(a,27,26,C_ARM_STACK);
    a64_bind(a,ready);
    arm_c_context(a,false);
    a64_ret(a);
}

fn arm_c_release(a: A64Asm&) {
    let done = a64_new_label(a);
    arm_c_context(a,true);
    a64_add_imm(a,true,31,25,0);
    a64_ldr64_uoff(a,11,25,224);
    a64_cmp(a,11,31,1,done);
    a64_emit(a,0x91400b49); // add x9, x26, #8192
    a64_emit(a,0x889ffd3f); // stlr wzr, [x9]
    a64_bind(a,done);
    for i in 12 { a64_ldr64_uoff(a,(19+i) as u32,31,(i*8) as u32); }
    for i in 8 { a64_emit(a,0xfd4053e8 + ((i as u32)<<10) + (i as u32)); } // ldr d8..d15
    a64_frame(a,C_ARM_FRAME,false);
    a64_ret(a);
}

// All public handles, values and counts cross the header as integer or
// pointer arguments. Save the original registers before lazy startup.
fn arm_c_wrapper(a: A64Asm&, argc: i64, result: bool, enter: i64, target: i64, leave: i64, fault: i64, exceptions: bool = true) {
    a64_frame(a,C_ARM_FRAME,true);
    for i in 12 { a64_str64_uoff(a,(19+i) as u32,31,(i*8) as u32); }
    for i in 8 { a64_emit(a,0xfd0053e8 + ((i as u32)<<10) + (i as u32)); } // str d8..d15
    for i in 8 { if i < argc { a64_str64_uoff(a,i as u32,31,(96+8*i) as u32); } }
    a64_get_sp(a,25);
    a64_rodata_at(a,26,(align_up(a.rodata.len as u64,4096)+ELF_ARM_GAP) as i64);
    a64_bl(a,enter);
    for i in argc {
        let slot = if i < 8 { 96+8*i } else { (C_ARM_FRAME as i64)+8*(i-8) };
        a64_ldr64_uoff(a,0,25,slot as u32);
        a64_push_x22(a,0);
    }
    a64_bl(a,target);
    if exceptions { a64_cmp(a,15,31,1,fault); }
    if result { a64_pop_x22(a,0); }
    else { a64_mov_imm64(a,0,0); }
    a64_b(a,leave);
}

// A listener owns its own process state, memories and stacks. Linux
// clone on ARM64 takes the child TID address in X4, after TLS.
fn arm_c_listener(a: A64Asm&, m: const wdec::Module&, spawn: i64, init: i64, run: i64) {
    let parent = a64_new_label(a);
    a64_bind(a,spawn);
    if run < 0 { a64_mov_imm64(a,0,0xffffffffffffffda); }
    else {
        a64_mov_rr(a,true,4,0);
        a64_sub_imm(a,true,2,2,C_ARM_FRAME);
        a64_str64_uoff(a,0,2,0);
        a64_str64_uoff(a,1,2,8);
        a64_mov_rr(a,true,1,2);
        a64_mov_rr(a,true,2,4);
        a64_mov_imm64(a,3,0);
        a64_mov_imm64(a,0,0x350f00);
        a64_syscall(a,220);
        a64_cmp(a,0,31,1,parent);
        a64_get_sp(a,25);
        a64_ldr64_uoff(a,26,25,8);
        a64_bl(a,init);
        a64_ldr64_uoff(a,0,25,0);
        a64_push_x22(a,0);
        a64_bl(a,run);
        a64_pop_x22(a,1);
        a64_ldr64_uoff(a,0,25,0);
        a64_str64_uoff(a,1,0,8);
        for table,i in m.tables {
            let cap = native_table_capacity(m,i);
            if cap == 0 { continue; }
            a64_ldr64_uoff(a,0,24,(24*i) as u32);
            a64_mov_imm64(a,1,cap*8);
            a64_syscall(a,215);
        }
        if m.tables.len > 0 {
            a64_mov_rr(a,true,0,24);
            a64_mov_imm64(a,1,(m.tables.len as u64)*24);
            a64_syscall(a,215);
        }
        a64_mov_rr(a,true,0,19);
        a64_mov_rr(a,true,1,23);
        a64_syscall(a,215);
        let contexts: u32[2] = [32,ARM_NUM_CTX];
        for slot in contexts {
            a64_ldr64_uoff(a,0,26,slot);
            a64_ldr64_uoff(a,1,26,slot+24);
            a64_syscall(a,215);
        }
        a64_add_imm(a,true,31,25,0);
        a64_mov_imm64(a,1,8388608);
        a64_sub_rr(a,true,0,27,1);
        a64_mov_imm64(a,1,8388608+16777216+native_state_bytes(m));
        a64_syscall(a,215);
        a64_mov_imm64(a,0,0);
        a64_syscall(a,93);
        a64_brk(a);
    }
    a64_bind(a,parent);
    a64_push_x22(a,0);
    a64_host_return(a);
}
