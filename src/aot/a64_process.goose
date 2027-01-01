namespace waot;

import std;
import types.types;
import decode.module;
import aot.host_module;
import aot.a64_asm;
import aot.a64_host;
import aot.a64_tls;
import aot.a64_store_host;
import aot.a64_threads;

// X26 addresses a private page. The first 64 bytes hold two sets of
// X19/X20/X21/X23 (base, live bytes, globals, capacity). Only the
// support library can request a switch back through goose.reserve.
let ARM_ARGC: u32 = 64;
let ARM_ARGV: u32 = 72;
let ARM_ENVP: u32 = 80;
let ARM_DIR_COUNT: u32 = 88;
let ARM_ENV_COUNT: u32 = 96;
let ARM_RESERVING: u32 = 104;
let ARM_OUTPUT: u32 = 112;
let ARM_REMAINING: u32 = 120;
let ARM_DIRS: u32 = 128;
let ARM_KEYS: u32 = 384;
let ARM_GLOBALS: u32 = 1024;
// A --host module keeps its context and globals after the memory records.
let ARM_HOST_CTX: u32 = 12288;

fn a64_context(a: A64Asm&, slot: u32, save: bool) {
    let regs: u32[4] = [19,20,21,23];
    for reg,i in regs {
        if save { a64_str64_uoff(a,reg,26,slot+8*(i as u32)); }
        else { a64_ldr64_uoff(a,reg,26,slot+8*(i as u32)); }
    }
}

fn a64_option(a: A64Asm&, option: const u8[:], miss: i64) {
    for i in option.len+1 {
        a64_emit(a,0x39400180 | ((i as u32)<<10)); // ldrb w0,[x12,#i]
        a64_mov_imm64(a,1,if i == option.len { 0 } else { option[i] });
        a64_cmp(a,0,1,1,miss);
    }
}

fn a64_next_arg(a: A64Asm&, missing: i64) {
    a64_cmp(a,10,31,0,missing);
    a64_ldr64_uoff(a,12,11,0);
    a64_add_imm(a,true,11,11,8);
    a64_sub_imm(a,true,10,10,1);
}

fn a64_parse_number(a: A64Asm&, bad: i64) {
    let digit = a64_new_label(a);
    let end = a64_new_label(a);
    a64_mov_imm64(a,0,0);
    a64_mov_imm64(a,2,10);
    a64_mov_imm64(a,3,1844674407370955161);
    a64_emit(a,0x39400181); // ldrb w1,[x12]
    a64_cmp(a,1,31,0,bad);
    a64_bind(a,digit);
    a64_emit(a,0x38401581); // ldrb w1,[x12],#1
    a64_cmp(a,1,31,0,end);
    a64_sub_imm(a,false,1,1,48);
    a64_cmp(a,1,2,2,bad);
    a64_cmp(a,0,3,8,bad);
    a64_mul(a,true,0,0,2);
    a64_emit(a,0xAB010000); // adds x0,x0,x1
    a64_bcond(a,2,bad);
    a64_b(a,digit);
    a64_bind(a,end);
}

fn a64_options(a: A64Asm&) {
    let deny = a64_new_label(a);
    let coarse = a64_new_label(a);
    let again = a64_new_label(a);
    let files = a64_new_label(a);
    let env = a64_new_label(a);
    let output = a64_new_label(a);
    let rest = a64_new_label(a);
    let finish = a64_new_label(a);
    let bad = a64_new_label(a);
    a64_mov_imm64(a,0,268435456);
    a64_str64_uoff(a,0,26,ARM_OUTPUT);
    a64_ldr64_uoff(a,10,25,0);
    a64_add_imm(a,true,11,25,16);
    a64_emit(a,0x8B0A0D60); // add x0,x11,x10,lsl #3
    let tool = a.platform_call >= 0 && !a.macos;
    if tool {
        // Private tool startup supplies envp or null after argv. Only the
        // direct Goose host requests the launcher's --allow-env '*' grant.
        let empty = a64_new_label(a);
        a64_ldr64_uoff(a,1,0,0);
        a64_cmp(a,1,31,0,empty);
        a64_mov_rr(a,true,0,1);
        a64_mov_imm64(a,1,42);
        a64_str64_uoff(a,1,26,ARM_KEYS+8);
        a64_add_imm(a,true,1,26,ARM_KEYS+8);
        a64_str64_uoff(a,1,26,ARM_KEYS);
        a64_mov_imm64(a,1,1);
        a64_str64_uoff(a,1,26,ARM_ENV_COUNT);
        a64_bind(a,empty);
    }
    a64_str64_uoff(a,0,26,ARM_ENVP);
    a64_cmp(a,10,31,0,finish);
    a64_sub_imm(a,true,10,10,1);
    if tool { a64_b(a,finish); }
    a64_bind(a,again);
    a64_next_arg(a,finish);
    a64_option(a,"--",deny);
    a64_b(a,finish);
    a64_bind(a,deny);
    a64_option(a,"--no-clock",coarse);
    a64_mov_imm64(a,0,0xffffffffffffffff);
    a64_str64_uoff(a,0,26,ARM_CLOCK_STEP);
    a64_b(a,again);
    a64_bind(a,coarse);
    a64_option(a,"--clock-coarsen-ns",files);
    a64_next_arg(a,bad);
    a64_parse_number(a,bad);
    a64_cmp(a,0,31,0,bad);
    a64_add_imm(a,true,1,0,1);
    a64_cmp(a,1,31,0,bad);
    a64_str64_uoff(a,0,26,ARM_CLOCK_STEP);
    a64_b(a,again);
    a64_bind(a,files);
    a64_option(a,"--allow-files",env);
    a64_next_arg(a,bad);
    a64_ldr64_uoff(a,13,26,ARM_DIR_COUNT);
    a64_mov_imm64(a,0,32);
    a64_cmp(a,13,0,2,bad);
    a64_mov_imm64(a,0,0xffffffffffffff9c); // AT_FDCWD
    a64_mov_rr(a,true,1,12);
    a64_mov_imm64(a,2,0x84000);
    a64_mov_imm64(a,3,0);
    a64_syscall(a,56); // openat
    a64_cmp(a,0,31,11,bad);
    a64_emit(a,0x8B0D0F41); // add x1,x26,x13,lsl #3
    a64_str64_uoff(a,0,1,ARM_DIRS);
    a64_add_imm(a,true,13,13,1);
    a64_str64_uoff(a,13,26,ARM_DIR_COUNT);
    a64_b(a,again);
    a64_bind(a,env);
    a64_option(a,"--allow-env",output);
    a64_next_arg(a,bad);
    a64_ldr64_uoff(a,13,26,ARM_ENV_COUNT);
    a64_mov_imm64(a,0,64);
    a64_cmp(a,13,0,2,bad);
    a64_emit(a,0x8B0D0F41);
    a64_str64_uoff(a,12,1,ARM_KEYS);
    a64_add_imm(a,true,13,13,1);
    a64_str64_uoff(a,13,26,ARM_ENV_COUNT);
    a64_b(a,again);
    a64_bind(a,output);
    let limits = a64_new_label(a);
    a64_option(a,"--output-limit",limits);
    a64_next_arg(a,bad);
    a64_parse_number(a,bad);
    a64_str64_uoff(a,0,26,ARM_OUTPUT);
    a64_b(a,again);
    // Consume launcher-owned limits before looking for more host options.
    a64_bind(a,limits);
    for flag in ["--time-limit", "--stack-limit-mib"] {
        let miss = a64_new_label(a);
        a64_option(a,flag,miss);
        a64_next_arg(a,finish);
        a64_b(a,again);
        a64_bind(a,miss);
    }
    a64_b(a,rest);
    a64_bind(a,bad);
    a64_mov_imm64(a,0,2);
    a64_syscall(a,94);
    a64_bind(a,rest);
    a64_add_imm(a,true,10,10,1);
    a64_sub_imm(a,true,11,11,8);
    a64_bind(a,finish);
    a64_ldr64_uoff(a,0,26,ARM_OUTPUT);
    a64_str64_uoff(a,0,26,ARM_REMAINING);
    a64_str64_uoff(a,10,26,ARM_ARGC);
    a64_str64_uoff(a,11,26,ARM_ARGV);

    let skip = a64_new_label(a);
    a64_ldr64_uoff(a,0,26,ARM_CLOCK_STEP);
    a64_add_imm(a,true,0,0,1);
    a64_cmp(a,0,31,0,skip);
    a64_mov_imm64(a,0,1);
    a64_timestamp(a);
    a64_str64_uoff(a,0,26,ARM_CLOCK_ORIGIN);
    a64_bind(a,skip);
}

fn a64_private_init(a: A64Asm&, lib: const wdec::Module&, slot: u32, globals: u32, trap: i64) -> bool {
    if lib.globals.len > 384 || (lib.tables.len > 1 || (lib.tables.len == 1 && lib.tables[0].ty.limits.min > 0)) || lib.has_start { return false; }
    a64_mov_imm64(a,21,globals);
    a64_add_rr(a,true,21,26,21);
    if !a64_init_memory(a,lib,trap,false) { return false; }
    a64_context(a,slot,true);
    return true;
}

fn a64_process_call(a: A64Asm&, m: const wdec::Module&, imp: wdec::ImportRec,
    lib: const wdec::Module&, labels: const i64[:], trap: i64, host: bool = false) -> bool {
    let name = wdec::mod_slice(m,imp.name_span);
    let slot = if host { ARM_HOST_CTX } else { 32 };
    // Only the private linker exports wt_store_* in its embedded helper.
    let command = name == "wt_cli_input" || name == "wt_command_output" ||
        (a.platform_call >= 0 && (name == "wt_cli_message" ||
        name == "wt_tool_address" || name == "wt_tool_call")) ||
        name == "wt_tls_pair" || name == "wt_tls_address" || name == "wt_tls_call" || starts_with(name,"wt_store_") || name == "wt_cache_dir" || name == "wt_cache_entry" ||
        name == "wt_preopen" || name == "wt_open" || name == "wt_shutdown_fd" ||
        name == "wt_pool" || name == "wt_cancel_worker" || name == "wt_request_worker" ||
        name == "wt_socket" || name == "wt_send" || name == "wt_recv" ||
        name == "wt_parallelism" || name == "wt_reactor" ||
        (a.worker >= 0 && (name == "wt_view" || name == "wt_sha256_blocks" || starts_with(name,"wt_aot_") || starts_with(name,"wt_view_") || starts_with(name,"wt_map_") || starts_with(name,"wt_blob_"))) ||
        name == "wt_mutate" || name == "wt_read" || name == "wt_write" || name == "wt_ctl";
    if !host && !command && !starts_with(name,"gs_os_") && name != "gs_find_any" && name != "gs_find_pair" && name != "gs_trim_memory" {
        return false;
    }
    for ex in lib.exports {
        if ex.kind != wtype::ExternalKind.Func || wdec::mod_slice(lib,ex.name) != name { continue; }
        let idx,_ = wdec::mod_func_type_idx(lib,ex.index);
        let target = lib.subtypes[idx];
        let ty = m.subtypes[imp.type_idx];
        if host && !host_types_match(m,imp,lib,ex.index) { return false; }
        let slices = target.len1-ty.len1;
        if ty.len1 > (if slices == 0 { 11 } else { 9 }) || slices < 0 || slices > ty.len1 || ty.len2 != target.len2 { return false; }
        for i in ty.len1 {
            let k = m.val_types[ty.start1+i].kind;
            if k != wtype::ValKind.I64 && (i < slices || k != wtype::ValKind.I32) { return false; }
        }
        if ty.len2 == 1 {
            let k = m.val_types[ty.start2].kind;
            if k != wtype::ValKind.I64 && k != wtype::ValKind.I32 { return false; }
        }
        a64_ldr64_uoff(a,0,26,ARM_RESERVING);
        a64_cmp(a,0,31,1,trap);
        a64_frame(a,16,true);
        a64_str64_uoff(a,30,31,0);
        a64_context(a,0,true);
        a64_context(a,slot,false);
        // Expand packed wasm32 slices in the first parameters.
        for i in ty.len1 { a64_pop_x22(a,(ty.len1-1-i) as u32); }
        for i in ty.len1 {
            let r = i as u32;
            if i < slices {
                a64_mov_rr(a,false,9,r);
                a64_push_x22(a,9);
                a64_mov_imm64(a,9,32);
                a64_lsrv(a,true,r,r,9);
            } else if m.val_types[ty.start1+i].kind == wtype::ValKind.I32 {
                if name == "gs_os_sleep_ms" || (name == "gs_os_read_stdin_max" && i == 1) ||
                    (name == "gs_find_pair" && i+slices == 3) {
                    a64_emit(a,0x93407C00 | (r<<5) | r);
                } else { a64_mov_rr(a,false,r,r); }
            }
            a64_push_x22(a,r);
        }
        a64_bl(a,labels[ex.index]);
        a64_context(a,slot,true);
        a64_context(a,0,false);
        a64_ldr64_uoff(a,30,31,0);
        a64_frame(a,16,false);
        a64_host_return(a);
        return true;
    }
    return false;
}

// Only the compiler's embedded process.wasm imports these primitives.
// The guest must never be able to bind a private pointer or syscall.
fn a64_process_syscall(a: A64Asm&, nr: u32, pointers: u32) {
    for i in 6 {
        let reg = i as u32;
        if (pointers & (1<<reg)) != 0 { a64_add_rr(a,true,reg,19,reg); }
    }
    a64_syscall(a,nr);
}

fn a64_guest_access(a: A64Asm&, name: const u8[:], trap: i64) {
    let read = name == "read_guest_stdin";
    let check = read || name == "guest_check";
    if check { a64_mov_rr(a,true,2,1); }
    else { a64_range(a,1,2,trap); a64_add_rr(a,true,1,19,1); }
    a64_ldr64_uoff(a,3,26,8);
    a64_cmp(a,0,3,8,trap);
    a64_sub_rr(a,true,3,3,0);
    a64_cmp(a,2,3,8,trap);
    a64_ldr64_uoff(a,3,26,0);
    a64_add_rr(a,true,0,0,3);
    if read {
        a64_mov_rr(a,true,1,0);
        a64_mov_imm64(a,0,0);
        a64_syscall(a,63);
    } else if !check {
        if name == "guest_copy" {
            a64_mov_rr(a,true,4,0);
            a64_mov_rr(a,true,0,1);
            a64_mov_rr(a,true,1,4);
        }
        a64_copy(a,false,false);
    }
}

fn a64_append(a: A64Asm&, reserve: i64, wide: bool, external: bool, trap: i64) {
    if reserve < 0 { a64_b(a,trap); return; }
    if !external {
        a64_range(a,1,2,trap);
        a64_add_rr(a,true,1,19,1);
    }
    a64_frame(a,32,true);
    a64_str64_uoff(a,1,31,0);
    a64_str64_uoff(a,2,31,8);
    a64_str64_uoff(a,30,31,16);
    a64_mov_imm64(a,3,1);
    a64_str64_uoff(a,3,26,ARM_RESERVING);
    a64_context(a,32,true);
    a64_context(a,0,false);
    if !wide { a64_mov_rr(a,false,0,0); a64_mov_rr(a,false,2,2); }
    a64_push_x22(a,0);
    a64_push_x22(a,2);
    a64_bl(a,reserve);
    a64_pop_x22(a,0);
    if !wide { a64_mov_rr(a,false,0,0); }
    a64_ldr64_uoff(a,1,31,0);
    a64_ldr64_uoff(a,2,31,8);
    a64_ldr64_uoff(a,30,31,16);
    a64_frame(a,32,false);
    a64_range(a,0,2,trap);
    a64_add_rr(a,true,0,19,0);
    a64_copy(a,false,false);
    a64_context(a,0,true);
    a64_context(a,32,false);
    a64_str64_uoff(a,31,26,ARM_RESERVING);
}

// The shared helper supplies x86 Linux flags. It uses O_DIRECTORY
// and O_NOFOLLOW, which occupy bits 14 and 15 on arm64.
fn a64_open_flags(a: A64Asm&) {
    a64_emit(a,0xD3504444); // ubfx x4,x2,#16,#2
    a64_emit(a,0xB3720482); // bfi x2,x4,#14,#2
    a64_emit(a,0xB37007E2); // bfc x2,#16,#2
}

// Run the host's own _start, which goosew gives a library that has globals to
// set up. The caller is the program's entry code.
fn a64_host_start(a: A64Asm&, start: i64) {
    a64_frame(a,16,true);
    a64_str64_uoff(a,30,31,0);
    a64_context(a,0,true);
    a64_context(a,ARM_HOST_CTX,false);
    a64_bl(a,start);
    a64_context(a,ARM_HOST_CTX,true);
    a64_context(a,0,false);
    a64_ldr64_uoff(a,30,31,0);
    a64_frame(a,16,false);
    a64_ret(a);
}

// Imports of a --host module, already checked by check_host_imports.
// Loads and stores are ordered as on x64, for memory shared with others.
fn a64_host_primitive(a: A64Asm&, name: const u8[:], trap: i64) {
    let params = host_params(name,a.macos);
    if params < 0 { a64_b(a,trap); return; }
    for i in params { a64_pop_x22(a,(params-1-i) as u32); }
    var result = true;
    if name == "host_syscall" {
        a64_mov_rr(a,true,8,0);
        for i in 6 { a64_mov_rr(a,true,i as u32,(i+1) as u32); }
        a64_svc0(a);
    } else if name == "host_symbol" { a64_syscall(a,MAC_SYMBOL); }
    else if name == "host_call" { a64_syscall(a,MAC_CALL); }
    else if name == "host_address" { a64_add_rr(a,true,0,0,19); }
    else if name == "guest_address" {
        a64_ldr64_uoff(a,1,26,0);
        a64_add_rr(a,true,0,0,1);
    } else if name == "guest_check" { a64_guest_access(a,name,trap); result = false; }
    else if name == "host_copy" { a64_copy(a,false,false); result = false; }
    else if name == "host_load32" || name == "host_load64" {
        a64_emit(a,if name == "host_load64" { 0xF9400000 } else { 0xB9400000 }); // ldr x0|w0,[x0]
        a64_emit(a,0xD50339BF); // dmb ishld
    } else if name == "host_store32" || name == "host_store64" {
        a64_emit(a,0xD5033BBF); // dmb ish
        a64_emit(a,if name == "host_store64" { 0xF9000001 } else { 0xB9000001 }); // str x1|w1,[x0]
        result = false;
    } else {
        // Exclusive loops, because the first ARM64 processors have no CAS.
        // The trailing barrier also covers a comparison that fails.
        let again = a64_new_label(a);
        let done = a64_new_label(a);
        a64_mov_rr(a,true,3,0);
        a64_mov_rr(a,false,1,1);
        a64_bind(a,again);
        a64_emit(a,0x885FFC60); // ldaxr w0,[x3]
        if name == "host_cas32" { a64_cmp(a,0,1,1,done); }
        else if name == "host_swap32" { a64_mov_rr(a,false,2,1); }
        else { a64_add_rr(a,false,2,0,1); }
        a64_emit(a,0x8804FC62); // stlxr w4,w2,[x3]
        a64_cmp(a,4,31,1,again);
        a64_bind(a,done);
        a64_emit(a,0xD5033BBF); // dmb ish
    }
    if result { a64_push_x22(a,0); }
    a64_host_return(a);
}

fn a64_primitive(a: A64Asm&, lib: const wdec::Module&, imp: wdec::ImportRec,
    reserve: i64, wide: bool, trap: i64) {
    let name = wdec::mod_slice(lib,imp.name_span);
    let ty = lib.subtypes[imp.type_idx];
    if wdec::mod_slice(lib,imp.module_span) != "env" || ty.len1 > 6 { a64_b(a,trap); return; }
    for i in ty.len1 { a64_pop_x22(a,(ty.len1-1-i) as u32); }
    if name == "guest_copy" || name == "guest_store" || name == "guest_check" || name == "read_guest_stdin" {
        a64_guest_access(a,name,trap);
    } else if name == "host_tls_call" { a64_host_tls(a,trap); }
    else if name == "host_tool_call" && a.platform_call >= 0 { a64_process_syscall(a,0x7003,0); }
    else if name == "host_tls_address" || (name == "host_tool_address" && a.platform_call >= 0) {
        a64_ldr64_uoff(a,3,26,0);
        a64_add_rr(a,true,0,0,3);
    } else if name == "guest_append" || name == "append_buffer" {
        a64_append(a,reserve,wide,name == "append_buffer",trap);
    } else if name == "reserve_guest" { a64_mov_imm64(a,0,0); } else if name == "argc" { a64_ldr64_uoff(a,0,26,ARM_ARGC); }
    else if name == "env_count" { a64_ldr64_uoff(a,0,26,ARM_ENV_COUNT); }
    else if name == "env_keys" { a64_add_imm(a,true,0,26,ARM_KEYS); }
    else if name == "envp" { a64_ldr64_uoff(a,0,26,ARM_ENVP); }
    else if name == "arg_entry" {
        let program = a64_new_label(a);
        let done = a64_new_label(a);
        a64_cmp(a,0,31,0,program);
        a64_ldr64_uoff(a,1,26,ARM_ARGC);
        a64_mov_rr(a,true,2,0);
        a64_mov_imm64(a,0,0);
        a64_cmp(a,2,1,8,done);
        a64_ldr64_uoff(a,1,26,ARM_ARGV);
        a64_sub_imm(a,true,2,2,1);
        a64_emit(a,0xF8627820); // ldr x0,[x1,x2,lsl #3]
        a64_b(a,done);
        a64_bind(a,program);
        a64_ldr64_uoff(a,0,25,8);
        a64_bind(a,done);
    } else if name == "grant_fd" {
        let done = a64_new_label(a);
        a64_mov_rr(a,true,2,0);
        a64_mov_imm64(a,0,0xffffffffffffffff);
        a64_ldr64_uoff(a,1,26,ARM_DIR_COUNT);
        a64_cmp(a,2,1,2,done);
        a64_add_imm(a,true,1,26,ARM_DIRS);
        a64_emit(a,0xF8627820);
        a64_bind(a,done);
    } else if name == "buffer_get" {
        a64_ldr64_uoff(a,0,0,0);
        a64_emit(a,0xd50339bf); // dmb ishld after reading the join word
    }
    else if name == "buffer_set" { a64_str64_uoff(a,1,0,0); }
    else if name == "buffer_byte" { a64_emit(a,0x39400000); }
    else if name == "buffer_put" { a64_emit(a,0x39000001); }
    else if name == "output_limit" { a64_ldr64_uoff(a,0,26,ARM_OUTPUT); }
    else if name == "charge_output" {
        a64_ldr64_uoff(a,1,26,ARM_REMAINING);
        a64_cmp(a,0,1,8,trap);
        a64_sub_rr(a,true,1,1,0);
        a64_str64_uoff(a,1,26,ARM_REMAINING);
    } else if name == "alloc_buffer" || name == "store_reserve" {
        a64_mov_rr(a,true,1,0);
        a64_mov_imm64(a,0,0);
        a64_mov_imm64(a,2,if name == "store_reserve" { 0 } else { 3 });
        a64_mov_imm64(a,3,0x4022);
        a64_mov_imm64(a,4,0xffffffffffffffff);
        a64_mov_imm64(a,5,0);
        a64_syscall(a,222);
    } else if name == "free_buffer" { a64_syscall(a,215); }
    else if name == "store_cpu_mask" { a64_mov_imm64(a,0,0); }
    else if starts_with(name,"store_sha256_") || name == "root_cache" || name == "file_buffer" { a64_mov_imm64(a,0,0); }
    else if name == "tool_timer" && a.platform_call >= 0 { a64_syscall(a,0x7004); }
    else if name == "store_protect" { a64_syscall(a,226); }
    else if name == "store_advise" { a64_syscall(a,233); }
    else if name == "store_address" {
        a64_ldr64_uoff(a,1,26,0);
        a64_add_rr(a,true,0,0,1);
    } else if name == "store_copy" { a64_copy(a,false,false); }
    else if name == "store_switch" { a64_store_switch(a,trap); }
    else if name == "store_clone" { a64_store_clone(a); }
    else if name == "view_tid" { a64_syscall(a,178); }
    else if name == "view_control" { a64_ldr64_uoff(a,0,26,ARM_THREAD); }
    else if name == "view_clone" && a.worker >= 0 { a64_clone_worker(a); }
    else if name == "view_entry" && a.worker >= 0 { a64_worker_address(a); }
    else if name == "view_clock" { a64_process_syscall(a,113,2); }
    else if name == "view_fence" { a64_emit(a,0xd5033bbf); } // dmb ish
    else if name == "buffer_cas" {
        // An exclusive loop, because the first ARM64 processors have no CAS.
        let again = a64_new_label(a);
        let done = a64_new_label(a);
        a64_mov_rr(a,true,3,0);
        a64_bind(a,again);
        a64_emit(a,0xc85ffc60); // ldaxr x0,[x3]
        a64_cmp(a,0,1,1,done);
        a64_emit(a,0xc804fc62); // stlxr w4,x2,[x3]
        a64_cmp(a,4,31,1,again);
        a64_bind(a,done);
        a64_emit(a,0xd5033bbf);
    }
    else if name == "view_futex" { a64_process_syscall(a,98,8); }
    else if name == "sys_wait4" { a64_process_syscall(a,260,2); }
    else if name == "store_watch" { a64_store_timer(a); }
    else if name == "store_get_desc" {
        a64_frame(a,16,true);
        a64_str64_uoff(a,30,31,0);
        a64_mov_rr(a,true,9,0);
        a64_mov_rr(a,true,0,1);
        a64_emit(a,0xd63f0120);
        a64_ldr64_uoff(a,30,31,0);
        a64_frame(a,16,false);
    }
    else if name == "read_buffer" { a64_syscall(a,63); }
    else if name == "write_buffer" { a64_syscall(a,64); }
    else if name == "pread_buffer" { a64_syscall(a,67); }
    else if name == "sys_read" { a64_process_syscall(a,63,2); }
    else if name == "sys_write" { a64_process_syscall(a,64,2); }
    else if name == "tool_message" && a.platform_call >= 0 { a64_process_syscall(a,0x7000,2); }
    else if name == "tool_mkdir" && a.platform_call >= 0 { a64_process_syscall(a,0x7001,1); }
    else if name == "sys_close" { a64_syscall(a,57); }
    else if name == "sys_random" { a64_process_syscall(a,278,1); }
    else if name == "sys_sleep" { a64_process_syscall(a,101,3); }
    else if name == "sys_cwd" { a64_process_syscall(a,17,1); }
    else if name == "sys_openat2" {
        // Copy open_how so retries on another grant see the original flags.
        a64_frame(a,32,true);
        a64_add_rr(a,true,5,19,2);
        for i in 3 {
            let off = (i as u32)*8;
            a64_ldr64_uoff(a,2,5,off);
            if i == 0 { a64_open_flags(a); }
            a64_str64_uoff(a,2,31,off);
        }
        a64_get_sp(a,2);
        a64_process_syscall(a,437,2);
        a64_frame(a,32,false);
    } else if name == "sys_openat" { a64_open_flags(a); a64_process_syscall(a,56,2); }
    else if name == "sys_clone" {
        // Linux ARM64 takes TLS before child_tid.
        a64_mov_rr(a,true,9,3);
        a64_mov_rr(a,true,3,4);
        a64_mov_rr(a,true,4,9);
        a64_syscall(a,220);
    }
    else if name == "sys_epoll_create1" { a64_syscall(a,20); }
    else if name == "sys_epoll_ctl" { a64_epoll_ctl(a); }
    else if name == "sys_epoll_wait" { a64_epoll_wait(a); }
    else if name == "sys_eventfd2" { a64_syscall(a,19); }
    else if name == "sys_fcntl" { a64_syscall(a,25); }
    else if name == "sys_affinity" { a64_process_syscall(a,123,4); }
    else if name == "sys_exit_group" { a64_syscall(a,94); }
    else if name == "sys_getpid" { a64_syscall(a,172); }
    else if name == "sys_getppid" { a64_syscall(a,173); }
    else if name == "sys_prctl" { a64_syscall(a,167); }
    else if name == "sys_sigprocmask" { a64_process_syscall(a,135,6); }
    else if name == "sys_signalfd" { a64_process_syscall(a,74,2); }
    else if name == "sys_kill" { a64_syscall(a,129); }
    else if name == "sys_socketpair" { a64_process_syscall(a,199,8); }
    else if name == "sys_socket" { a64_syscall(a,198); }
    else if name == "sys_bind" { a64_process_syscall(a,200,2); }
    else if name == "sys_connect" || name == "sys_resolve_connect" { a64_process_syscall(a,203,2); }
    else if name == "sys_listen" { a64_syscall(a,201); }
    else if name == "sys_accept" { a64_process_syscall(a,242,6); }
    else if name == "sys_local" { a64_process_syscall(a,204,6); }
    else if name == "sys_remote" { a64_process_syscall(a,205,6); }
    else if name == "sys_shutdown" { a64_syscall(a,210); }
    else if name == "sys_set_option" { a64_process_syscall(a,208,8); }
    else if name == "sys_sock_error" { a64_process_syscall(a,209,24); }
    else if name == "sys_fionread" { a64_process_syscall(a,29,4); }
    else if name == "sys_send_guest" || name == "sys_recv_guest" {
        // Only the checked payload lives in the outer linear memory.
        a64_ldr64_uoff(a,9,26,0);
        a64_add_rr(a,true,1,1,9);
        a64_add_rr(a,true,4,4,19);
        if name == "sys_recv_guest" { a64_process_syscall(a,207,32); }
        else {
            let addressed = a64_new_label(a);
            a64_cmp(a,5,31,1,addressed);
            a64_mov_imm64(a,4,0);
            a64_bind(a,addressed);
            a64_syscall(a,206);
        }
    }
    else if name == "sys_poll" || name == "sys_poll_many" {
        // Linux arm64 has ppoll with a timespec instead of poll with ms.
        a64_frame(a,16,true);
        let forever = a64_new_label(a);
        let poll = a64_new_label(a);
        a64_cmp(a,2,31,11,forever);
        a64_mov_imm64(a,3,1000);
        a64_udiv(a,true,4,2,3);
        a64_str64_uoff(a,4,31,0);
        a64_mul(a,true,4,4,3);
        a64_sub_rr(a,true,2,2,4);
        a64_mov_imm64(a,3,1000000);
        a64_mul(a,true,2,2,3);
        a64_str64_uoff(a,2,31,8);
        a64_get_sp(a,2);
        a64_b(a,poll);
        a64_bind(a,forever);
        a64_mov_imm64(a,2,0);
        a64_bind(a,poll);
        a64_mov_imm64(a,3,0);
        a64_mov_imm64(a,4,8);
        if name == "sys_poll" { a64_add_rr(a,true,0,19,0); }
        a64_syscall(a,73);
        a64_frame(a,16,false);
    }
    else if name == "sys_unlinkat" { a64_process_syscall(a,35,2); }
    else if name == "sys_renameat" { a64_process_syscall(a,38,10); }
    else if name == "sys_mkdirat" { a64_process_syscall(a,34,2); }
    else if name == "sys_geteuid" { a64_syscall(a,175); }
    else if name == "sys_fchmod" { a64_syscall(a,52); }
    else if name == "sys_pread" { a64_process_syscall(a,67,2); }
    else if name == "sys_pwrite" { a64_process_syscall(a,68,2); }
    else if name == "sys_dup" { a64_syscall(a,23); }
    else if name == "sys_lseek" { a64_syscall(a,62); }
    else if name == "sys_truncate" { a64_syscall(a,46); }
    else if name == "sys_fdatasync" { a64_syscall(a,83); }
    else if name == "sys_utimensat" { a64_process_syscall(a,88,6); }
    else if name == "sys_linkat" { a64_process_syscall(a,37,10); }
    else if name == "sys_symlinkat" { a64_process_syscall(a,36,5); }
    else if name == "sys_fd_path" && a.macos { a64_process_syscall(a,MAC_FD_PATH,2); }
    else if name == "sys_readlinkat" { a64_process_syscall(a,78,6); }
    else if name == "sys_fsync" { a64_syscall(a,82); }
    else if name == "sys_getdents" { a64_process_syscall(a,61,2); }
    else if name == "sys_tcgets" { a64_process_syscall(a,29,4); }
    else if name == "sys_fstat" || name == "sys_fstatat" {
        if name == "sys_fstat" { a64_process_syscall(a,80,2); }
        else { a64_process_syscall(a,79,6); a64_mov_rr(a,true,1,2); }
        // The helper reads x64 stat offsets for link count and mode.
        // ARM64 puts mode at 16 and a 32-bit link count at 20.
        a64_emit(a,0xB9401022); // ldr w2,[x1,#16]
        a64_emit(a,0xB9401423); // ldr w3,[x1,#20]
        // Preserve the owner for the shared cache permission checks.
        a64_emit(a,0xB9401824); // ldr w4,[x1,#24] (uid)
        a64_str64_uoff(a,3,1,16);
        a64_emit(a,0xB9001822); // str w2,[x1,#24]
        a64_emit(a,0xB9001C24); // str w4,[x1,#28]
    } else if name == "sys_readlink" {
        a64_mov_rr(a,true,3,2);
        a64_mov_rr(a,true,2,1);
        a64_mov_rr(a,true,1,0);
        a64_mov_imm64(a,0,0xffffffffffffff9c);
        a64_process_syscall(a,78,6);
    } else { a64_b(a,trap); return; }
    if ty.len2 == 1 { a64_push_x22(a,0); }
    a64_host_return(a);
}

// The shared reactor exchanges packed 12-byte events. Linux AArch64
// aligns the data word to 8 bytes, giving each kernel event a 16-byte stride.
fn a64_epoll_ctl(a: A64Asm&) {
    a64_add_rr(a,true,9,19,3);
    a64_frame(a,16,true);
    a64_emit(a,0xb940012a); // ldr w10,[x9]
    a64_str64_uoff(a,10,31,0);
    a64_emit(a,0xf840412a); // ldur x10,[x9,#4]
    a64_str64_uoff(a,10,31,8);
    a64_get_sp(a,3);
    a64_syscall(a,21);
    a64_frame(a,16,false);
}

fn a64_epoll_wait(a: A64Asm&) {
    let finish = a64_new_label(a);
    let next = a64_new_label(a);
    // wt_reactor bounds count to 4096 and checks the packed output.
    a64_mov_rr(a,true,9,1);
    a64_frame(a,65536,true);
    a64_get_sp(a,1);
    a64_mov_imm64(a,4,0);
    a64_mov_imm64(a,5,8);
    a64_syscall(a,22); // epoll_pwait
    a64_cmp(a,0,31,13,finish);
    a64_mov_rr(a,true,10,0);
    a64_bind(a,next);
    a64_emit(a,0xb940002b); // ldr w11,[x1]
    a64_emit(a,0xb900012b); // str w11,[x9]
    a64_ldr64_uoff(a,11,1,8);
    a64_emit(a,0xf800412b); // stur x11,[x9,#4]
    a64_add_imm(a,true,1,1,16);
    a64_add_imm(a,true,9,9,12);
    a64_sub_imm(a,true,10,10,1);
    a64_cmp(a,10,31,1,next);
    a64_bind(a,finish);
    a64_frame(a,65536,false);
}
