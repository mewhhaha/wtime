namespace waot;

import types.types;
import decode.module;
import aot.a64_asm;
import aot.a64_host;
import aot.host_module;

// A worker thread runs a fresh instance of the same program. It only shares its control page with the thread that started
// it, see wt_view_spawn in support/runner.goose and support/tool_threads.goose.
let ARM_THREAD: u32 = 984; // in the context: the control page of a worker, 0 on the main thread
let CONTROL_MEMORY: u32 = 48; // base and size of its memory, for the thread that joins it
let CONTROL_PRIVATE: u32 = 512; // set if nobody reads that memory any more
let CONTROL_ARGS: u32 = 520; // the program's first stack pointer
let CONTROL_STACK: u32 = 528; // the worker's stack pointer
let CONTROL_CONTEXT: u32 = 1024; // a copy of the context from ARM_ARGC up to the private instances

fn a64_has_workers(m: const wdec::Module&, process: const u8[:]) -> bool {
    if m.memories.len != 1 || m.memories[0].index_type != wtype::IndexType.I64 { return false; }
    for imp in m.imports {
        if wdec::mod_slice(m,imp.module_span) != "env" || wdec::mod_slice(m,imp.name_span) != "wt_view_spawn" { continue; }
        return supports_memory_workers(process);
    }
    return false;
}

// Copies into the control page in x0 what a worker needs from the calling thread. Leaves the page in x0 and x9.
fn a64_share_context(a: A64Asm&) {
    a64_mov_rr(a,true,9,0);
    a64_str64_uoff(a,25,9,CONTROL_ARGS);
    a64_add_imm(a,true,0,9,CONTROL_CONTEXT);
    a64_add_imm(a,true,1,26,64);
    a64_mov_imm64(a,2,832);
    a64_copy(a,false,false);
    a64_mov_rr(a,true,0,9);
}

// x0 = control page, x1 = top of the new stack. Returns the thread id or an error.
fn a64_clone_worker(a: A64Asm&) {
    let parent = a64_new_label(a);
    a64_mov_rr(a,true,10,1);
    a64_share_context(a);
    // VM | FS | FILES | SIGHAND | THREAD | SYSVSEM | PARENT_SETTID | CHILD_CLEARTID
    a64_mov_imm64(a,0,0x350f00);
    a64_mov_rr(a,true,1,10);
    a64_mov_rr(a,true,2,9);
    a64_mov_imm64(a,3,0);
    a64_mov_rr(a,true,4,9);
    a64_syscall(a,220);
    a64_cmp(a,0,31,1,parent);
    a64_mov_rr(a,true,0,9);
    a64_bl(a,a.worker);
    a64_mov_imm64(a,0,0);
    a64_syscall(a,93); // exit, of this thread only
    a64_brk(a);
    a64_bind(a,parent);
}

// x0 = control page. Returns the function to start a thread with.
fn a64_worker_address(a: A64Asm&) {
    let skip = a64_new_label(a);
    a64_share_context(a);
    a64_emit(a,0x10000040); // adr x0,.+8
    a64_b(a,skip);
    a64_b(a,a.worker);
    a64_bind(a,skip);
}

// The worker is a C function of its control page. It goes on at `common` with the page in x9.
fn a64_worker_enter(a: A64Asm&, common: i64) {
    a64_bind(a,a.worker);
    a64_frame(a,160,true);
    for i in 12 { a64_str64_uoff(a,19+(i as u32),31,(i as u32)*8); }
    for i in 8 { a64_emit(a,0xfd0003e0 | ((12+(i as u32))<<10) | (8+(i as u32))); } // str d8..d15
    a64_mov_rr(a,true,9,0);
    a64_get_sp(a,1);
    a64_str64_uoff(a,1,9,CONTROL_STACK);
    a64_ldr64_uoff(a,25,9,CONTROL_ARGS);
    a64_mov_imm64(a,27,0); // no stack mapped yet
    a64_b(a,common);
}

// Takes over the main thread's arguments and grants, with the page in x9. Goes to `main` if there is none.
fn a64_worker_context(a: A64Asm&, main: i64) {
    a64_str64_uoff(a,9,26,ARM_THREAD);
    a64_cbz(a,true,9,false,main);
    a64_add_imm(a,true,0,26,64);
    a64_add_imm(a,true,1,9,CONTROL_CONTEXT);
    a64_mov_imm64(a,2,832);
    a64_copy(a,false,false);
}

// After _start has returned: hands back or frees the worker's memory. The main thread goes on.
fn a64_worker_memory(a: A64Asm&, tail: u64) {
    let main = a64_new_label(a);
    let keep = a64_new_label(a);
    a64_ldr64_uoff(a,9,26,ARM_THREAD);
    a64_cbz(a,true,9,false,main);
    a64_mov_rr(a,true,0,19);
    a64_mov_imm64(a,1,tail);
    a64_add_rr(a,true,1,23,1);
    a64_ldr64_uoff(a,2,9,CONTROL_PRIVATE);
    let done = a64_new_label(a);
    a64_cbz(a,true,2,false,keep);
    a64_syscall(a,215); // munmap
    a64_b(a,done);
    a64_bind(a,keep);
    a64_str64_uoff(a,0,9,CONTROL_MEMORY);
    a64_str64_uoff(a,1,9,CONTROL_MEMORY+8);
    a64_bind(a,done);
    a64_mov_imm64(a,0,0);
    a64_bind(a,main);
}

// Ends the process, or only the thread in a worker. The exit code is in x0.
fn a64_exit(a: A64Asm&) {
    if a.worker >= 0 {
        let main = a64_new_label(a);
        a64_ldr64_uoff(a,9,26,ARM_THREAD);
        a64_cbz(a,true,9,false,main);
        a64_b(a,a.worker_exit);
        a64_bind(a,main);
    }
    a64_syscall(a,94);
}

// Returns to whoever started the thread. Its result is already in the control page.
fn a64_worker_leave(a: A64Asm&, stack: u64, stack_bytes: u64, context_bytes: u64, slots: const u32[:], tail: u64) {
    let no_stack = a64_new_label(a);
    a64_bind(a,a.worker_exit);
    a64_ldr64_uoff(a,1,9,CONTROL_STACK);
    a64_add_imm(a,true,31,1,0);
    a64_cbz(a,true,27,false,no_stack);
    a64_mov_imm64(a,1,stack);
    a64_sub_rr(a,true,0,27,1);
    a64_mov_imm64(a,1,stack_bytes);
    a64_syscall(a,215);
    for slot in slots {
        // The memory of a private support module.
        a64_ldr64_uoff(a,0,26,slot);
        a64_ldr64_uoff(a,1,26,slot+24);
        a64_mov_imm64(a,2,tail);
        a64_add_rr(a,true,1,1,2);
        a64_syscall(a,215);
    }
    a64_bind(a,no_stack);
    a64_mov_rr(a,true,0,26);
    a64_mov_imm64(a,1,context_bytes);
    a64_syscall(a,215);
    for i in 12 { a64_ldr64_uoff(a,19+(i as u32),31,(i as u32)*8); }
    for i in 8 { a64_emit(a,0xfd4003e0 | ((12+(i as u32))<<10) | (8+(i as u32))); }
    a64_frame(a,160,false);
    a64_mov_imm64(a,0,0);
    a64_ret(a);
}
