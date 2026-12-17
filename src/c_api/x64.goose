namespace waot;

import std;
import decode.module;
import aot.x64_asm;
import aot.x64_host;
import aot.x64_tables;
import aot.x64_process;
import aot.x64_store_host;
import c_api.layout;

// Acquire the short-lived engine gate independently of the library
// call lock. A tick from a second thread can interrupt an active call.
fn epoch_gate(a: X64Asm&) {
    let retry = x64_new_label(a);
    x64_bind(a,retry);
    x64_mov_ri32(a,RAX,1);
    a.code.push(0x87); // xchg eax,[rdi+gate]
    x64_modrm_disp(a,RAX,RDI,wcapi::EPOCH_GATE as i32);
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_NE,retry);
}

fn epoch_entry(a: X64Asm&, windows: bool = false) {
    if windows {
        x64_push(a,RDI);
        x64_mov_rr(a,true,RDI,RCX);
    }
    let done = x64_new_label(a);
    let unlock = x64_new_label(a);
    x64_test_rr(a,true,RDI,RDI);
    x64_jcc(a,CC_E,done);
    epoch_gate(a);
    x64_mov_rm(a,true,RAX,RDI,wcapi::TICKS as i32);
    x64_add_ri(a,true,RAX,1);
    x64_mov_mr(a,true,RDI,wcapi::TICKS as i32,RAX);
    x64_mov_rm(a,true,RCX,RDI,wcapi::ARMED as i32);
    x64_test_rr(a,true,RCX,RCX);
    x64_jcc(a,CC_E,unlock);
    x64_mov_rm(a,true,RCX,RDI,wcapi::TARGET as i32);
    x64_cmp_rr(a,true,RAX,RCX);
    x64_jcc(a,CC_B,unlock);
    x64_mov_ri32(a,RAX,0x7fff0002);
    x64_mov_mr(a,false,RDI,wcapi::INTERRUPT as i32,RAX);
    x64_bind(a,unlock);
    x64_xor_rr(a,false,RAX,RAX);
    x64_mov_mr(a,false,RDI,wcapi::EPOCH_GATE as i32,RAX);
    x64_bind(a,done);
    if windows { x64_pop(a,RDI); }
    x64_ret(a);
    x64_patch_fixups_pic(a,0,0,0);
}


// Imports for the private C API linker. Native memory belongs to the
// embedder or an owned allocation. Slices always refer to Goose memory.
fn c_binding(a: X64Asm&, m: const wdec::Module&, imp: wdec::ImportRec, fault: i64, init: i64, functions: const i64[:]) -> i64 {
    let name = wdec::mod_slice(m,imp.name_span);
    if wdec::mod_slice(m,imp.module_span) != "env" || !starts_with(name,"wt_c_") { return -1; }
    let lbl = x64_new_label(a);
    x64_bind(a,lbl);
    let st = m.subtypes[imp.type_idx];
    if name == "wt_c_spawn" {
        for ex in m.exports {
            if wdec::mod_slice(m,ex.name) == "wt_c_listener" {
                listener_thread(a,m,init,functions[ex.index]);
                return lbl;
            }
        }
        exit(1);
    }
    if name == "wt_c_fstat" { process_syscall(a,5,2,0); return lbl; }
    if name == "wt_c_geteuid" { process_syscall(a,107,0,0); return lbl; }
    if name == "wt_c_mkdirat" { process_syscall(a,258,3,0); return lbl; }
    if name == "wt_c_renameat" { process_syscall(a,264,4,0); return lbl; }
    if name == "wt_c_unlinkat" { process_syscall(a,263,3,0); return lbl; }
    if name == "wt_c_getrandom" { process_syscall(a,318,3,0); return lbl; }
    if name == "wt_c_memfd" { process_syscall(a,319,2,0); return lbl; }
    if name == "wt_c_fcntl" { process_syscall(a,72,3,0); return lbl; }
    if name == "wt_c_write" { process_syscall(a,1,3,0); return lbl; }
    if name == "wt_c_close" { process_syscall(a,3,1,0); return lbl; }
    if name == "wt_c_wait" { process_syscall(a,202,4,0); return lbl; }
    if name == "wt_c_read_signal" { process_syscall(a,0,3,0); return lbl; }
    if name == "wt_c_signal_mask" { process_syscall(a,14,4,0); return lbl; }
    if name == "wt_c_open_dir" { process_syscall(a,257,4,0); return lbl; }
    if name == "wt_c_map" { process_syscall(a,9,6,0); return lbl; }
    if name == "wt_c_protect" { process_syscall(a,10,3,0); return lbl; }
    if name == "wt_c_advise" { process_syscall(a,28,3,0); return lbl; }
    if name == "wt_c_unmap" { process_syscall(a,11,2,0); return lbl; }
    if name == "wt_c_enter" { store_enter(a); return lbl; }
    if name == "wt_c_cpu" { store_cpu(a); return lbl; }
    if name == "wt_c_pkey_alloc" { process_primitive(a,"store_pkey_alloc",-1,true,fault); return lbl; }
    if name == "wt_c_pkey_free" { process_primitive(a,"store_pkey_free",-1,true,fault); return lbl; }
    if name == "wt_c_pkey_protect" { process_primitive(a,"store_pkey_protect",-1,true,fault); return lbl; }
    if name == "wt_c_pku" { process_primitive(a,"store_pku",-1,true,fault); return lbl; }
    if name == "wt_c_read_pkru" { process_primitive(a,"store_read_pkru",-1,true,fault); return lbl; }
    if name == "wt_c_write_pkru" { process_primitive(a,"store_write_pkru",-1,true,fault); return lbl; }
    if name == "wt_c_copy" { process_primitive(a,"store_copy",-1,true,fault); return lbl; }
    if name == "wt_c_callback" || name == "wt_c_finalize" {
        // callback(user_data, params, nparams, results, nresults)
        // or finalizer(user_data). A nested library call can grow the
        // Goose heap, so synchronize its committed size on both sides.
        let sysv: u8[5] = [RDI,RSI,RDX,RCX,R8];
        let win: u8[5] = [RCX,RDX,R8,R9,R10];
        x64_mov_rm(a,true,RAX,RSP,(st.len1*8) as i32);
        for i in st.len1-1 {
            x64_mov_rm(a,true,if a.windows_abi { win[i] } else { sysv[i] },RSP,((st.len1-1-i)*8) as i32);
        }
        x64_mov_mr(a,true,R15,40,R13);
        x64_push(a,RBP);
        x64_mov_rr(a,true,RBP,RSP);
        a.code.append([0x48,0x83,0xe4,0xf0]); // and rsp,-16
        if a.windows_abi {
            x64_sub_ri(a,true,RSP,48);
            if st.len1 == 6 { x64_mov_mr(a,true,RSP,32,R10); }
        }
        a.code.append([0xff,0xd0]); // call rax
        x64_mov_rr(a,true,RSP,RBP);
        x64_pop(a,RBP);
        x64_mov_rm(a,true,R13,R15,40);
    } else if name == "wt_c_gate" {
        x64_mov_rm(a,true,RDI,RSP,8);
        epoch_gate(a);
    } else if name == "wt_c_alloc" {
        // mmap a zeroed allocation, retaining its size before the
        // aligned payload so delete never depends on a caller's length.
        let fail = x64_new_label(a);
        let done = x64_new_label(a);
        x64_mov_rm(a,true,RSI,RSP,8);
        x64_add_ri(a,true,RSI,16);
        x64_jcc(a,CC_B,fail);
        x64_mov_ri32(a,RAX,9);
        x64_xor_rr(a,false,RDI,RDI);
        x64_mov_ri32(a,RDX,3);
        x64_mov_ri32(a,R10,0x22);
        x64_mov_ri64(a,R8,0xffffffffffffffff);
        x64_xor_rr(a,false,R9,R9);
        x64_syscall(a);
        x64_cmp_ri(a,true,RAX,-4095);
        x64_jcc(a,CC_AE,fail);
        x64_mov_mr(a,true,RAX,0,RSI);
        x64_add_ri(a,true,RAX,16);
        x64_jmp(a,done);
        x64_bind(a,fail);
        x64_xor_rr(a,false,RAX,RAX);
        x64_bind(a,done);
    } else if name == "wt_c_free" {
        let done = x64_new_label(a);
        x64_mov_rm(a,true,RDI,RSP,8);
        x64_test_rr(a,true,RDI,RDI);
        x64_jcc(a,CC_E,done);
        x64_sub_ri(a,true,RDI,16);
        x64_mov_rm(a,true,RSI,RDI,0);
        x64_mov_ri32(a,RAX,11);
        x64_syscall(a);
        x64_bind(a,done);
    } else if name == "wt_c_load" {
        x64_mov_rm(a,true,RDI,RSP,8);
        x64_mov_rm(a,true,RAX,RDI,0);
    } else if name == "wt_c_save" || name == "wt_c_save32" {
        x64_mov_rm(a,true,RDI,RSP,16);
        x64_mov_rm(a,true,RAX,RSP,8);
        x64_mov_mr(a,name == "wt_c_save",RDI,0,RAX);
    } else if name == "wt_c_strlen" {
        x64_mov_rm(a,true,RDI,RSP,8);
        x64_mov_ri64(a,RCX,0xffffffffffffffff);
        x64_xor_rr(a,false,RAX,RAX);
        a.code.append([0xf2,0xae]); // repne scasb
        x64_sub_rr(a,true,RAX,RCX);
        x64_sub_ri(a,true,RAX,2);
    } else if name == "wt_c_in" || name == "wt_c_out" || name == "wt_c_address" {
        let ptr = if name == "wt_c_in" { RDI } else { RSI };
        x64_mov_rm(a,true,ptr,RSP,16);
        x64_mov_rm(a,true,RCX,RSP,8);
        host_range(a,ptr,RCX,fault);
        x64_add_rr(a,true,ptr,R12);
        if name == "wt_c_address" {
            x64_mov_rr(a,true,RAX,ptr);
        } else {
            x64_mov_rm(a,true,if ptr == RDI { RSI } else { RDI },RSP,24);
            a.code.append([0xf3,0xa4]); // rep movsb
        }
    } else {
        print("unrecognized private C import: ",name);
        exit(1);
    }
    host_return(a,st.len1 as i32,st.len2 == 1);
    return lbl;
}

// Linux thread entry for the nonblocking HTTP server. The child has a
// separate machine stack, globals, table and Goose linear memory. It
// calls only Goose and direct native operations, never the C library.
fn listener_thread(a: X64Asm&, m: const wdec::Module&, init: i64, run: i64) {
    let parent = x64_new_label(a);
    x64_mov_rm(a,true,RDX,RSP,24); // parent_tid and child_tid
    x64_mov_rr(a,true,R10,RDX);
    x64_mov_rm(a,true,RAX,RSP,16);
    x64_mov_rm(a,true,RSI,RSP,8);
    x64_sub_ri(a,true,RSI,24);
    x64_mov_mr(a,true,RSI,0,RAX);
    x64_mov_mr(a,true,RSI,8,RDX);
    x64_mov_mr(a,true,RSI,16,RDX);
    // CLONE_VM | FS | FILES | SIGHAND | THREAD | SYSVSEM |
    // PARENT_SETTID | CHILD_CLEARTID. Thread exit wakes the join futex.
    x64_mov_ri32(a,RDI,0x350f00);
    x64_mov_ri32(a,RAX,56);
    x64_syscall(a);
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_NE,parent);
    x64_pop(a,R15);
    x64_call(a,init);
    x64_call(a,run);
    x64_pop(a,RAX);
    x64_pop(a,RDI);
    x64_mov_mr(a,false,RDI,8,RAX);
    if m.tables.len > 0 {
        var size: u64 = 0;
        for table in m.tables { size += table.ty.limits.min*8; }
        x64_mov_rm(a,true,RDI,R15,TABLE_BASE);
        x64_mov_ri64(a,RSI,if size == 0 { 1 } else { size });
        x64_mov_ri32(a,RAX,11);
        x64_syscall(a);
    }
    x64_mov_rm(a,true,RDI,R15,32);
    x64_sub_ri(a,true,RDI,65536);
    x64_mov_rm(a,true,RSI,R15,8);
    x64_shift_imm(a,true,4,RSI,16);
    x64_add_ri(a,true,RSI,131072);
    x64_mov_ri32(a,RAX,11);
    x64_syscall(a);
    x64_mov_ri32(a,RAX,60);
    x64_xor_rr(a,false,RDI,RDI);
    x64_syscall(a);
    x64_bind(a,parent);
    host_return(a,3,true);
}
