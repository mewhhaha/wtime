namespace waot;

import std;
import types.types;
import decode.module;
import aot.elf;
import aot.a64_asm;
import aot.a64_host;
import aot.a64_tables;

fn a64_symbol(a: A64Asm&, names: u8[>..]&, syms: ElfSym[>..]&, name: const u8[:]) {
    let pos = (a.words.len as u64)*4;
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
    let messages: const u8[:][22] = [
        "Trap: unreachable",
        "Trap: out of bounds",
        "Trap: table out of bounds",
        "Trap: indirect call type mismatch",
        "Trap: integer divide by zero",
        "Trap: integer overflow",
        "Trap: invalid integer conversion",
        "ResourceLimit: call depth exhausted",
        "ResourceLimit: memory too large",
        "ResourceLimit: memory allocation overflow",
        "ResourceLimit: memory limit",
        "ResourceLimit: memory allocation failed",
        "module does not export _start",
        "Host: function value count mismatch",
        "'_start' is not a function",
        "Host: argument type mismatch",
        "host import result does not fit its declared type",
        "callback produced results when it shouldn't",
        "Host: host failure",
        "program exit",
        "Host: generator raised StopIteration",
        "Unsupported CPU ISA",
    ];
    for msg,i in messages {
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

fn a64_narrow(k: wtype::ValKind) -> bool {
    return k == wtype::ValKind.I32 || k == wtype::ValKind.F32;
}

fn a64_global_api(a: A64Asm&, m: const wdec::Module&, active: bool, set: bool) {
    let bad = a64_new_label(a);
    a64_handle(a,active,bad);
    a64_mov_imm64(a,5,LIB_GLOBALS);
    a64_add_rr(a,true,5,0,5);
    for ex in m.exports {
        if ex.kind != wtype::ExternalKind.Global { continue; }
        let ty = m.globals[ex.index].ty;
        if set && !ty.mutable { continue; }
        let miss = a64_new_label(a);
        a64_match_name(a,wdec::mod_slice(m,ex.name),miss);
        let k = ty.value.kind;
        if set {
            if a64_narrow(k) { a64_mov_rr(a,false,3,3); }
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
    return LIB_GLOBALS+32768+(m.data.len as u64)+(m.elements.len as u64);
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
fn a64_callback(a: A64Asm&, m: const wdec::Module&, imp: wdec::ImportRec, idx: u32, fail: i64) -> bool {
    let ft = m.subtypes[imp.type_idx];
    if ft.len1 > 2 || ft.len2 > 1 { return false; }
    a64_ldr64_uoff(a,9,26,LIB_CALLBACK);
    a64_cmp(a,9,31,0,fail);
    a64_mov_imm64(a,3,0);
    a64_mov_imm64(a,4,0);
    if ft.len1 > 0 {
        let k = m.val_types[ft.start1+ft.len1-1].kind;
        if k == wtype::ValKind.V128 { return false; }
        a64_pop_x22(a,if ft.len1 == 1 && k == wtype::ValKind.Ref { 3 } else { 4 });
        if a64_narrow(k) { a64_mov_rr(a,false,4,4); }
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
    a64_str64_uoff(a,6,31,8);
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
    a64_ldr64_uoff(a,6,31,8);
    a64_add_imm(a,true,31,6,0);
    a64_mov_imm64(a,2,1);
    a64_str64_uoff(a,2,26,LIB_STATE);
    a64_mov_rr(a,false,0,0);
    a64_cmp(a,0,31,1,fail);
    if ft.len2 != 0 {
        let k = m.val_types[ft.start2].kind;
        if k == wtype::ValKind.V128 { return false; }
        if a64_narrow(k) { a64_mov_rr(a,false,1,1); }
        a64_push_x22(a,1);
    }
    a64_mov_imm64(a,15,0);
    a64_ret(a);
    return true;
}

fn a64_release(a: A64Asm&, m: const wdec::Module&, label: i64) {
    let done = a64_new_label(a);
    a64_handle(a,false,done);
    a64_bind(a,label);
    a64_mov_rr(a,true,9,0);
    let no_memory = a64_new_label(a);
    a64_ldr64_uoff(a,0,9,LIB_MEMORY);
    a64_cmp(a,0,31,0,no_memory);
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
            a64_ldr64_uoff(a,1,10,off+16);
            a64_emit(a,0xD37DF021);
            a64_syscall(a,215);
            a64_bind(a,empty);
        }
        a64_mov_rr(a,true,0,10);
        a64_mov_imm64(a,1,(m.tables.len as u64)*24);
        a64_syscall(a,215);
        a64_bind(a,skip);
    }
    a64_mov_rr(a,true,0,9);
    a64_mov_imm64(a,1,a64_lib_size(m));
    a64_syscall(a,215);
    a64_bind(a,done);
    a64_ret(a);
}

fn a64_library_new(a: A64Asm&, m: const wdec::Module&, funcs: const i64[:]) -> bool {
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
    if !a64_tables(a,m,a.traps[12],true) || !a64_init_memory(a,m,a.traps[12],true) { return false; }
    if m.has_start {
        a64_bl(a,funcs[m.start_func]);
        a64_cmp(a,15,31,1,a.traps[1]);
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
fn a64_library_failure(a: A64Asm&, landing: i64, release: i64) {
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
            if a64_narrow(m.val_types[ty.start1].kind) { a64_mov_rr(a,false,3,3); }
            a64_push_x22(a,3);
        }
        a64_bl(a,funcs[ex.index]);
        a64_cmp(a,15,31,1,a.traps[1]);
        if ty.len2 == 1 {
            a64_pop_x22(a,0);
            if a64_narrow(m.val_types[ty.start2].kind) { a64_mov_rr(a,false,0,0); }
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
    var target: i64 = -1;
    for ex in m.exports {
        if ex.kind != wtype::ExternalKind.Func || wdec::mod_slice(m,ex.name) != name { continue; }
        let idx,_ = wdec::mod_func_type_idx(m,ex.index);
        let ty = m.subtypes[idx];
        if ty.len2 == 1 && m.val_types[ty.start2].kind == wtype::ValKind.I32 &&
            ty.len1 == (if arg { 1 } else { 0 }) && (!arg || m.val_types[ty.start1].kind == wtype::ValKind.I32) {
            target = funcs[ex.index];
        }
    }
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
        a64_ldr64_uoff(a,6,9,8);
        a64_add_imm(a,true,31,6,0);
        a64_ldr64_uoff(a,22,9,32);
    }
    if arg { a64_mov_rr(a,false,1,1); a64_push_x22(a,1); }
    a64_bl(a,target);
    a64_cmp(a,15,31,1,a.traps[1]);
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

fn a64_library(a: A64Asm&, m: const wdec::Module&, funcs: const i64[:], landing: i64,
    names: u8[>..]&, syms: ElfSym[>..]&) -> bool {
    let release = a64_new_label(a);
    let entry = a64_new_label(a);
    a64_library_failure(a,landing,release);
    a64_metadata(a,m,names,syms);
    a64_symbol(a,names,syms,"wtime_aot_new");
    if !a64_library_new(a,m,funcs) { return false; }
    a64_symbol(a,names,syms,"wtime_aot_drop");
    a64_release(a,m,release);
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
    syms[syms.len-1].size = (a.words.len as u64)*4-syms[syms.len-1].code_off;
    return true;
}
