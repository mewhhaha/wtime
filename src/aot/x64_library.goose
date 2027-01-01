namespace waot;

import binary;
import std;
import types.types;
import decode.module;
import aot.elf;
import aot.library;
import aot.native_exceptions;
import aot.x64_asm;
import aot.x64_host;
import aot.store_calls;
import aot.pgo;
import aot.x64_counts;
import aot.x64_pgo;
import aot.x64_tables;

// SysV Library Protocol v1. The first 128 bytes of each mapping are the
// existing R15 context, followed by globals, drop flags and a guest stack.
// The lazy direct wrappers have their own context with a null host frame.
let XL_LIMIT: i32 = 16;
let XL_MEMORY: i32 = 32;
let XL_LENGTH: i32 = 40;
let XL_USER: i32 = 56;
let XL_CALLBACK: i32 = 64;
let XL_HOST_SP: i32 = 72;
let XL_STATE: i32 = 80; // 0 idle, 1 guest executing, 2 host callback
let XL_FLOOR: i32 = 88;
let XL_STACK_MARGIN: i32 = 4160;
let XL_DEPTH: i32 = 96;
let XL_RESERVED: i32 = 104;
let XL_WORKER_LEN: i32 = 112;
let XL_CONTEXT: i32 = 16384;
let XL_WORKER_LOCK: i32 = XL_CONTEXT-16;
let XL_WORKER_POOL: i32 = XL_CONTEXT-8;
let XL_STACK_BASE: i32 = XL_CONTEXT+4096;
fn xl_stack_size() -> i32 { return if x64_stack_mib > 0 { (x64_stack_mib<<20) as i32 } else { 8388608 }; }
fn xl_stack_top() -> i32 { return XL_STACK_BASE+xl_stack_size(); }

fn xl_symbol(a: X64Asm&, names: u8[>..]&, syms: ElfSym[>..]&, name: const u8[:]) {
    let pos = a.code.len as u64;
    if syms.len > 0 { syms[syms.len-1].size = pos-syms[syms.len-1].code_off; }
    syms.push(ElfSym { name_start: names.len, name_len: name.len, code_off: pos, .. });
    names.append(name);
}

fn xl_status(a: X64Asm&, code: u32) {
    if code == 0 { x64_xor_rr(a,false,RAX,RAX); } else { x64_mov_ri32(a,RAX,code); }
    x64_ret(a);
}

fn xl_zero(a: X64Asm&, reg: u8, target: i64) {
    x64_test_rr(a,true,reg,reg);
    x64_jcc(a,CC_E,target);
}

fn xl_optional(a: X64Asm&, ptr: u8, src: u8, width: u8) {
    let skip = x64_new_label(a);
    xl_zero(a,ptr,skip);
    if width == 1 {
        x64_rex_byte(a,false,src,0,ptr);
        a.code.push(0x88);
        x64_modrm_disp(a,src,ptr,0);
    } else { x64_mov_mr(a,width == 8,ptr,0,src); }
    x64_bind(a,skip);
}

fn xl_string(a: X64Asm&, ptr: u8, length: u8, bytes: const u8[:]) {
    let offset = x64_add_rodata(a,bytes);
    x64_lea_rip(a,RAX,2,offset);
    xl_optional(a,ptr,RAX,8);
    x64_mov_ri32(a,RAX,bytes.len as u32);
    xl_optional(a,length,RAX,8);
}

fn xl_metadata(a: X64Asm&, m: const wdec::Module&, names: u8[>..]&, syms: ElfSym[>..]&) {
    xl_symbol(a,names,syms,"wtime_aot_abi_version");
    xl_status(a,1);
    xl_symbol(a,names,syms,"wtime_aot_import_count");
    xl_status(a,m.imported_funcs);
    xl_symbol(a,names,syms,"wtime_aot_import_name");
    for imp,i in m.imports {
        let next = x64_new_label(a);
        x64_cmp_ri(a,false,RDI,i as i32);
        x64_jcc(a,CC_NE,next);
        xl_string(a,RSI,RDX,wdec::mod_slice(m,imp.module_span));
        xl_string(a,RCX,R8,wdec::mod_slice(m,imp.name_span));
        xl_status(a,0);
        x64_bind(a,next);
    }
    xl_status(a,1);
    xl_symbol(a,names,syms,"wtime_aot_trap_message");
    let fail = x64_new_label(a);
    x64_movzx_r8(a,RDI,RDI);
    x64_sub_ri(a,false,RDI,1);
    x64_cmp_ri(a,false,RDI,LIBRARY_TRAPS.len as i32);
    x64_jcc(a,CC_AE,fail);
    // Align table to 4 bytes; each entry is (u32 offset_from_table, u32 byte_len).
    while (a.rodata.len & 3) != 0 { a.rodata.push(0); }
    let table_off = a.rodata.len;
    let header_bytes = LIBRARY_TRAPS.len * 8;
    for _ in 0..header_bytes { a.rodata.push(0); }
    for msg,i in LIBRARY_TRAPS {
        let rel = (a.rodata.len - table_off) as u32;
        let len = msg.len as u32;
        a.rodata.append(msg);
        let at = table_off + i * 8;
        for k in 4 {
            a.rodata[at + k] = (rel >> (k * 8)) as! u8;
            a.rodata[at + 4 + k] = (len >> (k * 8)) as! u8;
        }
    }
    x64_lea_rip(a,RCX,2,table_off);
    x64_shift_imm(a,false,4,RDI,3);
    x64_load_idx32(a,RAX,RCX,RDI);
    x64_add_rr(a,true,RAX,RCX);
    xl_optional(a,RSI,RAX,8);
    x64_load_idx32_d(a,RAX,RCX,RDI,4);
    xl_optional(a,RDX,RAX,8);
    xl_status(a,0);
    x64_bind(a,fail);
    xl_status(a,1);
}

// Compare RSI[0..RDX], restoring every argument before the next candidate.
fn xl_match(a: X64Asm&, name: const u8[:], miss: i64, checked: bool = false) {
    if !checked {
        x64_cmp_ri(a,true,RDX,name.len as i32);
        x64_jcc(a,CC_NE,miss);
        if name.len == 0 { return; }
        xl_zero(a,RSI,miss);
    }
    // Compare short names in place, keeping all argument registers live.
    // The first and last loads can overlap but never cross the name.
    if name.len <= 24 {
        if name.len >= 4 {
            var pos: i64 = 0;
            while pos < name.len {
                let at = min(pos,name.len-4);
                let word,_ = binary::read_u32le(name,at);
                x64_alu_mi(a,false,7,RSI,at as i32,word as! i32);
                pos += 4;
                if pos < name.len { x64_jcc(a,CC_NE,miss); }
            }
        } else {
            if name.len >= 2 {
                let first,_ = binary::read_u16le(name,0);
                x64_load_disp16_zx(a,RAX,RSI,0);
                x64_cmp_ri(a,false,RAX,first as i32);
                if name.len == 3 { x64_jcc(a,CC_NE,miss); }
            }
            if name.len != 2 {
                x64_load_disp8_zx(a,RAX,RSI,(name.len-1) as i32);
                x64_cmp_ri(a,false,RAX,name[name.len-1] as i32);
            }
        }
        x64_jcc(a,CC_NE,miss);
        return;
    }
    x64_push(a,RDI); x64_push(a,RSI); x64_push(a,RCX);
    let offset = x64_add_rodata(a,name);
    x64_lea_rip(a,RDI,2,offset);
    x64_mov_rr(a,true,RCX,RDX);
    a.code.append([0xf3,0xa6]); // repe cmpsb
    x64_pop(a,RCX); x64_pop(a,RSI); x64_pop(a,RDI);
    x64_jcc(a,CC_NE,miss);
}

fn xl_handle(a: X64Asm&, active: bool, fail: i64) {
    xl_zero(a,RDI,fail);
    if active {
        x64_mov_rr(a,true,R10,RDI);
        x64_mov_rm(a,true,RDI,R10,0);
        xl_zero(a,RDI,fail);
    }
    x64_mov_rm(a,true,RAX,RDI,XL_STATE);
    x64_cmp_ri(a,true,RAX,if active { 2 } else { 0 });
    x64_jcc(a,CC_NE,fail);
}

fn xl_global_tag(k: wtype::ValKind) -> u32 {
    if k == wtype::ValKind.I32 { return 0; }
    if k == wtype::ValKind.I64 { return 1; }
    if k == wtype::ValKind.F32 { return 2; }
    if k == wtype::ValKind.F64 { return 3; }
    return 4;
}

fn xl_global_value(a: X64Asm&, tag: u32, off: i32, set: bool) {
    let narrow = tag == 0 || tag == 2;
    if set {
        if narrow { x64_mov_rr(a,false,RCX,RCX); }
        x64_mov_mr(a,true,RDI,off,RCX);
    } else {
        x64_mov_rm(a,!narrow,RAX,RDI,off);
        xl_optional(a,RCX,RAX,8);
        x64_mov_ri32(a,RAX,tag);
        xl_optional(a,R8,RAX,1);
    }
    xl_status(a,0);
}

fn xl_global(a: X64Asm&, m: const wdec::Module&, active: bool, set: bool,
    order: const u32[:], shared: i64) {
    let fail = x64_new_label(a);
    xl_handle(a,active,fail);
    for i in order {
        let ex = m.exports[i];
        let ty = m.globals[ex.index].ty;
        if !set || ty.mutable {
            let miss = x64_new_label(a);
            xl_match(a,wdec::mod_slice(m,ex.name),miss);
            xl_global_value(a,xl_global_tag(ty.value.kind),128+8*(ex.index as i32),set);
            x64_bind(a,miss);
        }
        // Keep the first export direct even when the tail uses a tree.
        if shared >= 0 {
            x64_mov_ri32(a,R9,if set { 1 } else { 0 });
            x64_jmp(a,shared);
            break;
        }
    }
    x64_bind(a,fail);
    xl_status(a,1);
}

// All three entry points have checked their handles. R9 selects get or set,
// RCX retains the output pointer or new value. Each hit puts the slot in RDI.
fn xl_shared_globals(a: X64Asm&, m: const wdec::Module&, order: u32[>..]&) {
    let fail = x64_new_label(a);
    var targets: i64[>..] = [];
    // Five ABI tags for immutable globals followed by the mutable variants.
    for _ in 10 { targets.push(x64_new_label(a)); }
    xl_sort_tail(m,order);
    xl_named_exports(a,m,targets,order,fail,-1,0,false);
    x64_jmp(a,fail);
    for label,i in targets {
        x64_bind(a,label);
        x64_test_rr(a,false,R9,R9);
        if i >= 5 {
            x64_jcc(a,CC_E,targets[i-5]);
            xl_global_value(a,(i-5) as u32,0,true);
        } else {
            x64_jcc(a,CC_NE,fail);
            xl_global_value(a,i as u32,0,false);
        }
    }
    x64_bind(a,fail);
    xl_status(a,1);
}

fn xl_memory(a: X64Asm&, active: bool) {
    let out = x64_new_label(a);
    x64_mov_ri32(a,RCX,0);
    x64_mov_ri32(a,R8,0);
    xl_handle(a,active,out);
    x64_mov_rm(a,true,RCX,RDI,XL_MEMORY);
    x64_mov_rm(a,true,R8,RDI,XL_LENGTH);
    x64_bind(a,out);
    xl_optional(a,RSI,RCX,8);
    xl_optional(a,RDX,R8,8);
    x64_ret(a);
}

fn xl_grow(a: X64Asm&, m: const wdec::Module&, guards: bool) {
    let fail = x64_new_label(a);
    if m.memories.len > 0 {
        xl_handle(a,false,fail);
        x64_mov_rm(a,true,R8,RDI,0);
        x64_mov_rm(a,true,RAX,RDI,8);
        x64_add_rr(a,true,RSI,R8);
        x64_jcc(a,CC_B,fail);
        x64_cmp_rr(a,true,RSI,RAX);
        x64_jcc(a,CC_A,fail);
        x64_mov_rr(a,true,R9,RSI);
        x64_shift_imm(a,true,4,RSI,m.memories[0].page_size_log2);
        if guards {
            x64_mov_rr(a,true,R10,RDI);
            x64_mov_rm(a,true,RDI,RDI,XL_MEMORY);
            x64_mprotect_rw(a,fail);
            x64_mov_rr(a,true,RDI,R10);
        }
        x64_mov_mr(a,true,RDI,0,R9);
        x64_mov_mr(a,true,RDI,XL_LENGTH,RSI);
        x64_mov_rr(a,true,RAX,R8);
        x64_ret(a);
    }
    x64_bind(a,fail);
    x64_mov_ri64(a,RAX,0xffffffffffffffff);
    x64_ret(a);
}

// If every body is present and only executes integer operations, no
// guest instruction can observe or modify the caller's floating-point
// environment. Keep the full protocol for callbacks and mixed modules.
fn xl_integer_only(m: const wdec::Module&) -> bool {
    if m.imported_funcs != 0 || m.bodies.len == 0 { return false; }
    var end: i64 = 0;
    for body in m.bodies {
        if body.insns_len == 0 || body.insns_start < end { return false; }
        end = body.insns_start + body.insns_len;
        if end > m.insns.len { return false; }
        for ip in body.insns_start..end {
            let op = m.insns[ip].opcode;
            if op <= 0x05 || (op >= 0x0b && op <= 0x10) || op == 0x1a || op == 0x1b ||
               (op >= 0x20 && op <= 0x24) || op == 0x28 || op == 0x29 ||
               (op >= 0x2c && op <= 0x37) || (op >= 0x3a && op <= 0x42) ||
               (op >= 0x45 && op <= 0x5a) || (op >= 0x67 && op <= 0x8a) ||
               op == 0xa7 || op == 0xac || op == 0xad || (op >= 0xc0 && op <= 0xc4) { continue; }
            return false;
        }
    }
    return true;
}

// Host frame (16-byte aligned): saved and guest MXCSR, result and trap
// pointers, previous host frame, entry kind (0 new, 1 call, 2 active).
fn xl_enter(a: X64Asm&, result: u8, trap: u8, kind: u32) {
    // A Store may move to another thread. Check the caller before each
    // top-level guest stack switch, after resolving the requested export.
    // RDSSPQ leaves its operand unchanged when shadow stacks are inactive.
    if kind != 2 {
        let ready = x64_new_label(a);
        x64_xor_rr(a,false,RAX,RAX);
        a.code.append([0xf3,0x48,0x0f,0x1e,0xc8]);
        xl_zero(a,RAX,ready);
        x64_mov_ri32(a,RAX,22);
        xl_optional(a,trap,RAX,1);
        xl_status(a,if kind == 0 { 0 } else { 1 });
        x64_bind(a,ready);
    }
    x64_push(a,RBP); x64_push(a,RBX);
    x64_push(a,R12); x64_push(a,R13); x64_push(a,R14); x64_push(a,R15);
    x64_sub_ri(a,true,RSP,if a.native_gc { 56 } else { 40 });
    if !a.integer_library {
        a.code.append([0x0f,0xae,0x1c,0x24]); // stmxcsr [rsp]
        // Wasm can't observe the exception flags, so the guest keeps the
        // host's. Changing them would stall the processor on every call.
        let same = x64_new_label(a);
        x64_mov_rm(a,false,RAX,RSP,0);
        x64_alu_ri(a,false,4,RAX,0x3f); // and
        x64_alu_ri(a,false,1,RAX,0x1f80); // or
        x64_mov_mr(a,false,RSP,4,RAX);
        x64_alu_rm(a,false,0x3b,RAX,RSP,0);
        x64_jcc(a,CC_E,same);
        a.code.append([0x0f,0xae,0x54,0x24,4]); // ldmxcsr [rsp+4]
        x64_bind(a,same);
    }
    x64_mov_mr(a,true,RSP,8,result);
    x64_mov_mr(a,true,RSP,16,trap);
    x64_mov_ri32(a,RAX,kind);
    x64_mov_mr(a,true,RSP,32,RAX);
}

fn xl_leave(a: X64Asm&) {
    if !a.integer_library {
        // The guest or a callback may have raised flags the host had clear.
        let same = x64_new_label(a);
        a.code.append([0x0f,0xae,0x5c,0x24,4]); // stmxcsr [rsp+4]
        x64_mov_rm(a,false,RCX,RSP,4);
        x64_alu_rm(a,false,0x3b,RCX,RSP,0);
        x64_jcc(a,CC_E,same);
        a.code.append([0x0f,0xae,0x14,0x24]); // ldmxcsr [rsp]
        x64_bind(a,same);
    }
    x64_add_ri(a,true,RSP,if a.native_gc { 56 } else { 40 });
    x64_pop(a,R15); x64_pop(a,R14); x64_pop(a,R13); x64_pop(a,R12);
    x64_pop(a,RBX); x64_pop(a,RBP);
    x64_ret(a);
}

fn xl_switch(a: X64Asm&, active: bool) {
    if a.native_gc {
        // A trap abandons all intervening frames, including inside a
        // nested active call. Resume the suspended caller's root chain.
        x64_mov_rm(a,true,RAX,R15,a.gc_state+16);
        x64_mov_mr(a,true,RSP,40,RAX);
    }
    x64_mov_rm(a,true,RAX,R15,XL_HOST_SP);
    x64_mov_mr(a,true,RSP,24,RAX);
    x64_mov_mr(a,true,R15,XL_HOST_SP,RSP);
    x64_mov_ri32(a,RAX,1);
    x64_mov_mr(a,true,R15,XL_STATE,RAX);
    x64_lea_disp(a,R14,R15,128);
    x64_mov_rm(a,true,R12,R15,XL_MEMORY);
    x64_mov_rm(a,true,R13,R15,XL_LENGTH);
    if active { x64_mov_rm(a,true,RSP,R10,24); }
    else { x64_lea_disp(a,RSP,R15,xl_stack_top()); }
}

// Guest returns and traps use the same path to resume a suspended callback.
fn xl_resume(a: X64Asm&) {
    let normal = x64_new_label(a);
    x64_mov_rm(a,true,RSI,R15,XL_WORKER_LEN);
    xl_zero(a,RSI,normal);
    x64_mov_rr(a,true,R8,RAX);
    if !a.scrub_library {
        // Return the worker arena to its parent instance's pool for reuse.
        x64_mov_rm(a,true,R9,R15,XL_WORKER_LOCK);
        let spin = x64_new_label(a);
        let locked = x64_new_label(a);
        x64_bind(a,spin);
        x64_xor_rr(a,false,RAX,RAX);
        x64_mov_ri32(a,RCX,1);
        a.code.push(0xf0);
        x64_rex(a,false,RCX,0,R9);
        a.code.append([0x0f,0xb1]);
        x64_modrm_disp(a,RCX,R9,XL_WORKER_LOCK);
        x64_jcc(a,CC_E,locked);
        a.code.append([0xf3,0x90]); // pause
        x64_jmp(a,spin);
        x64_bind(a,locked);
        x64_mov_rm(a,true,RCX,R9,XL_WORKER_POOL);
        x64_mov_mr(a,true,R15,XL_WORKER_POOL,RCX);
        x64_mov_mr(a,true,R9,XL_WORKER_POOL,R15);
        x64_mov_mi32(a,false,R9,XL_WORKER_LOCK,0);
    } else {
        x64_mov_rr(a,true,RDI,R15);
        xl_unmap(a);
    }
    x64_mov_rr(a,true,RAX,R8);
    xl_leave(a);
    x64_bind(a,normal);
    if a.native_gc {
        x64_mov_rm(a,true,RDX,RSP,40);
        x64_mov_mr(a,true,R15,a.gc_state+16,RDX);
    }
    let save = x64_new_label(a);
    if !a.free_r13_r14 { x64_mov_mr(a,true,R15,XL_LENGTH,R13); }
    x64_mov_rm(a,true,RDX,RSP,24);
    x64_mov_mr(a,true,R15,XL_HOST_SP,RDX);
    x64_mov_ri32(a,RCX,0);
    xl_zero(a,RDX,save);
    x64_mov_rm(a,true,RDX,R15,XL_DEPTH);
    x64_sub_ri(a,true,RDX,1);
    x64_mov_mr(a,true,R15,XL_DEPTH,RDX);
    x64_mov_ri32(a,RCX,2);
    x64_bind(a,save);
    x64_mov_mr(a,true,R15,XL_STATE,RCX);
    xl_leave(a);
}

fn xl_callback(a: X64Asm&, m: const wdec::Module&, imp: wdec::ImportRec, index: u32, fail: i64, roles: const u8[:], shared: i64[:]) -> bool {
    let ft = m.subtypes[imp.type_idx];
    if callback_mismatch(m,imp,a.typed_callbacks).len != 0 { return false; }
    let dispatch = wdec::mod_slice(m,imp.module_span) == "squid:par" && wdec::mod_slice(m,imp.name_span) == "dispatch";
    // Each import keeps a distinct entry and passes its ordinal in R10.
    // Dispatch has an extra view check, so it cannot share an ordinary stub.
    let share = shared.len > 0 && !dispatch;
    if share {
        x64_mov_ri32(a,R10,index);
        let target = shared[imp.type_idx];
        if target >= 0 { x64_jmp(a,target); return true; }
        let entry = x64_new_label(a);
        shared[imp.type_idx] = entry;
        x64_bind(a,entry);
    }
    // Direct scalar exports have no callback channel. Preserve their
    // unknown-import stub, including for private linker operation names.
    let protocol = x64_new_label(a);
    x64_mov_rm(a,true,RAX,R15,XL_HOST_SP);
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_NE,protocol);
    host_return(a,ft.len1 as i32,ft.len2 > 0);
    x64_bind(a,protocol);
    if dispatch {
        xl_check_rw(a,roles,R15,fail);
    }
    x64_mov_rm(a,true,RAX,R15,XL_CALLBACK);
    xl_zero(a,RAX,fail);
    var extra: i32 = 0;
    if a.typed_callbacks {
        extra = ((ft.len1 as i32 + 1) & -2) * 8;
    } else {
        x64_mov_ri32(a,RCX,0);
        x64_mov_ri32(a,R8,0);
        if ft.len1 > 0 {
            let k = m.val_types[ft.start1+ft.len1-1].kind;
            x64_mov_rm(a,!library_narrow(k),if ft.len1 == 1 && k == wtype::ValKind.Ref { RCX } else { R8 },RSP,8);
            if ft.len1 == 2 {
                x64_mov_rm(a,true,RCX,RSP,16);
            }
        }
    }
    // Allocate ActiveCall and its result on the host stack. The suspended
    // guest SP is the upper bound of a reentrant allocator's stack.
    if !a.free_r13_r14 { x64_mov_mr(a,true,R15,XL_LENGTH,R13); }
    x64_mov_ri32(a,RDX,2);
    x64_mov_mr(a,true,R15,XL_STATE,RDX);
    x64_mov_rr(a,true,R11,RSP);
    x64_mov_rm(a,true,RSP,R15,XL_HOST_SP);
    a.code.append([0x0f,0xae,0x14,0x24]);
    x64_sub_ri(a,true,RSP,32+extra);
    if a.typed_callbacks {
        // The last guest argument is nearest the return address. Copy into
        // declaration order, clearing the unused high bits of narrow slots.
        for i in ft.len1 {
            let k = m.val_types[ft.start1+i].kind;
            x64_mov_rm(a,!library_narrow(k),RDX,R11,8*((ft.len1-i) as i32));
            x64_mov_mr(a,true,RSP,32+8*(i as i32),RDX);
        }
        x64_lea_disp(a,RCX,RSP,32);
        x64_mov_ri32(a,R8,ft.len1 as u32);
    }
    x64_mov_mr(a,true,RSP,0,R15);
    x64_mov_mr(a,true,RSP,8,R12); // ActiveCall.mem
    x64_mov_mr(a,true,RSP,24,R11);
    x64_mov_ri32(a,RDX,0);
    x64_mov_mr(a,true,RSP,16,RDX);
    x64_mov_rm(a,true,RDI,R15,XL_USER);
    x64_mov_rr(a,true,RSI,RSP);
    if share { x64_mov_rr(a,false,RDX,R10); }
    else { x64_mov_ri32(a,RDX,index); }
    x64_lea_disp(a,R9,RSP,16);
    a.code.append([0xff,0xd0]); // call rax
    a.code.append([0x0f,0xae]); // restore guest MXCSR
    x64_modrm_disp(a,2,RSP,36+extra);
    if !a.free_r13_r14 { x64_mov_rm(a,true,R13,R15,XL_LENGTH); }
    x64_mov_rm(a,true,RCX,RSP,16);
    x64_mov_rm(a,true,RSP,RSP,24);
    x64_mov_ri32(a,RDX,1);
    x64_mov_mr(a,true,R15,XL_STATE,RDX);
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_NE,fail);
    if ft.len2 > 0 {
        let k = m.val_types[ft.start2].kind;
        x64_mov_rr(a,!library_narrow(k),RAX,RCX);
    }
    host_return(a,ft.len1 as i32,ft.len2 > 0);
    return true;
}

// These are private anonymous mappings. Discarding the resident pages
// avoids allocating the entire guest reservation on teardown. Keep R8
// (context or worker result) and the original munmap arguments intact.
fn xl_unmap(a: X64Asm&, live_length: i32 = -1, stack_gap: bool = false) {
    if a.scrub_library {
        let done = x64_new_label(a);
        a.code.append([0x0f,0xae,0xe8]); // lfence
        x64_mov_ri32(a,RAX,28); // madvise
        x64_mov_ri32(a,RDX,4); // MADV_DONTNEED
        x64_syscall(a);
        xl_zero(a,RAX,done);
        // If discard is unavailable, scrub committed bytes in place.
        if stack_gap {
            // The context and the guest stack are separated by a guard.
            // If discard failed, only scrub the two committed ranges.
            x64_mov_ri32(a,RCX,XL_CONTEXT as u32);
            x64_mov_rr(a,true,RDX,RDI);
            x64_xor_rr(a,false,RAX,RAX);
            a.code.append([0xf3,0xaa]); // rep stosb
            x64_lea_disp(a,RDI,RDX,XL_STACK_BASE);
            x64_mov_ri32(a,RCX,xl_stack_size() as u32);
        } else if live_length >= 0 { x64_mov_rm(a,true,RCX,R8,live_length); }
        else { x64_mov_rr(a,true,RCX,RSI); }
        if !stack_gap { x64_mov_rr(a,true,RDX,RDI); }
        x64_xor_rr(a,false,RAX,RAX);
        a.code.append([0xf3,0xaa]); // rep stosb
        x64_mov_rr(a,true,RDI,RDX);
        x64_bind(a,done);
        a.code.append([0x0f,0xae,0xe8]); // lfence
    }
    x64_mov_ri32(a,RAX,11); // munmap
    x64_syscall(a);
}

fn xl_drop(a: X64Asm&, m: const wdec::Module&, guards: bool, release: i64, pgo: const Pgo&, roles: const u8[:]) {
    let done = x64_new_label(a);
    xl_handle(a,false,done);
    if pgo.path.len != 0 {
        x64_push(a,R15);
        x64_mov_rr(a,true,R15,RDI);
        x64_profile_finish(a,pgo,true);
        x64_pop(a,R15);
    }
    // Failed constructors also release their mapping, without publishing it.
    x64_bind(a,release);
    x64_mov_rr(a,true,R8,RDI);
    if !a.scrub_library {
        let drain = x64_new_label(a);
        let drained = x64_new_label(a);
        x64_bind(a,drain);
        x64_mov_rm(a,true,RDI,R8,XL_WORKER_POOL);
        xl_zero(a,RDI,drained);
        x64_mov_rm(a,true,RAX,RDI,XL_WORKER_POOL);
        x64_mov_mr(a,true,R8,XL_WORKER_POOL,RAX);
        x64_mov_rm(a,true,RSI,RDI,XL_WORKER_LEN);
        xl_unmap(a);
        x64_jmp(a,drain);
        x64_bind(a,drained);
    }
    if a.native_gc {
        let empty = x64_new_label(a);
        x64_mov_rm(a,true,RDI,R8,a.gc_state);
        xl_zero(a,RDI,empty);
        x64_mov_ri64(a,RSI,a.gc_reserve_bytes);
        xl_unmap(a);
        x64_bind(a,empty);
    }
    if a.exceptions {
        let empty = x64_new_label(a);
        x64_mov_rm(a,true,RDI,R8,a.exception_offset);
        xl_zero(a,RDI,empty);
        x64_mov_ri32(a,RSI,NATIVE_EXN_HEADER+(a.exception_bytes as u32));
        xl_unmap(a);
        x64_bind(a,empty);
    }
    for i in 1..roles.len {
        if roles[i] != 0 { continue; }
        let off = xl_view_offset(i as u32);
        let empty = x64_new_label(a);
        x64_mov_rm(a,true,RDI,R8,off);
        xl_zero(a,RDI,empty);
        x64_mov_rm(a,true,RSI,R8,off+16);
        xl_unmap(a,off+8);
        x64_bind(a,empty);
    }
    if pgo.path.len != 0 {
        let empty = x64_new_label(a);
        x64_mov_rm(a,true,RDI,R8,a.profile_base);
        xl_zero(a,RDI,empty);
        x64_mov_ri32(a,RSI,pgo.image.len as u32);
        xl_unmap(a);
        x64_bind(a,empty);
    }
    let next = x64_new_label(a);
    x64_mov_rm(a,true,RDI,R8,XL_MEMORY);
    xl_zero(a,RDI,next);
    if guards { x64_sub_ri(a,true,RDI,65536); }
    x64_mov_rm(a,true,RSI,R8,XL_RESERVED);
    xl_unmap(a,XL_LENGTH);
    x64_bind(a,next);
    if m.tables.len > 0 {
        let skip = x64_new_label(a);
        x64_mov_rm(a,true,RDI,R8,TABLE_BASE);
        xl_zero(a,RDI,skip);
        let size = table_offset(m,m.tables.len);
        x64_mov_ri64(a,RSI,if size == 0 { 1 } else { size });
        xl_unmap(a);
        x64_bind(a,skip);
    }
    x64_mov_rr(a,true,RDI,R8);
    x64_mov_ri32(a,RSI,xl_stack_top() as u32);
    xl_unmap(a,-1,true);
    x64_bind(a,done);
    x64_ret(a);
}

// Include names and order as well as types. Length prefixes preserve NULs
// and delimiters in Wasm names. Validate before executing a start function.
fn xl_manifest(a: X64Asm&, m: const wdec::Module&, names: u8[>..]&, syms: ElfSym[>..]&) -> i64, i64 {
    var bytes: u8[>..] = [];
    for imp in m.imports {
        let module_name = wdec::mod_slice(m,imp.module_span);
        let name = wdec::mod_slice(m,imp.name_span);
        format(bytes,module_name.len,":",module_name,name.len,":",name);
        let ft = m.subtypes[imp.type_idx];
        for i in ft.len1 { bytes.push(callback_code(m.val_types[ft.start1+i].kind)); }
        bytes.push('>');
        if ft.len2 == 1 { bytes.push(callback_code(m.val_types[ft.start2].kind)); }
        bytes.push(';');
    }
    let off = x64_add_rodata(a,bytes);
    xl_symbol(a,names,syms,"wtime_aot_import_manifest_v1");
    x64_lea_rip(a,RAX,2,off);
    xl_optional(a,RDI,RAX,8);
    x64_mov_ri32(a,RAX,bytes.len as u32);
    x64_ret(a);
    return off,bytes.len;
}

fn xl_new(a: X64Asm&, init: i64, manifest: i64, length: i64) {
    let failed = x64_new_label(a);
    xl_enter(a,RDI,RCX,0);
    x64_mov_rr(a,true,R12,RDI);
    x64_mov_rr(a,true,R13,RSI);
    x64_mov_rr(a,true,R14,RDX);
    let unsupported = x64_new_label(a);
    let mismatch = x64_new_label(a);
    if a.typed_callbacks {
        x64_cmp_ri(a,true,R9,length as i32);
        x64_jcc(a,CC_NE,mismatch);
        if length != 0 {
            xl_zero(a,R13,mismatch);
            xl_zero(a,R8,mismatch);
            x64_mov_rr(a,true,RDI,R8);
            x64_lea_rip(a,RSI,2,manifest);
            x64_mov_rr(a,true,RCX,R9);
            a.code.append([0xf3,0xa6]); // repe cmpsb
            x64_jcc(a,CC_NE,mismatch);
        }
    }
    x64_require_isa(a,unsupported);
    x64_mov_ri32(a,RAX,9);
    x64_mov_ri32(a,RDI,0);
    x64_mov_ri32(a,RSI,xl_stack_top() as u32);
    x64_mov_ri32(a,RDX,0); // PROT_NONE until the two commitments succeed
    x64_mov_ri32(a,R10,0x22);
    x64_mov_ri64(a,R8,0xffffffffffffffff);
    x64_mov_ri32(a,R9,0);
    x64_syscall(a);
    x64_cmp_ri(a,true,RAX,-4095);
    x64_jcc(a,CC_AE,failed);
    x64_mov_rr(a,true,R15,RAX);
    let uncommitted = x64_new_label(a);
    x64_mov_rr(a,true,RDI,R15);
    x64_mov_ri32(a,RSI,XL_CONTEXT as u32);
    x64_mprotect_rw(a,uncommitted);
    x64_lea_disp(a,RDI,R15,XL_STACK_BASE);
    x64_mov_ri32(a,RSI,xl_stack_size() as u32);
    x64_mprotect_rw(a,uncommitted); // guest stack
    x64_mov_mr(a,true,R15,XL_USER,R12);
    x64_mov_mr(a,true,R15,XL_CALLBACK,R13);
    x64_mov_mr(a,true,R15,XL_LIMIT,R14);
    x64_lea_disp(a,RAX,R15,XL_STACK_BASE + (if a.free_r13_r14 || a.implicit_guards { 131072 } else { 0 }));
    x64_mov_mr(a,true,R15,XL_FLOOR,RAX);
    x64_map_counts(a);
    xl_switch(a,false);
    x64_call(a,init);
    x64_mov_rm(a,true,RSP,R15,XL_HOST_SP);
    x64_mov_rr(a,true,RAX,R15);
    xl_resume(a);
    let report = x64_new_label(a);
    // No guest data exists yet. Do not enter the normal scrub path
    // when the guest stack may still be inaccessible.
    x64_bind(a,uncommitted);
    x64_mov_rr(a,true,RDI,R15);
    x64_mov_ri32(a,RSI,xl_stack_top() as u32);
    x64_mov_ri32(a,RAX,11); // munmap
    x64_syscall(a);
    x64_bind(a,failed);
    x64_mov_ri32(a,RAX,12);
    x64_jmp(a,report);
    x64_bind(a,mismatch);
    if a.typed_callbacks {
        x64_mov_ri32(a,RAX,19);
        x64_jmp(a,report);
    }
    x64_bind(a,unsupported);
    x64_mov_ri32(a,RAX,22);
    x64_bind(a,report);
    x64_mov_rm(a,true,RDX,RSP,16);
    xl_optional(a,RDX,RAX,1);
    x64_mov_ri32(a,RAX,0);
    xl_leave(a);
}

fn xl_trap(a: X64Asm&, landing: i64, code: u32) -> i64 {
    let label = x64_new_label(a);
    x64_bind(a,label);
    x64_mov_ri32(a,RAX,code);
    x64_jmp(a,landing);
    return label;
}

fn xl_failure(a: X64Asm&, landing: i64, release: i64, exit: i64) {
    x64_bind(a,landing);
    x64_mov_rm(a,true,RDX,R15,XL_HOST_SP);
    x64_mov_ri32(a,RDI,1);
    xl_zero(a,RDX,exit); // legacy direct wrapper, no trap channel
    x64_mov_rr(a,true,RSP,RDX);
    x64_mov_rm(a,true,RDX,RSP,16);
    xl_optional(a,RDX,RAX,1);
    let constructing = x64_new_label(a);
    x64_mov_rm(a,true,RDX,RSP,32);
    xl_zero(a,RDX,constructing);
    let resume = x64_new_label(a);
    x64_cmp_ri(a,false,RAX,19);
    x64_mov_ri32(a,RAX,1);
    x64_jcc(a,CC_NE,resume);
    x64_mov_ri32(a,RAX,2);
    x64_bind(a,resume);
    // A failed access may still have the host view in R12/R13.
    x64_mov_rm(a,true,R13,R15,XL_LENGTH);
    xl_resume(a);
    x64_bind(a,constructing);
    x64_mov_rr(a,true,RDI,R15);
    x64_call(a,release);
    x64_mov_ri32(a,RAX,0);
    xl_leave(a);
}

fn xl_success(a: X64Asm&, width: u8) {
    x64_mov_rm(a,true,RSP,R15,XL_HOST_SP);
    x64_mov_rm(a,true,RDX,RSP,8);
    xl_optional(a,RDX,RAX,width);
    x64_xor_rr(a,false,RAX,RAX);
    xl_resume(a);
}

fn xl_error(a: X64Asm&, ptr: u8, code: u32) {
    x64_mov_ri32(a,RAX,code);
    xl_optional(a,ptr,RAX,1);
    xl_status(a,if code == 19 { 2 } else { 1 });
}

fn xl_sort_tail(m: const wdec::Module&, order: u32[>..]&) {
    let _ = swap_remove(order,0);
    sort(order) { x,y =>
        let l = wdec::mod_slice(m,m.exports[x].name);
        let r = wdec::mod_slice(m,m.exports[y].name);
        l.len < r.len || (l.len == r.len && compare(l,r) < 0)
    };
}

// Order by length, then bytes. Within a single length the first differing
// byte is monotone. Each branch narrows the candidates, never proving a hit.
recursive fn xl_named_exports(a: X64Asm&, m: const wdec::Module&, targets: const i64[:],
    order: const u32[:], missing: i64, done: i64, depth: i64, checked: bool) {
    fn name(i: i64) -> const u8[:] {
        return wdec::mod_slice(m,m.exports[order[i]].name);
    }
    // Cap code generation depth for very skewed names. Short tails retain
    // the exact byte comparisons, including embedded zeros.
    if order.len > 7 && depth < 24 {
        let first = name(0);
        let last = name(order.len-1);
        let high = x64_new_label(a);
        var mid = order.len/2;
        let same = first.len == last.len;
        if same {
            if !checked {
                x64_cmp_ri(a,true,RDX,first.len as i32);
                x64_jcc(a,CC_NE,missing);
                xl_zero(a,RSI,missing);
            }
            // Export names are unique after validation.
            var col: i64 = 0;
            while first[col] == last[col] { col += 1; }
            let cutoff = max(first[col]+1,name(mid)[col]);
            while name(mid-1)[col] >= cutoff { mid -= 1; }
            while name(mid)[col] < cutoff { mid += 1; }
            x64_load_disp8_zx(a,RAX,RSI,col as i32);
            x64_cmp_ri(a,false,RAX,cutoff as i32);
        } else {
            let cutoff = max(first.len+1,name(mid).len);
            while name(mid-1).len >= cutoff { mid -= 1; }
            while name(mid).len < cutoff { mid += 1; }
            x64_cmp_ri(a,true,RDX,cutoff as i32);
        }
        x64_jcc(a,CC_AE,high);
        xl_named_exports(a,m,targets,order[..mid],missing,done,depth+1,same);
        x64_jmp(a,missing);
        x64_bind(a,high);
        xl_named_exports(a,m,targets,order[mid..],missing,done,depth+1,same);
        return;
    }
    for i in order {
        let ex = m.exports[i];
        let miss = x64_new_label(a);
        let global = ex.kind == wtype::ExternalKind.Global;
        xl_match(a,wdec::mod_slice(m,ex.name),miss,checked);
        if global {
            let ty = m.globals[ex.index].ty;
            var slot = xl_global_tag(ty.value.kind);
            if ty.mutable { slot += 5; }
            x64_lea_disp(a,RDI,RDI,128+8*(ex.index as i32));
            x64_jmp(a,targets[slot]);
            x64_bind(a,miss);
            continue;
        }
        let idx,_ = wdec::mod_func_type_idx(m,ex.index);
        let ty = m.subtypes[idx];
        xl_enter(a,R8,R9,1);
        x64_mov_rr(a,true,R15,RDI);
        xl_switch(a,false);
        if ty.len1 == 1 {
            if library_narrow(m.val_types[ty.start1].kind) { x64_mov_rr(a,false,RCX,RCX); }
            x64_push(a,RCX);
        }
        x64_call(a,targets[ex.index]);
        store_check_exception(a,a.uncaught);
        if ty.len2 == 1 {
            x64_pop(a,RAX);
            if library_narrow(m.val_types[ty.start2].kind) { x64_mov_rr(a,false,RAX,RAX); }
        } else { x64_mov_ri32(a,RAX,0); }
        x64_jmp(a,done);
        x64_bind(a,miss);
    }
}

fn xl_call(a: X64Asm&, m: const wdec::Module&, funcs: const i64[:]) {
    let missing = x64_new_label(a);
    let busy = x64_new_label(a);
    let done = x64_new_label(a);
    xl_zero(a,RDI,missing);
    x64_cmp_mi8(a,true,RDI,XL_STATE,0);
    x64_jcc(a,CC_NE,busy);
    var order: u32[>..] = [];
    for ex,i in m.exports {
        if ex.kind != wtype::ExternalKind.Func { continue; }
        let idx,_ = wdec::mod_func_type_idx(m,ex.index);
        let ty = m.subtypes[idx];
        if ty.len1 > 1 || ty.len2 > 1 ||
            (ty.len1 == 1 && m.val_types[ty.start1].kind == wtype::ValKind.V128) ||
            (ty.len2 == 1 && m.val_types[ty.start2].kind == wtype::ValKind.V128) { continue; }
        order.push(i as u32);
    }
    if order.len > 7 {
        // Keep the first callable export on the original direct path.
        xl_named_exports(a,m,funcs,order[..1],missing,done,0,false);
        xl_sort_tail(m,order);
    }
    xl_named_exports(a,m,funcs,order,missing,done,0,false);
    x64_bind(a,missing);
    xl_status(a,3);
    x64_bind(a,busy);
    xl_error(a,R9,19);
    x64_bind(a,done);
    xl_success(a,8);
}

fn xl_fixed(a: X64Asm&, m: const wdec::Module&, funcs: const i64[:], name: const u8[:], active: bool) {
    let arg = name != "wtime:finish_invocation";
    let target = library_fixed_target(m,funcs,name,arg);
    if target < 0 { xl_status(a,3); return; }
    let fail = x64_new_label(a);
    let deep = x64_new_label(a);
    let reserve = name == "goose.reserve";
    var result = RSI;
    var trap = RDX;
    var width: u8 = 4;
    if reserve {
        result = RCX;
        trap = R8;
        width = 8;
    } else if arg {
        result = RDX;
        trap = RCX;
    }
    xl_handle(a,active,fail);
    if active {
        x64_mov_rm(a,true,RAX,RDI,XL_DEPTH);
        x64_cmp_ri(a,true,RAX,16);
        x64_jcc(a,CC_AE,deep);
        x64_add_ri(a,true,RAX,1);
        x64_mov_mr(a,true,RDI,XL_DEPTH,RAX);
    }
    xl_enter(a,result,trap,if active { 2 } else { 1 });
    x64_mov_rr(a,true,R15,RDI);
    xl_switch(a,active);
    if reserve { x64_push(a,RSI); x64_push(a,RDX); }
    else if arg { x64_mov_rr(a,false,RSI,RSI); x64_push(a,RSI); }
    x64_call(a,target);
    store_check_exception(a,a.uncaught);
    x64_pop(a,RAX);
    xl_success(a,width);
    x64_bind(a,fail);
    xl_error(a,trap,19);
    x64_bind(a,deep);
    xl_error(a,trap,8);
}

fn xl_library(a: X64Asm&, m: const wdec::Module&, funcs: const i64[:], guards: bool,
    init: i64, landing: i64, exit: i64, roles: const u8[:], names: u8[>..]&, syms: ElfSym[>..]&, pgo: const Pgo&, context_bytes: u32) {
    a.integer_library = xl_integer_only(m);
    let release = x64_new_label(a);
    xl_failure(a,landing,release,exit);
    xl_metadata(a,m,names,syms);
    var manifest: i64 = 0;
    var length: i64 = 0;
    if a.typed_callbacks {
        manifest,length = xl_manifest(a,m,names,syms);
        xl_symbol(a,names,syms,"wtime_aot_active_reserve_v1");
        xl_fixed(a,m,funcs,"goose.reserve",true);
    }
    // Keep per-symbol offsets exact: only relax single-symbol spans below.
    a.relax_branches = true;
    var sc = a.code.len; var sf = a.fixups.len; var sl = a.labels.len;
    if a.typed_callbacks { xl_symbol(a,names,syms,"wtime_aot_new_typed_v1"); }
    else { xl_symbol(a,names,syms,"wtime_aot_new"); }
    xl_new(a,init,manifest,length);
    x64_relax_branches(a,sc,sf,sl);
    sc = a.code.len; sf = a.fixups.len;
    xl_symbol(a,names,syms,"wtime_aot_drop");
    xl_drop(a,m,guards,release,pgo,roles);
    // The failed constructor calls a label allocated before this span.
    // Move it with the drop body when its initial checks shrink.
    x64_relax_branches(a,sc,sf,release);
    sc = a.code.len; sf = a.fixups.len; sl = a.labels.len;
    xl_symbol(a,names,syms,"wtime_aot_call_export");
    xl_call(a,m,funcs);
    x64_relax_branches(a,sc,sf,sl);
    a.relax_branches = false;
    xl_symbol(a,names,syms,"wtime_aot_call_allocate");
    xl_fixed(a,m,funcs,"wtime:allocate",false);
    xl_symbol(a,names,syms,"wtime_aot_call_reset");
    xl_fixed(a,m,funcs,"wtime:reset",false);
    xl_symbol(a,names,syms,"wtime_aot_call_finish_invocation");
    xl_fixed(a,m,funcs,"wtime:finish_invocation",false);
    xl_symbol(a,names,syms,"wtime_aot_mem_data");
    xl_memory(a,false);
    xl_symbol(a,names,syms,"wtime_aot_mem_grow");
    xl_grow(a,m,guards);
    var globals: u32[>..] = [];
    for ex,i in m.exports {
        if ex.kind == wtype::ExternalKind.Global && m.globals[ex.index].ty.value.kind != wtype::ValKind.V128 {
            globals.push(i as u32);
        }
    }
    var shared: i64 = -1;
    if globals.len >= 16 { shared = x64_new_label(a); }
    xl_symbol(a,names,syms,"wtime_aot_get_global");
    xl_global(a,m,false,false,globals,shared);
    xl_symbol(a,names,syms,"wtime_aot_set_global");
    xl_global(a,m,false,true,globals,shared);
    xl_symbol(a,names,syms,"wtime_aot_active_mem_data");
    xl_memory(a,true);
    xl_symbol(a,names,syms,"wtime_aot_active_allocate");
    xl_fixed(a,m,funcs,"wtime:allocate",true);
    xl_symbol(a,names,syms,"wtime_aot_active_reset");
    xl_fixed(a,m,funcs,"wtime:reset",true);
    xl_symbol(a,names,syms,"wtime_aot_active_get_global");
    xl_global(a,m,true,false,globals,shared);
    if shared >= 0 {
        x64_bind(a,shared);
        xl_shared_globals(a,m,globals);
    }
    xl_symbol(a,names,syms,"wtime_aot_bind_ro_memory");
    xl_bind_view(a,m,roles,VIEW_RO,true,guards);
    xl_symbol(a,names,syms,"wtime_aot_unbind_ro_memory");
    xl_bind_view(a,m,roles,VIEW_RO,false,guards);
    xl_symbol(a,names,syms,"wtime_aot_bind_rw_memory");
    xl_bind_view(a,m,roles,VIEW_RW,true,guards);
    xl_symbol(a,names,syms,"wtime_aot_unbind_rw_memory");
    xl_bind_view(a,m,roles,VIEW_RW,false,guards);
    xl_symbol(a,names,syms,"wtime_aot_call_pure_worker");
    xl_worker(a,m,funcs,roles,context_bytes);
    syms[syms.len-1].size = (a.code.len as u64)-syms[syms.len-1].code_off;
}

// Clamp the reservation itself to the caller's page budget. A zero
// request uses the target default, including the memory64 minimum.
fn xl_reservation(a: X64Asm&, m: const wdec::Module&, guards: bool, limit: i64, too_large: i64) {
    let mt = m.memories[0];
    let wide = mt.index_type == wtype::IndexType.I64;
    let shift = mt.page_size_log2;
    var cap: u64 = if wide { (17592186044416 as u64)>>shift } else if shift == 0 { 4294967295 } else { 65536 };
    var default_pages: u64 = if wide { (8589934592 as u64)>>shift } else { cap };
    if mt.limits.min > default_pages { default_pages = mt.limits.min; }
    if mt.limits.has_max && mt.limits.max < cap { cap = mt.limits.max; }
    let have = x64_new_label(a);
    let ready = x64_new_label(a);
    x64_mov_rm(a,true,RSI,R15,XL_LIMIT);
    x64_test_rr(a,true,RSI,RSI);
    x64_jcc(a,CC_NE,have);
    x64_mov_ri64(a,RSI,default_pages);
    x64_bind(a,have);
    x64_mov_ri64(a,RDX,mt.limits.min);
    x64_cmp_rr(a,true,RSI,RDX);
    x64_jcc(a,CC_B,limit);
    if mt.limits.min > cap { x64_jmp(a,too_large); }
    x64_mov_ri64(a,RAX,cap);
    x64_cmp_rr(a,true,RSI,RAX);
    x64_jcc(a,CC_BE,ready);
    x64_mov_rr(a,true,RSI,RAX);
    x64_bind(a,ready);
    x64_mov_mr(a,true,R15,8,RSI);
    x64_shift_imm(a,true,4,RSI,shift);
    if guards {
        // The entire memory32 effective address range, including the
        // maximum offset and the guard, must be disjoint from host views.
        if !wide { x64_mov_ri64(a,RSI,8589934592); }
        x64_add_ri(a,true,RSI,131072);
    }
}

// Extra memories use descriptors at the top of the context, in reverse
// index order. Each records base, live byte length and the RW bound bit.
fn xl_view_offset(index: u32) -> i32 {
    if index == 0 { return XL_MEMORY; }
    return XL_WORKER_LOCK-24*(index as i32);
}

fn xl_check_rw(a: X64Asm&, roles: const u8[:], ctx: u8, fail: i64) {
    for role,i in roles {
        if role != VIEW_RW { continue; }
        x64_mov_rm(a,true,RAX,ctx,xl_view_offset(i as u32)+16);
        x64_test_rr(a,true,RAX,RAX);
        x64_jcc(a,CC_NE,fail);
    }
}

// Candidate [RDX,R8) is nonempty. Strict comparisons allow adjacent
// spans. An empty binding still prevents dispatch when the role is RW.
fn xl_disjoint(a: X64Asm&, base: i32, length: i32, leading: i32, fail: i64) {
    let next = x64_new_label(a);
    x64_mov_rm(a,true,RAX,RDI,length);
    xl_zero(a,RAX,next);
    x64_mov_rm(a,true,R10,RDI,base);
    if leading != 0 { x64_sub_ri(a,true,R10,leading); }
    x64_cmp_rr(a,true,R8,R10);
    x64_jcc(a,CC_BE,next);
    x64_add_rr(a,true,RAX,R10);
    x64_cmp_rr(a,true,RDX,RAX);
    x64_jcc(a,CC_B,fail);
    x64_bind(a,next);
}

fn xl_bind_view(a: X64Asm&, m: const wdec::Module&, roles: const u8[:], role: u8, bind: bool, guards: bool) {
    var has_role = false;
    for kind in roles { if kind == role { has_role = true; break; } }
    if !has_role { xl_status(a,1); return; }
    let fail = x64_new_label(a);
    let selected = x64_new_label(a);
    let publish = x64_new_label(a);
    xl_handle(a,false,fail);
    for kind,i in roles {
        if kind != role { continue; }
        let next = x64_new_label(a);
        x64_cmp_ri(a,false,RSI,i as i32);
        x64_jcc(a,CC_NE,next);
        x64_lea_disp(a,R9,RDI,xl_view_offset(i as u32));
        if bind { x64_mov_ri64(a,R8,m.memories[i].limits.max<<16); }
        x64_jmp(a,selected);
        x64_bind(a,next);
    }
    x64_bind(a,fail);
    xl_status(a,1);
    x64_bind(a,selected);
    if bind {
        x64_cmp_rr(a,true,RCX,R8);
        x64_jcc(a,CC_A,fail);
        xl_zero(a,RCX,publish);
        xl_zero(a,RDX,fail);
        x64_mov_rr(a,true,R8,RDX);
        x64_add_rr(a,true,R8,RCX);
        x64_jcc(a,CC_B,fail);
        xl_disjoint(a,XL_MEMORY,XL_RESERVED,if guards { 65536 } else { 0 },fail);
        for kind,i in roles {
            if i == 0 || (role == VIEW_RO && kind == VIEW_RO) { continue; }
            let next = x64_new_label(a);
            x64_cmp_ri(a,false,RSI,i as i32);
            x64_jcc(a,CC_E,next);
            let off = xl_view_offset(i as u32);
            xl_disjoint(a,off,off+(if kind == 0 { 16 } else { 8 }),0,fail);
            x64_bind(a,next);
        }
    } else {
        x64_mov_ri32(a,RDX,0);
        x64_mov_ri32(a,RCX,0);
    }
    x64_bind(a,publish);
    x64_mov_mr(a,true,R9,0,RDX);
    x64_mov_mr(a,true,R9,8,RCX);
    if role == VIEW_RW {
        x64_mov_ri32(a,RAX,if bind { 1 } else { 0 });
        x64_mov_mr(a,true,R9,16,RAX);
    }
    xl_status(a,0);
}

fn xl_tables_mutable(m: const wdec::Module&) -> bool {
    for body in m.bodies {
        for ip in body.insns_start..body.insns_start + body.insns_len {
            let op = m.insns[ip].opcode;
            if op == 0x26 || op == 0xFC0C || op == 0xFC0E || op == 0xFC0F || op == 0xFC11 { return true; }
        }
    }
    return false;
}

// Worker threads share linear memory with the suspended guest. Each gets
// a separate context, stack, trap return frame, and private table copy when
// tables can be mutated. Worker mappings are pooled per instance when
// scrubbing is disabled and released on drop.
fn xl_worker(a: X64Asm&, m: const wdec::Module&, funcs: const i64[:], roles: const u8[:], context_bytes: u32) {
    let fail = x64_new_label(a);
    let bounds = x64_new_label(a);
    let invalid = x64_new_label(a);
    let enter = x64_new_label(a);
    let failed = x64_new_label(a);
    let done = x64_new_label(a);
    xl_handle(a,true,fail);
    xl_zero(a,RDX,fail);
    xl_check_rw(a,roles,RDI,fail);
    var slots: u32[>..] = [];
    let size: u64 = if a.native_gc { 0 } else { library_workers(m,slots) };
    if size < 4294967296 {
        x64_mov_ri32(a,RAX,size as u32);
        x64_cmp_rr(a,false,RSI,RAX);
        x64_jcc(a,CC_AE,bounds);
    }
    let table_bytes = table_offset(m,m.tables.len);
    let copy_table = table_bytes > 0 && xl_tables_mutable(m);
    let worker_table_bytes: u64 = if copy_table { table_bytes } else { 0 };
    var targets: i64[>..] = [];
    for entry,i in slots {
        let width = library_worker_width(m,entry);
        if width == 0 { continue; }
        let next = x64_new_label(a);
        x64_cmp_ri(a,false,RSI,i as i32);
        x64_jcc(a,CC_NE,next);
        x64_mov_ri32(a,R9,targets.len as u32);
        x64_jmp(a,enter);
        x64_bind(a,next);
        targets.push(i);
    }
    x64_jmp(a,invalid);
    x64_bind(a,fail);
    xl_error(a,R8,19);
    x64_bind(a,bounds);
    xl_error(a,R8,3);
    x64_bind(a,invalid);
    xl_error(a,R8,4);
    if targets.len == 0 { return; }
    x64_bind(a,enter);
    xl_enter(a,RCX,R8,3);
    x64_mov_rr(a,true,RBP,RDI);
    x64_mov_rr(a,true,RBX,RDX);
    x64_mov_rr(a,false,R14,R9);
    let reserve: u64 = if a.exceptions { NATIVE_EXN_HEADER+(a.exception_bytes as u64) } else { 0 };
    let length = (xl_stack_top() as u64)+worker_table_bytes+reserve;
    let ready_arena = x64_new_label(a);
    if !a.scrub_library {
        let spin = x64_new_label(a);
        let locked = x64_new_label(a);
        let empty = x64_new_label(a);
        x64_bind(a,spin);
        x64_xor_rr(a,false,RAX,RAX);
        x64_mov_ri32(a,RCX,1);
        a.code.push(0xf0);
        x64_rex(a,false,RCX,0,RBP);
        a.code.append([0x0f,0xb1]);
        x64_modrm_disp(a,RCX,RBP,XL_WORKER_LOCK);
        x64_jcc(a,CC_E,locked);
        a.code.append([0xf3,0x90]); // pause
        x64_jmp(a,spin);
        x64_bind(a,locked);
        x64_mov_rm(a,true,RAX,RBP,XL_WORKER_POOL);
        xl_zero(a,RAX,empty);
        x64_mov_rm(a,true,RCX,RAX,XL_WORKER_POOL);
        x64_mov_mr(a,true,RBP,XL_WORKER_POOL,RCX);
        x64_bind(a,empty);
        x64_mov_mi32(a,false,RBP,XL_WORKER_LOCK,0);
        x64_test_rr(a,true,RAX,RAX);
        x64_jcc(a,CC_NE,ready_arena);
    }
    x64_mov_ri32(a,RAX,9);
    x64_mov_ri32(a,RDI,0);
    x64_mov_ri64(a,RSI,length);
    x64_mov_ri32(a,RDX,3);
    x64_mov_ri32(a,R10,if a.exceptions { 0x4022 } else { 0x22 });
    x64_mov_ri64(a,R8,0xffffffffffffffff);
    x64_mov_ri32(a,R9,0);
    x64_syscall(a);
    x64_cmp_ri(a,true,RAX,-4095);
    x64_jcc(a,CC_AE,failed);
    x64_bind(a,ready_arena);
    x64_mov_rr(a,true,R15,RAX);
    x64_mov_rr(a,true,RDI,RAX);
    x64_mov_rr(a,true,RSI,RBP);
    let copy_ctx: u32 = if roles.len > 1 { XL_WORKER_LOCK as u32 }
        else { min(((context_bytes + 7) & 0xfffffff8) as u32, XL_WORKER_LOCK as u32) };
    let copy_qwords: u32 = max(copy_ctx, 128) / 8;
    x64_mov_ri32(a,RCX,copy_qwords);
    a.code.append([0xf3,0x48,0xa5]); // rep movsq
    if copy_table {
        x64_mov_rm(a,true,RSI,R15,TABLE_BASE);
        x64_lea_disp(a,RDI,R15,xl_stack_top());
        x64_mov_mr(a,true,R15,TABLE_BASE,RDI);
        x64_mov_ri64(a,RCX,table_bytes/8);
        a.code.append([0xf3,0x48,0xa5]);
    }
    if a.exceptions {
        // RDI points just past the private tables (or stack top when tables are shared).
        if !copy_table { x64_lea_disp(a,RDI,R15,xl_stack_top()); }
        x64_mov_rm(a,true,RSI,R15,a.exception_offset);
        x64_mov_mr(a,true,R15,a.exception_offset,RDI);
        x64_mov_rm(a,true,RCX,RSI,0);
        x64_add_ri(a,true,RCX,NATIVE_EXN_HEADER as i32);
        a.code.append([0xf3,0xa4]);
    }
    x64_mov_ri64(a,RAX,length);
    x64_mov_mr(a,true,R15,XL_WORKER_LEN,RAX);
    if !a.scrub_library {
        x64_mov_mr(a,true,R15,XL_WORKER_LOCK,RBP);
        x64_mov_ri32(a,RAX,0);
        x64_mov_mr(a,true,R15,XL_WORKER_POOL,RAX);
    }
    x64_mov_ri32(a,RAX,0);
    x64_mov_mr(a,true,R15,XL_CALLBACK,RAX);
    x64_mov_mr(a,true,R15,XL_HOST_SP,RAX);
    x64_mov_rm(a,true,RAX,R15,0);
    x64_mov_mr(a,true,R15,8,RAX);
    x64_lea_disp(a,RAX,R15,XL_STACK_BASE + (if a.free_r13_r14 || a.implicit_guards { 131072 } else { 0 }));
    x64_mov_mr(a,true,R15,XL_FLOOR,RAX);
    x64_mov_rr(a,false,R9,R14);
    xl_switch(a,false);
    for slot,i in targets {
        let next = x64_new_label(a);
        let entry = slots[slot];
        let wide = library_worker_width(m,entry) == 8;
        if i+1 < targets.len {
            x64_cmp_ri(a,false,R9,i as i32);
            x64_jcc(a,CC_NE,next);
        }
        for arg in 4 {
            x64_mov_rm(a,wide,RAX,RBX,(8*arg) as i32);
            x64_push(a,RAX);
        }
        x64_call(a,funcs[entry-1]);
        store_check_exception(a,a.uncaught);
        x64_pop(a,RAX);
        if !wide { x64_mov_rr(a,false,RAX,RAX); }
        x64_jmp(a,done);
        x64_bind(a,next);
    }
    x64_bind(a,done);
    xl_success(a,8);
    x64_bind(a,failed);
    x64_mov_rm(a,true,RDX,RSP,16);
    x64_mov_ri32(a,RAX,19);
    xl_optional(a,RDX,RAX,1);
    x64_mov_ri32(a,RAX,2);
    xl_leave(a);
}

// Guarded protocol libraries have no direct-export context. Their NODELETE
// image owns one installation word and the previous kernel sigaction in BSS.
// Recovery state stays in the interrupted instance, including worker copies.
fn xl_install_guards(a: X64Asm&, first: i64, end: i64, bounds: i64, failed: i64) {
    let claim = x64_new_label(a);
    let install = x64_new_label(a);
    let ready = x64_new_label(a);
    let restorer = x64_new_label(a);
    let handler = x64_new_label(a);
    let chain = x64_new_label(a);
    let wait = x64_new_label(a);
    let reset = x64_new_label(a);
    let ignore = x64_new_label(a);
    let ready_ignore = x64_new_label(a);
    x64_lea_rip(a,R8,3,0);
    x64_bind(a,claim);
    x64_cmp_mi8(a,false,R8,0,2);
    x64_jcc(a,CC_E,ready);
    x64_xor_rr(a,false,RAX,RAX);
    x64_mov_ri32(a,RCX,1);
    a.code.append([0xf0,0x41,0x0f,0xb1,0x08]); // lock cmpxchg [r8],ecx
    x64_jcc(a,CC_E,install);
    a.code.append([0xf3,0x90]); // pause
    x64_jmp(a,claim);

    x64_bind(a,install);
    // Block SIGSEGV on the installing thread until the kernel has copied
    // out the old action. A concurrent handler on another thread waits below.
    x64_sub_ri(a,true,RSP,48);
    x64_mov_mi32(a,true,RSP,32,0x400);
    x64_xor_rr(a,false,RDI,RDI);
    x64_lea_disp(a,RSI,RSP,32);
    x64_lea_disp(a,RDX,RSP,40);
    x64_mov_ri32(a,R10,8);
    x64_mov_ri32(a,RAX,14); // rt_sigprocmask(SIG_BLOCK)
    x64_syscall(a);
    let fail = x64_new_label(a);
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_NE,fail);
    x64_lea_rip(a,RAX,0,handler);
    x64_mov_mr(a,true,RSP,0,RAX);
    x64_mov_mi32(a,true,RSP,8,0x4c000004); // NODEFER | ONSTACK | RESTORER | SIGINFO
    x64_lea_rip(a,RAX,0,restorer);
    x64_mov_mr(a,true,RSP,16,RAX);
    x64_mov_mi32(a,true,RSP,24,0);
    x64_mov_ri32(a,RDI,11);
    x64_mov_rr(a,true,RSI,RSP);
    x64_lea_disp(a,RDX,R8,8);
    x64_mov_ri32(a,RAX,13); // rt_sigaction
    x64_syscall(a);
    x64_mov_rr(a,true,R9,RAX);
    let restore = x64_new_label(a);
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_NE,restore);
    x64_mov_mi32(a,false,R8,0,2); // publish the previous action
    x64_bind(a,restore);
    x64_mov_ri32(a,RDI,2);
    x64_lea_disp(a,RSI,RSP,40);
    x64_xor_rr(a,false,RDX,RDX);
    x64_mov_ri32(a,RAX,14); // rt_sigprocmask(SIG_SETMASK)
    x64_syscall(a);
    x64_test_rr(a,true,R9,R9);
    x64_jcc(a,CC_NE,fail);
    x64_add_ri(a,true,RSP,48);
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_NE,failed);
    x64_jmp(a,ready);
    x64_bind(a,fail);
    x64_mov_mi32(a,false,R8,0,0);
    x64_jmp(a,failed); // constructor trap discards the guest stack

    x64_bind(a,restorer);
    x64_mov_ri32(a,RAX,15);
    x64_syscall(a);
    x64_ud2(a);

    x64_bind(a,handler);
    // Only protection faults in this image's guest code can own R15.
    x64_cmp_mi8(a,false,RSI,8,2); // SEGV_ACCERR
    x64_jcc(a,CC_NE,chain);
    x64_mov_rm(a,true,RAX,RDX,168); // REG_RIP
    x64_lea_rip(a,RCX,0,first);
    x64_cmp_rr(a,true,RAX,RCX);
    x64_jcc(a,CC_B,chain);
    x64_lea_rip(a,RCX,0,end);
    x64_cmp_rr(a,true,RAX,RCX);
    x64_jcc(a,CC_AE,chain);
    x64_mov_rm(a,true,RCX,RDX,96); // REG_R15
    x64_cmp_mi8(a,true,RCX,XL_STATE,1);
    x64_jcc(a,CC_NE,chain);
    x64_cmp_mi8(a,true,RCX,XL_HOST_SP,0);
    x64_jcc(a,CC_E,chain);
    x64_mov_rm(a,true,RAX,RSI,16); // si_addr
    x64_alu_rm(a,true,0x2b,RAX,RCX,XL_MEMORY);
    x64_mov_ri64(a,R8,0x200010000);
    x64_cmp_rr(a,true,RAX,R8);
    x64_jcc(a,CC_AE,chain);
    x64_lea_rip(a,RAX,0,bounds);
    x64_mov_mr(a,true,RDX,168,RAX);
    x64_ret(a);

    // Keep the original three arguments and signal frame for the next
    // handler. For SIG_DFL restore the action and repeat the fault.
    x64_bind(a,chain);
    x64_lea_rip(a,R8,3,0);
    x64_bind(a,wait);
    x64_cmp_mi8(a,false,R8,0,2);
    x64_jcc(a,CC_NE,wait);
    x64_mov_rm(a,true,RAX,R8,8);
    x64_cmp_ri(a,true,RAX,1);
    x64_jcc(a,CC_B,reset);
    x64_jcc(a,CC_E,ignore);
    a.code.append([0xff,0xe0]); // jmp rax
    x64_bind(a,ignore);
    x64_cmp_mi8(a,false,RSI,8,0);
    x64_jcc(a,CC_LE,ready_ignore);
    x64_bind(a,reset);
    x64_sub_ri(a,true,RSP,32);
    for i in 4 { x64_mov_mi32(a,true,RSP,(i*8) as i32,0); }
    x64_mov_rr(a,true,RSI,RSP);
    x64_xor_rr(a,false,RDX,RDX);
    x64_mov_ri32(a,R10,8);
    x64_mov_ri32(a,RAX,13);
    x64_syscall(a);
    x64_add_ri(a,true,RSP,32);
    // An asynchronously delivered SIGSEGV has no faulting instruction
    // to retry. Re-raise on the interrupted thread in either case.
    x64_mov_ri32(a,RAX,39); // getpid
    x64_syscall(a);
    x64_mov_rr(a,false,RDI,RAX);
    x64_mov_ri32(a,RAX,186); // gettid
    x64_syscall(a);
    x64_mov_rr(a,false,RSI,RAX);
    x64_mov_ri32(a,RDX,11);
    x64_mov_ri32(a,RAX,234); // tgkill
    x64_syscall(a);
    x64_bind(a,ready_ignore);
    x64_ret(a);
    x64_bind(a,ready);
}
