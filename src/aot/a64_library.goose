namespace waot;

import std;
import types.types;
import decode.module;
import aot.elf;
import aot.library;
import aot.a64_asm;
import aot.native_exceptions;
import aot.a64_host;
import aot.pgo;
import aot.a64_pgo;
import aot.a64_tables;

fn a64_symbol(a: A64Asm&, names: u8[>..]&, syms: ElfSym[>..]&, name: const u8[:]) {
    let pos = (a64_here(a) as u64)*4;
    if syms.len > 0 { syms[syms.len-1].size = pos-syms[syms.len-1].code_off; }
    syms.push(ElfSym { name_start: names.len, name_len: name.len, code_off: pos, .. });
    names.append(name);
}

fn a64_status(a: A64Asm&, code: u64) {
    a64_mov_imm64(a,0,code);
    a64_ret(a);
}

fn a64_optional(a: A64Asm&, ptr: u32, value: u32, byte: bool) {
    let skip = a64_new_label(a);
    a64_cmp(a,ptr,31,0,skip);
    if byte { a64_emit(a,0x39000000 | (ptr<<5) | value); }
    else { a64_str64_uoff(a,value,ptr,0); }
    a64_bind(a,skip);
}

fn a64_string_result(a: A64Asm&, ptr: u32, bytes: const u8[:]) {
    a64_rodata(a,6,bytes);
    a64_optional(a,ptr,6,false);
    a64_mov_imm64(a,6,bytes.len as u64);
    a64_optional(a,ptr+1,6,false);
}

fn a64_metadata(a: A64Asm&, m: const wdec::Module&, names: u8[>..]&, syms: ElfSym[>..]&) {
    a64_symbol(a,names,syms,"wtime_aot_abi_version");
    a64_status(a,1);
    a64_symbol(a,names,syms,"wtime_aot_import_count");
    a64_status(a,m.imported_funcs);
    a64_symbol(a,names,syms,"wtime_aot_import_name");
    a64_mov_rr(a,false,0,0);
    for imp,i in m.imports {
        let next = a64_new_label(a);
        a64_mov_imm64(a,5,i as u64);
        a64_cmp(a,0,5,1,next);
        a64_string_result(a,1,wdec::mod_slice(m,imp.module_span));
        a64_string_result(a,3,wdec::mod_slice(m,imp.name_span));
        a64_status(a,0);
        a64_bind(a,next);
    }
    a64_status(a,1);
    a64_symbol(a,names,syms,"wtime_aot_trap_message");
    a64_emit(a,0x53001C00); // uxtb w0,w0
    for msg,i in LIBRARY_TRAPS {
        let next = a64_new_label(a);
        a64_mov_imm64(a,5,(i+1) as u64);
        a64_cmp(a,0,5,1,next);
        a64_string_result(a,1,msg);
        a64_status(a,0);
        a64_bind(a,next);
    }
    a64_status(a,1);
}

// Compare exactly X2 bytes starting at X1. Names may contain NULs.
fn a64_match_name(a: A64Asm&, name: const u8[:], miss: i64) {
    a64_mov_imm64(a,6,name.len as u64);
    a64_cmp(a,2,6,1,miss);
    if name.len == 0 { return; }
    a64_cmp(a,1,31,0,miss);
    a64_rodata(a,7,name);
    a64_mov_rr(a,true,8,1);
    let again = a64_new_label(a);
    a64_bind(a,again);
    a64_emit(a,0x384014E9); // ldrb w9,[x7],#1
    a64_emit(a,0x3840150A); // ldrb w10,[x8],#1
    a64_cmp(a,9,10,1,miss);
    a64_sub_imm(a,true,6,6,1);
    a64_cmp(a,6,31,1,again);
}

fn a64_handle(a: A64Asm&, active: bool, fail: i64) {
    a64_cmp(a,0,31,0,fail);
    if active {
        a64_ldr64_uoff(a,0,0,0);
        a64_cmp(a,0,31,0,fail);
    }
    a64_ldr64_uoff(a,6,0,LIB_STATE);
    a64_mov_imm64(a,7,if active { 2 } else { 0 });
    a64_cmp(a,6,7,1,fail);
}

fn a64_global_api(a: A64Asm&, m: const wdec::Module&, active: bool, set: bool) {
    let bad = a64_new_label(a);
    a64_handle(a,active,bad);
    a64_mov_imm64(a,5,LIB_GLOBALS);
    a64_add_rr(a,true,5,0,5);
    for ex in m.exports {
        if ex.kind != wtype::ExternalKind.Global { continue; }
        let ty = m.globals[ex.index].ty;
        if (set && !ty.mutable) || ty.value.kind == wtype::ValKind.V128 { continue; }
        let miss = a64_new_label(a);
        a64_match_name(a,wdec::mod_slice(m,ex.name),miss);
        let k = ty.value.kind;
        if set {
            if library_narrow(k) { a64_mov_rr(a,false,3,3); }
            a64_str64_uoff(a,3,5,ex.index*8);
        } else {
            a64_ldr64_uoff(a,6,5,ex.index*8);
            a64_optional(a,3,6,false);
            a64_mov_imm64(a,6,if k == wtype::ValKind.I32 { 0 } else if k == wtype::ValKind.I64 { 1 }
                else if k == wtype::ValKind.F32 { 2 } else if k == wtype::ValKind.F64 { 3 } else { 4 });
            a64_optional(a,4,6,true);
        }
        a64_status(a,0);
        a64_bind(a,miss);
    }
    a64_bind(a,bad);
    a64_status(a,1);
}

fn a64_mem_api(a: A64Asm&, active: bool) {
    let out = a64_new_label(a);
    a64_mov_imm64(a,3,0);
    a64_mov_imm64(a,4,0);
    a64_handle(a,active,out);
    a64_ldr64_uoff(a,3,0,LIB_MEMORY);
    a64_ldr64_uoff(a,4,0,LIB_LENGTH);
    a64_bind(a,out);
    a64_optional(a,1,3,false);
    a64_optional(a,2,4,false);
    a64_ret(a);
}

fn a64_grow_api(a: A64Asm&, m: const wdec::Module&) {
    let fail = a64_new_label(a);
    if m.memories.len > 0 {
        a64_handle(a,false,fail);
        a64_ldr64_uoff(a,2,0,LIB_LENGTH);
        a64_ldr64_uoff(a,3,0,LIB_CAPACITY);
        a64_sub_rr(a,true,3,3,2);
        a64_mov_imm64(a,4,m.memories[0].page_size_log2);
        a64_lsrv(a,true,3,3,4);
        a64_cmp(a,1,3,8,fail);
        a64_lslv(a,true,1,1,4);
        a64_add_rr(a,true,1,1,2);
        a64_str64_uoff(a,1,0,LIB_LENGTH);
        a64_lsrv(a,true,0,2,4);
        a64_ret(a);
    }
    a64_bind(a,fail);
    a64_status(a,0xffffffffffffffff);
}

// X28 points at this host save area even while SP is on the guest stack.
// Slots at 96 and 104 hold the result and trap addresses. Slot 112 is
// zero for construction, one for a normal call and two for reentry.
fn a64_enter_api(a: A64Asm&, result: u32, trap: u32) {
    a64_frame(a,128,true);
    for i in 12 { a64_str64_uoff(a,19+(i as u32),31,(i as u32)*8); }
    a64_get_sp(a,28);
    a64_str64_uoff(a,result,28,96);
    a64_str64_uoff(a,trap,28,104);
}

fn a64_leave_api(a: A64Asm&) {
    a64_add_imm(a,true,31,28,0);
    for i in 12 { a64_ldr64_uoff(a,19+(i as u32),31,(i as u32)*8); }
    a64_frame(a,128,false);
    a64_ret(a);
}

fn a64_lib_size(m: const wdec::Module&) -> u64 {
    return LIB_GLOBALS+native_state_bytes(m);
}

fn a64_library_stacks(a: A64Asm&) {
    a64_mov_imm64(a,27,LIB_GUEST_TOP);
    a64_add_rr(a,true,27,26,27);
    a64_mov_imm64(a,21,16777216);
    a64_add_rr(a,true,21,27,21);
    a64_mov_rr(a,true,22,21);
    a64_mov_imm64(a,6,1);
    a64_str64_uoff(a,6,26,LIB_STATE);
    a64_add_imm(a,true,31,27,0);
}

// A callback sees a short-lived active context on the host stack. The
// guest cannot supply or inspect any of these native addresses.
fn a64_callback(a: A64Asm&, m: const wdec::Module&, imp: wdec::ImportRec, idx: u32, fail: i64, roles: const u8[:]) -> bool {
    let ft = m.subtypes[imp.type_idx];
    if ft.len1 > 2 || ft.len2 > 1 { return false; }
    if wdec::mod_slice(m,imp.module_span) == "squid:par" && wdec::mod_slice(m,imp.name_span) == "dispatch" {
        a64_check_rw(a,roles,26,fail);
    }
    a64_ldr64_uoff(a,9,26,LIB_CALLBACK);
    a64_cmp(a,9,31,0,fail);
    a64_mov_imm64(a,3,0);
    a64_mov_imm64(a,4,0);
    if ft.len1 > 0 {
        let k = m.val_types[ft.start1+ft.len1-1].kind;
        if k == wtype::ValKind.V128 { return false; }
        a64_pop_x22(a,if ft.len1 == 1 && k == wtype::ValKind.Ref { 3 } else { 4 });
        if library_narrow(k) { a64_mov_rr(a,false,4,4); }
        if ft.len1 == 2 {
            if m.val_types[ft.start1].kind != wtype::ValKind.Ref { return false; }
            a64_pop_x22(a,3);
        }
    }
    a64_str64_uoff(a,20,26,LIB_LENGTH);
    a64_mov_imm64(a,2,2);
    a64_str64_uoff(a,2,26,LIB_STATE);
    a64_get_sp(a,6);
    a64_sub_imm(a,true,31,28,48);
    a64_str64_uoff(a,26,31,0);
    a64_str64_uoff(a,19,31,8); // ActiveCall.mem
    a64_str64_uoff(a,6,31,40);
    a64_str64_uoff(a,31,31,16);
    a64_str64_uoff(a,30,31,24);
    a64_str64_uoff(a,22,31,32);
    a64_ldr64_uoff(a,0,26,LIB_USER);
    a64_get_sp(a,1);
    a64_mov_imm64(a,2,idx);
    a64_add_imm(a,true,5,31,16);
    a64_emit(a,0xD63F0120); // blr x9
    a64_ldr64_uoff(a,30,31,24);
    a64_ldr64_uoff(a,20,26,LIB_LENGTH);
    a64_ldr64_uoff(a,1,31,16);
    a64_ldr64_uoff(a,6,31,40);
    a64_add_imm(a,true,31,6,0);
    a64_mov_imm64(a,2,1);
    a64_str64_uoff(a,2,26,LIB_STATE);
    a64_mov_rr(a,false,0,0);
    a64_cmp(a,0,31,1,fail);
    if ft.len2 != 0 {
        let k = m.val_types[ft.start2].kind;
        if k == wtype::ValKind.V128 { return false; }
        if library_narrow(k) { a64_mov_rr(a,false,1,1); }
        a64_push_x22(a,1);
    }
    a64_mov_imm64(a,15,0);
    a64_ret(a);
    return true;
}

// Every owned region is a separate private anonymous mapping. Discard
// the pages before unmapping so sparse guest heaps stay sparse. If the
// kernel declines MADV_DONTNEED, clear the live bytes explicitly.
// X0 is the mapping base and X1 the live byte count. Preserve both.
fn a64_scrub(a: A64Asm&) {
    if !a.spectre { return; }
    let done = a64_new_label(a);
    a64_cmp(a,1,31,0,done);
    a64_mov_rr(a,true,6,0);
    a64_mov_imm64(a,2,4); // MADV_DONTNEED
    a64_syscall(a,233);
    a64_mov_rr(a,true,7,0);
    a64_mov_rr(a,true,0,6);
    a64_cmp(a,7,31,0,done);
    a64_mov_rr(a,true,7,1);
    let clear_next = a64_new_label(a);
    a64_bind(a,clear_next);
    a64_emit(a,0x380014df); // strb wzr,[x6],#1
    a64_sub_imm(a,true,7,7,1);
    a64_cmp(a,7,31,1,clear_next);
    a64_bind(a,done);
    a64_spec_barrier(a);
}

fn a64_release(a: A64Asm&, m: const wdec::Module&, label: i64, pgo: const Pgo&, roles: const u8[:]) {
    let done = a64_new_label(a);
    a64_handle(a,false,done);
    if pgo.path.len != 0 { a64_profile_finish(a,pgo,0); }
    a64_bind(a,label);
    a64_mov_rr(a,true,9,0);
    if pgo.path.len != 0 {
        let empty = a64_new_label(a);
        a64_ldr64_uoff(a,0,9,a.profile_base);
        a64_cmp(a,0,31,0,empty);
        a64_mov_imm64(a,1,pgo.image.len as u64);
        a64_scrub(a);
        a64_syscall(a,215);
        a64_bind(a,empty);
    }
    for i in 1..roles.len {
        if roles[i] != 0 { continue; }
        let off = a64_view_offset(a,i as u32);
        let empty = a64_new_label(a);
        a64_ldr64_uoff(a,0,9,off);
        a64_cmp(a,0,31,0,empty);
        if a.spectre {
            a64_ldr64_uoff(a,1,9,off+8);
            a64_scrub(a);
        }
        a64_ldr64_uoff(a,1,9,off+16);
        a64_syscall(a,215);
        a64_bind(a,empty);
    }
    let no_memory = a64_new_label(a);
    a64_ldr64_uoff(a,0,9,LIB_MEMORY);
    a64_cmp(a,0,31,0,no_memory);
    if a.spectre {
        a64_ldr64_uoff(a,1,9,LIB_LENGTH);
        a64_scrub(a);
    }
    a64_ldr64_uoff(a,1,9,LIB_CAPACITY);
    a64_syscall(a,215);
    a64_bind(a,no_memory);
    if m.tables.len > 0 {
        let skip = a64_new_label(a);
        a64_ldr64_uoff(a,10,9,LIB_TABLES);
        a64_cmp(a,10,31,0,skip);
        for i in m.tables.len {
            let empty = a64_new_label(a);
            let off = (i as u32)*24;
            a64_ldr64_uoff(a,0,10,off);
            a64_cmp(a,0,31,0,empty);
            if a.spectre {
                a64_ldr64_uoff(a,1,10,off+8);
                a64_emit(a,0xD37DF021);
                a64_scrub(a);
            }
            a64_ldr64_uoff(a,1,10,off+16);
            a64_emit(a,0xD37DF021);
            a64_syscall(a,215);
            a64_bind(a,empty);
        }
        a64_mov_rr(a,true,0,10);
        a64_mov_imm64(a,1,(m.tables.len as u64)*24);
        a64_scrub(a);
        a64_syscall(a,215);
        a64_bind(a,skip);
    }
    a64_mov_rr(a,true,0,9);
    a64_mov_imm64(a,1,a64_lib_size(m));
    a64_scrub(a);
    a64_syscall(a,215);
    a64_bind(a,done);
    a64_ret(a);
}

fn a64_library_new(a: A64Asm&, m: const wdec::Module&, funcs: const i64[:], pgo: const Pgo&, roles: const u8[:]) -> bool {
    let failed = a64_new_label(a);
    a64_enter_api(a,31,3);
    a64_str64_uoff(a,31,28,112);
    a64_mov_rr(a,true,19,0);
    a64_mov_rr(a,true,20,1);
    a64_mov_rr(a,true,21,2);
    a64_map(a,a64_lib_size(m),failed);
    a64_mov_rr(a,true,26,0);
    a64_str64_uoff(a,19,26,LIB_USER);
    a64_str64_uoff(a,20,26,LIB_CALLBACK);
    a64_str64_uoff(a,21,26,LIB_LIMIT);
    a64_library_stacks(a);
    if !a64_tables(a,m,a.traps[12],true) || !a64_init_memory(a,m,a.traps[12],true,roles) { return false; }
    if pgo.path.len != 0 { a64_profile_init(a,pgo,a.traps[12]); }
    if m.has_start {
        a64_bl(a,funcs[m.start_func]);
        if m.tags.len > 0 { a64_cmp(a,15,31,1,a.traps[1]); }
    }
    a64_str64_uoff(a,20,26,LIB_LENGTH);
    a64_str64_uoff(a,31,26,LIB_STATE);
    a64_mov_rr(a,true,0,26);
    a64_leave_api(a);
    a64_bind(a,failed);
    a64_ldr64_uoff(a,6,28,104);
    a64_mov_imm64(a,7,12);
    a64_optional(a,6,7,true);
    a64_mov_imm64(a,0,0);
    a64_leave_api(a);
    return true;
}

// All guest traps converge here with X16 holding the protocol code. A
// failed constructor releases every mapping that was acquired so far.
fn a64_library_failure(a: A64Asm&, landing: i64, release: i64, cleanup: i64) {
    a64_bind(a,landing);
    a64_add_imm(a,true,31,28,0);
    a64_ldr64_uoff(a,6,28,104);
    a64_optional(a,6,16,true);
    let call = a64_new_label(a);
    a64_ldr64_uoff(a,7,28,112);
    a64_cmp(a,7,31,1,call);
    a64_mov_rr(a,true,0,26);
    a64_bl(a,release);
    a64_mov_imm64(a,0,0);
    a64_leave_api(a);
    a64_bind(a,call);
    a64_str64_uoff(a,20,26,LIB_LENGTH);
    let nested = a64_new_label(a);
    let status = a64_new_label(a);
    a64_mov_imm64(a,6,2);
    a64_cmp(a,7,6,0,nested);
    a64_str64_uoff(a,31,26,LIB_STATE);
    a64_b(a,status);
    a64_bind(a,nested);
    a64_resume_callback(a);
    a64_bind(a,status);
    a64_mov_imm64(a,0,1);
    let done = a64_new_label(a);
    a64_mov_imm64(a,7,19);
    a64_cmp(a,16,7,1,done);
    a64_mov_imm64(a,0,2);
    a64_bind(a,done);
    a64_ldr64_uoff(a,7,28,112);
    a64_mov_imm64(a,6,3);
    a64_cmp(a,7,6,0,cleanup);
    a64_leave_api(a);
}

fn a64_call_api(a: A64Asm&, m: const wdec::Module&, funcs: const i64[:], entry: i64) {
    a64_bind(a,entry);
    let missing = a64_new_label(a);
    let busy = a64_new_label(a);
    let done = a64_new_label(a);
    a64_cmp(a,0,31,0,missing);
    a64_ldr64_uoff(a,6,0,LIB_STATE);
    a64_cmp(a,6,31,1,busy);
    for ex in m.exports {
        if ex.kind != wtype::ExternalKind.Func { continue; }
        let idx,_ = wdec::mod_func_type_idx(m,ex.index);
        let ty = m.subtypes[idx];
        if ty.len1 > 1 || ty.len2 > 1 ||
            (ty.len1 == 1 && m.val_types[ty.start1].kind == wtype::ValKind.V128) ||
            (ty.len2 == 1 && m.val_types[ty.start2].kind == wtype::ValKind.V128) { continue; }
        let miss = a64_new_label(a);
        a64_match_name(a,wdec::mod_slice(m,ex.name),miss);
        a64_enter_api(a,4,5);
        a64_mov_rr(a,true,26,0);
        a64_mov_imm64(a,6,1);
        a64_str64_uoff(a,6,28,112);
        a64_ldr64_uoff(a,19,26,LIB_MEMORY);
        a64_ldr64_uoff(a,20,26,LIB_LENGTH);
        a64_ldr64_uoff(a,23,26,LIB_CAPACITY);
        a64_ldr64_uoff(a,24,26,LIB_TABLES);
        a64_library_stacks(a);
        if ty.len1 == 1 {
            if library_narrow(m.val_types[ty.start1].kind) { a64_mov_rr(a,false,3,3); }
            a64_push_x22(a,3);
        }
        a64_bl(a,funcs[ex.index]);
        if m.tags.len > 0 { a64_cmp(a,15,31,1,a.traps[1]); }
        if ty.len2 == 1 {
            a64_pop_x22(a,0);
            if library_narrow(m.val_types[ty.start2].kind) { a64_mov_rr(a,false,0,0); }
        } else { a64_mov_imm64(a,0,0); }
        a64_b(a,done);
        a64_bind(a,miss);
    }
    a64_bind(a,missing);
    a64_status(a,3);
    a64_bind(a,busy);
    a64_mov_imm64(a,6,19);
    a64_optional(a,5,6,true);
    a64_status(a,2);
    a64_bind(a,done);
    a64_ldr64_uoff(a,6,28,96);
    a64_optional(a,6,0,false);
    a64_str64_uoff(a,20,26,LIB_LENGTH);
    a64_str64_uoff(a,31,26,LIB_STATE);
    a64_mov_imm64(a,0,0);
    a64_leave_api(a);
}

fn a64_resume_callback(a: A64Asm&) {
    a64_ldr64_uoff(a,6,26,LIB_DEPTH);
    a64_sub_imm(a,true,6,6,1);
    a64_str64_uoff(a,6,26,LIB_DEPTH);
    a64_mov_imm64(a,6,2);
    a64_str64_uoff(a,6,26,LIB_STATE);
}

// The three fixed calls write a four-byte result. Active calls resume
// below the suspended frames, including a separate operand stack cursor.
fn a64_fixed_call(a: A64Asm&, m: const wdec::Module&, funcs: const i64[:], name: const u8[:], active: bool) {
    let arg = name != "wtime:finish_invocation";
    let target = library_fixed_target(m,funcs,name,arg);
    if target < 0 { a64_status(a,3); return; }
    let fail = a64_new_label(a);
    let deep = a64_new_label(a);
    let trap: u32 = if arg { 3 } else { 2 };
    a64_mov_rr(a,true,9,0);
    a64_handle(a,active,fail);
    if active {
        a64_ldr64_uoff(a,6,0,LIB_DEPTH);
        a64_mov_imm64(a,7,16);
        a64_cmp(a,6,7,2,deep);
        a64_add_imm(a,true,6,6,1);
        a64_str64_uoff(a,6,0,LIB_DEPTH);
    }
    a64_enter_api(a,trap-1,trap);
    a64_mov_imm64(a,6,if active { 2 } else { 1 });
    a64_str64_uoff(a,6,28,112);
    a64_mov_rr(a,true,26,0);
    a64_ldr64_uoff(a,19,26,LIB_MEMORY);
    a64_ldr64_uoff(a,20,26,LIB_LENGTH);
    a64_ldr64_uoff(a,23,26,LIB_CAPACITY);
    a64_ldr64_uoff(a,24,26,LIB_TABLES);
    a64_library_stacks(a);
    if active {
        a64_ldr64_uoff(a,6,9,40);
        a64_add_imm(a,true,31,6,0);
        a64_ldr64_uoff(a,22,9,32);
    }
    if arg { a64_mov_rr(a,false,1,1); a64_push_x22(a,1); }
    a64_bl(a,target);
    if m.tags.len > 0 { a64_cmp(a,15,31,1,a.traps[1]); }
    a64_pop_x22(a,0);
    a64_ldr64_uoff(a,6,28,96);
    let skip = a64_new_label(a);
    a64_cmp(a,6,31,0,skip);
    a64_emit(a,0xB90000C0); // str w0,[x6]
    a64_bind(a,skip);
    a64_str64_uoff(a,20,26,LIB_LENGTH);
    if active { a64_resume_callback(a); } else { a64_str64_uoff(a,31,26,LIB_STATE); }
    a64_mov_imm64(a,0,0);
    a64_leave_api(a);
    a64_bind(a,fail);
    a64_mov_imm64(a,6,19);
    a64_optional(a,trap,6,true);
    a64_status(a,2);
    a64_bind(a,deep);
    a64_mov_imm64(a,6,8);
    a64_optional(a,trap,6,true);
    a64_status(a,1);
}

fn a64_library(a: A64Asm&, m: const wdec::Module&, funcs: const i64[:], landing: i64, roles: const u8[:],
    names: u8[>..]&, syms: ElfSym[>..]&, pgo: const Pgo&) -> bool {
    let release = a64_new_label(a);
    let entry = a64_new_label(a);
    let cleanup = a64_new_label(a);
    a64_library_failure(a,landing,release,cleanup);
    a64_metadata(a,m,names,syms);
    a64_symbol(a,names,syms,"wtime_aot_new");
    if !a64_library_new(a,m,funcs,pgo,roles) { return false; }
    a64_symbol(a,names,syms,"wtime_aot_drop");
    a64_release(a,m,release,pgo,roles);
    a64_symbol(a,names,syms,"wtime_aot_call_export");
    a64_call_api(a,m,funcs,entry);
    a64_symbol(a,names,syms,"wtime_aot_call_allocate");
    a64_fixed_call(a,m,funcs,"wtime:allocate",false);
    a64_symbol(a,names,syms,"wtime_aot_call_reset");
    a64_fixed_call(a,m,funcs,"wtime:reset",false);
    a64_symbol(a,names,syms,"wtime_aot_call_finish_invocation");
    a64_fixed_call(a,m,funcs,"wtime:finish_invocation",false);
    a64_symbol(a,names,syms,"wtime_aot_mem_data");
    a64_mem_api(a,false);
    a64_symbol(a,names,syms,"wtime_aot_mem_grow");
    a64_grow_api(a,m);
    a64_symbol(a,names,syms,"wtime_aot_get_global");
    a64_global_api(a,m,false,false);
    a64_symbol(a,names,syms,"wtime_aot_set_global");
    a64_global_api(a,m,false,true);
    a64_symbol(a,names,syms,"wtime_aot_active_mem_data");
    a64_mem_api(a,true);
    a64_symbol(a,names,syms,"wtime_aot_active_allocate");
    a64_fixed_call(a,m,funcs,"wtime:allocate",true);
    a64_symbol(a,names,syms,"wtime_aot_active_reset");
    a64_fixed_call(a,m,funcs,"wtime:reset",true);
    a64_symbol(a,names,syms,"wtime_aot_active_get_global");
    a64_global_api(a,m,true,false);
    a64_symbol(a,names,syms,"wtime_aot_bind_ro_memory");
    a64_bind_view(a,m,roles,VIEW_RO,true);
    a64_symbol(a,names,syms,"wtime_aot_unbind_ro_memory");
    a64_bind_view(a,m,roles,VIEW_RO,false);
    a64_symbol(a,names,syms,"wtime_aot_bind_rw_memory");
    a64_bind_view(a,m,roles,VIEW_RW,true);
    a64_symbol(a,names,syms,"wtime_aot_unbind_rw_memory");
    a64_bind_view(a,m,roles,VIEW_RW,false);
    a64_symbol(a,names,syms,"wtime_aot_call_pure_worker");
    a64_worker(a,m,funcs,roles,release,cleanup);
    syms[syms.len-1].size = (a64_here(a) as u64)*4-syms[syms.len-1].code_off;
    return true;
}

fn a64_check_rw(a: A64Asm&, roles: const u8[:], ctx: u32, fail: i64) {
    for role,i in roles {
        if role != VIEW_RW { continue; }
        a64_ldr64_uoff(a,6,ctx,a64_view_offset(a,i as u32)+16);
        a64_cmp(a,6,31,1,fail);
    }
}

// X2..X8 is a nonempty interval. Compare against each live reservation
// before publishing the chosen descriptor at X0+X5.
fn a64_disjoint(a: A64Asm&, base: u32, length: u32, fail: i64) {
    let next = a64_new_label(a);
    a64_ldr64_uoff(a,9,0,length);
    a64_cmp(a,9,31,0,next);
    a64_ldr64_uoff(a,10,0,base);
    a64_cmp(a,8,10,9,next);
    a64_add_rr(a,true,9,9,10);
    a64_cmp(a,2,9,3,fail);
    a64_bind(a,next);
}

fn a64_bind_view(a: A64Asm&, m: const wdec::Module&, roles: const u8[:], role: u8, bind: bool) {
    var has_role = false;
    for kind in roles { if kind == role { has_role = true; break; } }
    if !has_role { a64_status(a,1); return; }
    let fail = a64_new_label(a);
    let selected = a64_new_label(a);
    let publish = a64_new_label(a);
    a64_handle(a,false,fail);
    a64_mov_rr(a,false,1,1);
    for kind,i in roles {
        if kind != role { continue; }
        let next = a64_new_label(a);
        a64_mov_imm64(a,6,i as u64);
        a64_cmp(a,1,6,1,next);
        a64_mov_imm64(a,5,a64_view_offset(a,i as u32));
        if bind { a64_mov_imm64(a,6,m.memories[i].limits.max<<16); }
        a64_b(a,selected);
        a64_bind(a,next);
    }
    a64_bind(a,fail);
    a64_status(a,1);
    a64_bind(a,selected);
    if bind {
        a64_cmp(a,3,6,8,fail);
        a64_cmp(a,3,31,0,publish);
        a64_cmp(a,2,31,0,fail);
        a64_add_rr(a,true,8,2,3);
        a64_cmp(a,8,2,3,fail);
        a64_disjoint(a,LIB_MEMORY,LIB_CAPACITY,fail);
        for kind,i in roles {
            if i == 0 || (kind == VIEW_RO && role == VIEW_RO) { continue; }
            let next = a64_new_label(a);
            a64_mov_imm64(a,6,i as u64);
            a64_cmp(a,1,6,0,next);
            let off = a64_view_offset(a,i as u32);
            a64_disjoint(a,off,if kind == 0 { off+16 } else { off+8 },fail);
            a64_bind(a,next);
        }
    } else {
        a64_mov_imm64(a,2,0);
        a64_mov_imm64(a,3,0);
    }
    a64_bind(a,publish);
    a64_add_rr(a,true,5,0,5);
    a64_str64_uoff(a,2,5,0);
    a64_str64_uoff(a,3,5,8);
    if role == VIEW_RW {
        a64_mov_imm64(a,6,if bind { 1 } else { 0 });
        a64_str64_uoff(a,6,5,16);
    }
    a64_status(a,0);
}

fn a64_worker_error(a: A64Asm&, trap: u32, code: u64) {
    a64_mov_imm64(a,6,code);
    a64_optional(a,trap,6,true);
    a64_status(a,if code == 19 { 2 } else { 1 });
}

// Worker handles own the stacks, drop flags, globals and table snapshot.
// Never release a parent allocation, even if a trap interrupts setup.
fn a64_worker(a: A64Asm&, m: const wdec::Module&, funcs: const i64[:], roles: const u8[:],
    release: i64, cleanup: i64) {
    let fail = a64_new_label(a);
    let bounds = a64_new_label(a);
    let enter = a64_new_label(a);
    let failed = a64_new_label(a);
    let done = a64_new_label(a);
    a64_handle(a,true,fail);
    a64_cmp(a,2,31,0,fail);
    a64_check_rw(a,roles,0,fail);
    var slots: u32[>..] = [];
    let size = library_workers(m,slots);
    a64_mov_rr(a,false,1,1);
    a64_mov_imm64(a,6,size);
    a64_cmp(a,1,6,2,bounds);
    var targets: i64[>..] = [];
    for entry,i in slots {
        if library_worker_width(m,entry) == 0 { continue; }
        a64_mov_imm64(a,6,i as u64);
        a64_cmp(a,1,6,0,enter);
        targets.push(i);
    }
    a64_worker_error(a,4,4);
    a64_bind(a,fail);
    a64_worker_error(a,4,19);
    a64_bind(a,bounds);
    a64_worker_error(a,4,3);
    if targets.len > 0 {
        a64_bind(a,enter);
        a64_spec_barrier(a);
        a64_enter_api(a,3,4);
        a64_mov_imm64(a,6,3);
        a64_str64_uoff(a,6,28,112);
        a64_mov_rr(a,true,19,0);
        a64_mov_rr(a,true,23,1);
        a64_mov_rr(a,true,25,2);
        a64_map(a,a64_lib_size(m),failed);
        a64_mov_rr(a,true,26,0);
        a64_mov_rr(a,true,1,19);
        a64_mov_imm64(a,2,4096);
        a64_copy(a,false,false);
        a64_mov_imm64(a,2,LIB_GLOBALS);
        a64_add_rr(a,true,0,26,2);
        a64_add_rr(a,true,1,19,2);
        a64_mov_imm64(a,2,native_globals_bytes(m));
        if m.tags.len != 0 {
            a64_add_rr(a,true,3,1,2);
            a64_ldr64_uoff(a,3,3,0);
            a64_add_rr(a,true,2,2,3);
            a64_add_imm(a,true,2,2,NATIVE_EXN_HEADER);
        }
        a64_copy(a,false,false);
        a64_str64_uoff(a,31,26,LIB_CALLBACK);
        a64_ldr64_uoff(a,12,26,LIB_TABLES);
        a64_str64_uoff(a,31,26,LIB_TABLES);
        a64_ldr64_uoff(a,19,26,LIB_MEMORY);
        a64_ldr64_uoff(a,20,26,LIB_LENGTH);
        a64_library_stacks(a);
        // Recreate the descriptor array and copy the live entries of
        // every table. The first table is static, others can be mutable.
        a64_map(a,(m.tables.len as u64)*24,a.traps[12]);
        a64_mov_rr(a,true,24,0);
        a64_str64_uoff(a,24,26,LIB_TABLES);
        for i in m.tables.len {
            let off = (i as u32)*24;
            let skip = a64_new_label(a);
            a64_ldr64_uoff(a,1,12,off+16);
            a64_cmp(a,1,31,0,skip);
            a64_str64_uoff(a,1,24,off+16);
            a64_emit(a,0xD37DF021); // lsl x1,x1,#3
            a64_mov_imm64(a,0,0);
            a64_map_length(a,a.traps[12]);
            a64_str64_uoff(a,0,24,off);
            a64_ldr64_uoff(a,1,12,off);
            a64_ldr64_uoff(a,2,12,off+8);
            a64_str64_uoff(a,2,24,off+8);
            a64_emit(a,0xD37DF042); // lsl x2,x2,#3
            a64_copy(a,false,false);
            a64_bind(a,skip);
        }
        a64_mov_rr(a,true,11,23);
        a64_mov_rr(a,true,23,20);
        for slot,i in targets {
            let next = a64_new_label(a);
            let entry = slots[slot];
            let wide = library_worker_width(m,entry) == 8;
            if i+1 < targets.len {
                a64_mov_imm64(a,6,slot as u64);
                a64_cmp(a,11,6,1,next);
            }
            for arg in 4 {
                a64_ldr64_uoff(a,0,25,(8*arg) as u32);
                if !wide { a64_mov_rr(a,false,0,0); }
                a64_push_x22(a,0);
            }
            a64_bl(a,funcs[entry-1]);
            if m.tags.len > 0 { a64_cmp(a,15,31,1,a.traps[1]); }
            a64_pop_x22(a,0);
            if !wide { a64_mov_rr(a,false,0,0); }
            a64_b(a,done);
            a64_bind(a,next);
        }
        a64_bind(a,done);
        a64_ldr64_uoff(a,6,28,96);
        a64_optional(a,6,0,false);
        a64_mov_imm64(a,0,0);
        a64_b(a,cleanup);
        a64_bind(a,failed);
        a64_ldr64_uoff(a,6,28,104);
        a64_mov_imm64(a,7,19);
        a64_optional(a,6,7,true);
        a64_mov_imm64(a,0,2);
        a64_leave_api(a);
    }
    a64_bind(a,cleanup);
    a64_add_imm(a,true,31,28,0);
    a64_mov_rr(a,true,25,0);
    for i in 1..roles.len {
        if roles[i] == 0 { a64_str64_uoff(a,31,26,a64_view_offset(a,i as u32)); }
    }
    a64_str64_uoff(a,31,26,LIB_MEMORY);
    // The worker borrows its parent's profile just like the linear memory.
    a64_str64_uoff(a,31,26,a.profile_base);
    a64_mov_rr(a,true,0,26);
    a64_bl(a,release);
    a64_mov_rr(a,true,0,25);
    a64_leave_api(a);
}
