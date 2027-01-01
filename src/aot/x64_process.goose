namespace waot;

import std;
import types.types;
import decode.module;
import aot.host_module;
import aot.x64_asm;
import aot.x64_host;
import aot.x64_tls;
import aot.x64_store_host;

// At the top of each private support frame are the guest registers saved
// by support_enter. Keep private and guest addresses in separate spaces.
let SAVED_CTX: i32 = 256;
let SAVED_GLOBALS: i32 = 264;
let SAVED_SIZE: i32 = 272;
let SAVED_BASE: i32 = 280;

// The address of the program's globals. With --optimize, R14 may point into its memory instead.
fn saved_globals(a: X64Asm&, r: u8) {
    if x64_optimize {
        x64_mov_rm(a, true, r, R15, SAVED_CTX);
        x64_lea_disp(a, r, r, a.globals_offset);
    } else { x64_mov_rm(a, true, r, R15, SAVED_GLOBALS); }
}

// Imports that only the Linux x64 standalone target implements.
fn x64_only_import(name: const u8[:]) -> bool {
    return name == "wt_snapshot" || name == "wt_snapshot_light" || name == "wt_stat" || name == "wt_stat_all" || name == "wt_list_kinds" || name == "wt_path_kind" || name == "gs_os_is_terminal" ||
        name == "wt_fork" || name == "wt_fork_send" || name == "wt_fork_receive" || name == "wt_fork_wait" ||
        name == "wt_fork_detach" || name == "wt_fork_poll" || name == "wt_processors" || name == "wt_lanes_open" || name == "wt_lanes_enter" || name == "wt_lanes_save" ||
        name == "wt_lanes_close" || name == "wt_lanes_settle" || name == "wt_lanes_renew" || name == "wt_lanes_fill" || name == "wt_lanes_warm" || name == "wt_lanes_grow" || name == "wt_memory_share" || name == "wt_word_cas";
}

fn process_import(name: const u8[:]) -> bool {
    return name == "wt_tool_address" || name == "wt_tool_call" ||
        name == "wt_tls_pair" || name == "wt_tls_address" || name == "wt_tls_call" || name == "wt_map_open" || name == "wt_map_input" || name == "wt_map_next" || name == "wt_map_close" ||
        name == "wt_blob_open" || name == "wt_blob_input" || name == "wt_blob_put" || name == "wt_blob_take" || name == "wt_blob_close" ||
        name == "wt_view" || name == "wt_view_atomic" || name == "wt_view_wait" || name == "wt_view_group_wait" || name == "wt_view_spawn" || name == "wt_view_join" ||
        name == "wt_store_timer" || name == "wt_store_cpu" || name == "wt_store_image" || name == "wt_store_release" ||
        name == "wt_store_recycle" || name == "wt_store_heap" || name == "wt_store_discard" || name == "wt_store_frame" || name == "wt_store_enter" || name == "wt_store_memory" ||
        name == "wt_store_sync" || name == "wt_store_sync_page" || name == "wt_pool" || name == "wt_parallelism" ||
        name == "wt_shutdown_fd" || name == "wt_shutdown_control" || name == "wt_cancel_worker" ||
        name == "wt_request_worker" || name == "wt_socket" || name == "wt_reactor" || name == "wt_send" || name == "wt_recv" ||
        name == "wt_cache_dir" || name == "wt_cache_entry" ||
        name == "wt_cli_input" || name == "wt_command_output" || name == "wt_aot_read" || name == "wt_aot_write" ||
        name == "wt_aot_cache_dir" || name == "wt_aot_cache_hit" || name == "wt_aot_cache_leaves" || name == "wt_aot_cache_publish" || name == "wt_sha256_blocks" || name == "wt_preopen" || name == "wt_open" || name == "wt_mutate" ||
        name == "wt_read" || name == "wt_write" || name == "wt_ctl" ||
        name == "gs_os_poll_stdio" || name == "gs_os_read_available" || name == "gs_os_is_terminal" ||
        name == "gs_os_random_u64" || name == "gs_os_random_bytes" || name == "gs_os_sleep_ms" ||
        name == "gs_trim_memory" || name == "gs_os_read_line" || name == "gs_os_read_stdin" ||
        name == "gs_os_read_stdin_max" || name == "gs_os_rename_file" ||
        name == "getcwd" || name == "gs_os_realpath" ||
        name == "gs_os_remove_file" || name == "gs_os_remove_dir" ||
        name == "gs_os_make_dir" || name == "gs_os_write_file_atomic" || name == "gs_os_list_dir" ||
        name == "gs_os_file_exists" || name == "gs_os_is_dir" || name == "gs_os_read_file" ||
        name == "gs_os_write_file" || name == "gs_os_append_file" || name == "gs_os_arg_count" ||
        name == "gs_os_arg" || name == "gs_os_resource_dir" || name == "gs_os_getenv" ||
        name == "gs_find_any" || name == "gs_find_pair" || x64_only_import(name);
}

let HOST_SIZE: i32 = 120;  // in the host's own context

// Kernel and native memory access for a --host module only.
fn host_primitive(a: X64Asm&, name: const u8[:]) -> bool {
    if name == "host_syscall" {
        let regs: u8[6] = [RDI, RSI, RDX, R10, R8, R9];
        x64_mov_rm(a, true, RAX, RSP, 56);
        for i in 6 { x64_mov_rm(a, true, regs[i], RSP, 48 - (i as! i32) * 8); }
        x64_syscall(a);
        host_return(a, 7, true);
    } else if name == "host_address" {
        x64_mov_rm(a, true, RAX, RSP, 16); // the length is on top
        x64_add_rr(a, true, RAX, R12);
        host_return(a, 2, true);
    } else if name == "host_load32" || name == "host_load64" {
        x64_mov_rm(a, true, RCX, RSP, 8);
        x64_mov_rm(a, name == "host_load64", RAX, RCX, 0);
        host_return(a, 1, true);
    } else if name == "host_store32" || name == "host_store64" {
        x64_mov_rm(a, true, RCX, RSP, 16);
        x64_mov_rm(a, true, RAX, RSP, 8);
        x64_mov_mr(a, name == "host_store64", RCX, 0, RAX);
        host_return(a, 2, false);
    } else if name == "host_swap32" || name == "host_add32" {
        x64_mov_rm(a, true, RCX, RSP, 16);
        x64_mov_rm(a, true, RAX, RSP, 8);
        if name == "host_swap32" { a.code.append([0x87,0x01]); } // xchg [rcx],eax
        else { a.code.append([0xf0,0x0f,0xc1,0x01]); } // lock xadd [rcx],eax
        x64_mov_rr(a, false, RAX, RAX);
        host_return(a, 2, true);
    } else if name == "host_cas32" {
        x64_mov_rm(a, true, RCX, RSP, 24);
        x64_mov_rm(a, true, RAX, RSP, 16);
        x64_mov_rm(a, true, RDX, RSP, 8);
        a.code.append([0xf0,0x0f,0xb1,0x11]); // lock cmpxchg [rcx],edx
        x64_mov_rr(a, false, RAX, RAX);
        host_return(a, 3, true);
    } else { return false; }
    return true;
}

// Bind only named imports of the compiler's own trusted support module.
// ptrs selects which Linux syscall arguments are offsets into private memory.
fn process_syscall(a: X64Asm&, number: u32, argc: i32, ptrs: u32) {
    let regs: u8[6] = [RDI, RSI, RDX, R10, R8, R9];
    for i in argc {
        x64_mov_rm(a, true, regs[i], RSP, (argc - (i as i32)) * 8);
        if ((ptrs >> (i as u32)) & 1) != 0 { x64_add_rr(a, true, regs[i], R12); }
    }
    if number == 44 || number == 45 {
        // wt_send and wt_recv checked the entire payload with guest_check.
        // Keep sockaddr and socklen in support memory, and translate only
        // the data pointer to the trusted runner's linear memory.
        x64_mov_rm(a, true, RAX, R15, SAVED_BASE);
        x64_add_rr(a, true, RSI, RAX);
        if number == 44 {
            // Linux requires a null destination for a connected TCP send.
            x64_test_rr(a, true, R9, R9);
            let addressed = x64_new_label(a);
            x64_jcc(a, CC_NE, addressed);
            x64_xor_rr(a, false, R8, R8);
            x64_bind(a, addressed);
        }
    }
    x64_mov_ri32(a, RAX, number);
    x64_syscall(a);
    host_return(a, argc, true);
}

fn process_guest_access(a: X64Asm&, name: const u8[:], fail: i64, guest_free_r13: bool = false) {
    let read = name == "read_guest_stdin";
    let check = name == "guest_check" || read;
    x64_mov_rm(a, true, RDI, RSP, if check { 16 } else { 24 });
    x64_mov_rm(a, true, RCX, RSP, 8);
    if guest_free_r13 {
        x64_mov_rm(a, true, RDX, R15, SAVED_CTX);
        x64_mov_rm(a, true, RDX, RDX, a.mem0_len_slot);
    } else {
        x64_mov_rm(a, true, RDX, R15, SAVED_SIZE);
    }
    x64_mov_rr(a, true, RAX, RDI);
    x64_add_rr(a, true, RAX, RCX);
    x64_jcc(a, CC_B, fail);
    x64_cmp_rr(a, true, RAX, RDX);
    x64_jcc(a, CC_A, fail);
    if read {
        // Read directly into the checked range. The private support page
        // cannot hold both a full 64 KiB input chunk and its own stack.
        x64_mov_rm(a, true, RSI, R15, SAVED_BASE);
        x64_add_rr(a, true, RSI, RDI);
        x64_mov_rr(a, true, RDX, RCX);
        x64_xor_rr(a, false, RDI, RDI);
        x64_xor_rr(a, false, RAX, RAX);
        x64_syscall(a);
    } else if !check {
        x64_mov_rm(a, true, RDX, R15, SAVED_BASE);
        x64_add_rr(a, true, RDI, RDX);
        x64_mov_rm(a, true, RSI, RSP, 16);
        host_range(a, RSI, RCX, fail);
        x64_add_rr(a, true, RSI, R12);
        if name == "guest_copy" {
            x64_mov_rr(a, true, RDX, RSI);
            x64_mov_rr(a, true, RSI, RDI);
            x64_mov_rr(a, true, RDI, RDX);
        }
        a.code.push(0xf3); a.code.push(0xa4); // rep movsb
    }
    host_return(a, if check { 2 } else { 3 }, read);
}

// Switch back to the guest for its goose.reserve callback. It may grow
// memory, so check the returned offset against the new bound before copying.
fn process_append(a: X64Asm&, reserve: i64, wide: bool, fail: i64, external: bool, guest_free_r13: bool = false) {
    if reserve < 0 { x64_jmp(a, fail); return; }
    x64_mov_rm(a, true, RSI, RSP, 16);
    x64_mov_rm(a, true, RCX, RSP, 8);
    if !external { host_range(a, RSI, RCX, fail); }
    x64_mov_rm(a, true, RDX, R15, SAVED_CTX);
    x64_mov_rm(a, true, RAX, RDX, RESERVING);
    x64_test_rr(a, true, RAX, RAX);
    x64_jcc(a, CC_NE, fail);
    x64_mov_ri32(a, RAX, 1);
    x64_mov_mr(a, true, RDX, RESERVING, RAX);
    x64_mov_rm(a, wide, RAX, RSP, 24);
    x64_push(a, R15);
    x64_push(a, RAX);
    x64_push(a, RCX);
    x64_mov_rm(a, true, R12, R15, SAVED_BASE);
    if guest_free_r13 { x64_mov_rm(a, true, R13, RDX, a.mem0_len_slot); }
    else { x64_mov_rm(a, true, R13, R15, SAVED_SIZE); }
    saved_globals(a, R14);
    x64_mov_rr(a, true, R15, RDX);
    x64_call(a, reserve);
    x64_pop(a, RDI);
    if !wide { x64_mov_rr(a, false, RDI, RDI); }
    x64_xor_rr(a, false, RAX, RAX);
    x64_mov_mr(a, true, R15, RESERVING, RAX);
    if guest_free_r13 { x64_mov_rm(a, true, R13, R15, a.mem0_len_slot); }
    x64_pop(a, R15);
    if !guest_free_r13 { x64_mov_mr(a, true, R15, SAVED_SIZE, R13); }
    x64_mov_rm(a, true, RCX, RSP, 8);
    host_range(a, RDI, RCX, fail);
    x64_add_rr(a, true, RDI, R12);
    x64_mov_rr(a, true, R14, R15);
    x64_add_ri(a, true, R14, 128);
    x64_mov_rr(a, true, R12, R15);
    x64_sub_ri(a, true, R12, 65536);
    x64_mov_ri32(a, R13, 65536);
    x64_mov_rm(a, true, RSI, RSP, 16);
    if !external { x64_add_rr(a, true, RSI, R12); }
    a.code.push(0xf3); a.code.push(0xa4);
    host_return(a, 3, false);
}

// Reserves size bytes in a region-backed guest u8[>..] control via goose.reserve and returns the native destination address, or 0 if unsupported.
fn process_reserve_guest(a: X64Asm&, reserve: i64, wide: bool, fail: i64, guest_free_r13: bool = false) {
    if reserve < 0 || !wide || a.platform_call >= 0 || a.windows_abi {
        x64_xor_rr(a, false, RAX, RAX);
        host_return(a, 2, true);
        return;
    }
    let fallback = x64_new_label(a);
    x64_mov_rm(a, true, RAX, RSP, 16); // control
    if guest_free_r13 {
        x64_mov_rm(a, true, RDX, R15, SAVED_CTX);
        x64_mov_rm(a, true, RDX, RDX, a.mem0_len_slot);
    } else {
        x64_mov_rm(a, true, RDX, R15, SAVED_SIZE);
    }
    x64_lea_disp(a, RDI, RAX, 48);
    x64_cmp_rr(a, true, RDI, RAX);
    x64_jcc(a, CC_B, fallback);
    x64_cmp_rr(a, true, RDI, RDX);
    x64_jcc(a, CC_A, fallback);
    x64_mov_rm(a, true, RDI, R15, SAVED_BASE);
    x64_add_rr(a, true, RDI, RAX);
    x64_mov_rm(a, true, RDI, RDI, 40);
    x64_test_rr(a, true, RDI, RDI);
    x64_jcc(a, CC_NE, fallback);
    x64_mov_rm(a, true, RCX, RSP, 8);
    x64_mov_rm(a, true, RDX, R15, SAVED_CTX);
    x64_mov_rm(a, true, RDI, RDX, RESERVING);
    x64_test_rr(a, true, RDI, RDI);
    x64_jcc(a, CC_NE, fail);
    x64_mov_ri32(a, RDI, 1);
    x64_mov_mr(a, true, RDX, RESERVING, RDI);
    x64_push(a, R15);
    x64_push(a, RAX);
    x64_push(a, RCX);
    x64_mov_rm(a, true, R12, R15, SAVED_BASE);
    if guest_free_r13 { x64_mov_rm(a, true, R13, RDX, a.mem0_len_slot); }
    else { x64_mov_rm(a, true, R13, R15, SAVED_SIZE); }
    saved_globals(a, R14);
    x64_mov_rr(a, true, R15, RDX);
    x64_call(a, reserve);
    x64_pop(a, RDI);
    x64_xor_rr(a, false, RAX, RAX);
    x64_mov_mr(a, true, R15, RESERVING, RAX);
    if guest_free_r13 { x64_mov_rm(a, true, R13, R15, a.mem0_len_slot); }
    x64_pop(a, R15);
    if !guest_free_r13 { x64_mov_mr(a, true, R15, SAVED_SIZE, R13); }
    x64_mov_rm(a, true, RCX, RSP, 8);
    host_range(a, RDI, RCX, fail);
    x64_mov_rr(a, true, RAX, RDI);
    x64_add_rr(a, true, RAX, R12);
    x64_mov_rr(a, true, R14, R15);
    x64_add_ri(a, true, R14, 128);
    x64_mov_rr(a, true, R12, R15);
    x64_sub_ri(a, true, R12, 65536);
    x64_mov_ri32(a, R13, 65536);
    host_return(a, 2, true);
    x64_bind(a, fallback);
    x64_xor_rr(a, false, RAX, RAX);
    host_return(a, 2, true);
}

// After a copy of the command context: the thread must neither use the file buffer of its parent nor leave one behind.
fn no_kept_buffer(a: X64Asm&) {
    x64_sub_ri(a,true,RCX,1); // it was 0
    x64_mov_mr(a,true,RDI,FILE_BUFFER-CTX_BYTES,RCX);
}

// Copies the command context into the control page for a thread that the platform starts. Returns the function to start it
// with. That is a C function of the control page in RDI, and it never returns.
fn view_worker_entry(a: X64Asm&, entry: i64) {
    let start = x64_new_label(a);
    let done = x64_new_label(a);
    x64_mov_rm(a,true,RDI,RSP,8);
    x64_add_ri(a,true,RDI,THREAD_CONTEXT);
    x64_mov_rm(a,true,RSI,R15,SAVED_CTX);
    x64_mov_ri32(a,RCX,CTX_BYTES as u32);
    a.code.append([0xf3,0xa4]); // rep movsb
    no_kept_buffer(a);
    x64_lea_rip(a,RAX,0,start);
    x64_jmp(a,done);
    x64_bind(a,start);
    x64_alu_ri(a,true,4,RSP,-16);
    x64_lea_disp(a,RAX,RDI,THREAD_CONTEXT);
    x64_push(a,RAX);
    x64_push(a,RDI);
    x64_jmp(a,entry);
    x64_bind(a,done);
    host_return(a,1,true);
}

// Imported only by the private Linux host support module. The child
// enters a fresh instance, never the caller's Goose stack or allocator.
fn view_clone_thread(a: X64Asm&, entry: i64, copy_context: bool = true) {
    let parent = x64_new_label(a);
    x64_mov_rm(a,true,RDX,RSP,16);
    x64_mov_rr(a,true,R10,RDX);
    x64_mov_rm(a,true,RSI,RSP,8);
    x64_sub_ri(a,true,RSI,16);
    x64_mov_mr(a,true,RSI,0,RDX);
    if copy_context {
        // Snapshot the command context before the parent can modify it.
        x64_mov_rr(a,true,R8,RSI);
        x64_lea_disp(a,RDI,RDX,128);
        x64_mov_mr(a,true,R8,8,RDI);
        x64_mov_rm(a,true,RSI,R15,SAVED_CTX);
        x64_mov_ri32(a,RCX,CTX_BYTES as u32);
        a.code.append([0xf3,0xa4]);
        no_kept_buffer(a);
        x64_mov_rr(a,true,RSI,R8);
    } else { x64_xor_rr(a,false,R8,R8); }
    // CLONE_VM | FS | FILES | SIGHAND | THREAD | SYSVSEM |
    // PARENT_SETTID | CHILD_CLEARTID
    x64_mov_ri32(a,RDI,0x350f00);
    if !copy_context {
        let ready = x64_new_label(a);
        x64_cmp_mi8(a,true,RDX,80,0);
        x64_jcc(a,CC_E,ready);
        // A fault worker shares the Store mappings and join word, but
        // owns its signal dispositions. No exit signal is requested.
        x64_mov_ri32(a,RDI,0x300100);
        x64_bind(a,ready);
    }
    x64_mov_ri32(a,RAX,56);
    x64_syscall(a);
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_NE,parent);
    x64_jmp(a,entry);
    x64_bind(a,parent);
    host_return(a,2,true);
}

// A scoped transfer, unlike view_clone_thread, has exactly one runnable
// owner of the command stack. The parent waits on a private mapping while
// the worker runs Goose, including the linker and host callbacks. The
// kernel clears the join word after the worker stops using the stack.
// Only the private Linux launcher can supply the scratch mapping. No
// machine pointer is accepted from, or returned to, the hosted module.
fn view_owner(a: X64Asm&) {
    let finish = x64_new_label(a);
    let refused = x64_new_label(a);
    let spawned = x64_new_label(a);
    let child = x64_new_label(a);
    let wait = x64_new_label(a);
    let joined = x64_new_label(a);
    let restore = x64_new_label(a);
    let saved = [RSP,RBP,RBX,R12,R13,R14,R15];
    x64_mov_rm(a,true,R9,R15,SAVED_CTX);
    x64_mov_rm(a,true,RDX,RSP,8);
    x64_test_rr(a,true,RDX,RDX);
    x64_jcc(a,CC_E,finish);
    x64_cmp_mi8(a,true,R9,OWNER_CONTROL,0);
    x64_jcc(a,CC_NE,refused);
    x64_mov_mr(a,true,R9,OWNER_CONTROL,RDX);
    x64_mov_rr(a,true,R10,RDX);
    x64_mov_rr(a,true,RSI,RSP);
    x64_lea_disp(a,RSP,RDX,65536);
    x64_mov_ri32(a,RDI,0x350f00); // same clone and join flags as view_clone_thread
    x64_mov_ri32(a,RAX,56);
    x64_syscall(a);
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_E,child);
    x64_jcc(a,CC_G,spawned);
    x64_mov_rr(a,true,RSP,RSI);
    x64_mov_mi32(a,true,R9,OWNER_CONTROL,0);
    x64_bind(a,refused);
    x64_xor_rr(a,false,RAX,RAX);
    host_return(a,1,true);

    x64_bind(a,child);
    x64_mov_ri32(a,RAX,1);
    host_return(a,1,true);

    x64_bind(a,spawned);
    x64_mov_rr(a,true,RDI,RDX);
    x64_xor_rr(a,false,RSI,RSI); // FUTEX_WAIT
    x64_xor_rr(a,false,R10,R10);
    x64_bind(a,wait);
    x64_mov_rm(a,false,RDX,RDI,0);
    x64_test_rr(a,false,RDX,RDX);
    x64_jcc(a,CC_E,joined);
    x64_mov_ri32(a,RAX,202);
    x64_syscall(a);
    x64_jmp(a,wait);
    x64_bind(a,joined);
    // The only valid return site is the worker's matching finish call.
    // If it exited early there is no longer a command stack to resume.
    x64_cmp_mi8(a,true,RDI,8,1);
    x64_jcc(a,CC_E,restore);
    x64_mov_ri32(a,RDI,1);
    x64_mov_ri32(a,RAX,231); // exit_group
    x64_syscall(a);
    x64_ud2(a);
    x64_bind(a,restore);
    x64_mov_mi32(a,true,R9,OWNER_CONTROL,0);
    for reg,i in saved { x64_mov_rm(a,true,reg,RDI,16+8*(i as i32)); }
    x64_mov_rr(a,true,RAX,RDI);
    host_return(a,1,true);

    x64_bind(a,finish);
    x64_mov_rm(a,true,RDX,R9,OWNER_CONTROL);
    x64_test_rr(a,true,RDX,RDX);
    x64_jcc(a,CC_E,refused);
    for reg,i in saved { x64_mov_mr(a,true,RDX,16+8*(i as i32),reg); }
    x64_mov_mi32(a,true,RDX,8,1);
    x64_xor_rr(a,false,RDI,RDI);
    x64_mov_ri32(a,RAX,60); // exit this worker
    x64_syscall(a);
    x64_ud2(a);
}

// Linux x86-64 kernel signal ABI. Only run in a single-segment child
// with a private signal table. The signal stack lives above the control
// page and guard, well below the worker's own stack. Never call into
// Goose or unwind through a damaged guest stack from the handler.
fn store_fault_handler(a: X64Asm&, done: i64) {
    let handler = x64_new_label(a);
    let restore = x64_new_label(a);
    let ready = x64_new_label(a);
    x64_cmp_mi8(a,true,RBX,80,0);
    x64_jcc(a,CC_E,ready);
    x64_lea_disp(a,RAX,RBX,8192);
    x64_mov_mr(a,true,RBX,128,RAX);
    x64_mov_mi32(a,true,RBX,144,131072);
    x64_lea_disp(a,RDI,RBX,128);
    x64_xor_rr(a,false,RSI,RSI);
    x64_mov_ri32(a,RAX,131); // sigaltstack
    x64_syscall(a);
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_NE,done);
    x64_lea_rip(a,RAX,0,handler);
    x64_mov_mr(a,true,RBX,160,RAX);
    x64_mov_mi32(a,true,RBX,168,0x0c000004); // ONSTACK | RESTORER | SIGINFO
    x64_lea_rip(a,RAX,0,restore);
    x64_mov_mr(a,true,RBX,176,RAX);
    x64_mov_mi32(a,true,RBX,184,-1);
    for sig in [4,7,8,11] {
        x64_mov_ri32(a,RDI,sig as u32);
        x64_lea_disp(a,RSI,RBX,160);
        x64_xor_rr(a,false,RDX,RDX);
        x64_mov_ri32(a,R10,8);
        x64_mov_ri32(a,RAX,13); // rt_sigaction
        x64_syscall(a);
        x64_test_rr(a,true,RAX,RAX);
        x64_jcc(a,CC_NE,done);
    }
    x64_mov_mi32(a,true,RBX,192,0x4c8);
    x64_mov_ri32(a,RDI,1); // unblock just these four faults
    x64_lea_disp(a,RSI,RBX,192);
    x64_xor_rr(a,false,RDX,RDX);
    x64_mov_ri32(a,R10,8);
    x64_mov_ri32(a,RAX,14);
    x64_syscall(a);
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_NE,done);
    x64_jmp(a,ready);

    x64_bind(a,restore);
    x64_mov_ri32(a,RAX,15);
    x64_syscall(a);
    x64_ud2(a);
    x64_bind(a,handler);
    // Externally delivered signals are not Wasm exceptions.
    x64_cmp_mi8(a,false,RSI,8,0);
    x64_jcc(a,CC_LE,done);
    x64_mov_rm(a,true,RBX,RDX,16); // uc_stack.ss_sp
    x64_mov_rr(a,true,RAX,RSP);
    x64_sub_rr(a,true,RAX,RBX);
    x64_cmp_ri(a,true,RAX,131072);
    x64_jcc(a,CC_AE,done); // require delivery on the alternate stack
    x64_sub_ri(a,true,RBX,8192);
    x64_mov_rm(a,true,R8,RBX,24);
    // The failed call cannot resume. Reuse its callback payload slots.
    x64_mov_mr(a,true,R8,264,RDI);
    x64_mov_rm(a,true,RAX,RSI,16); // si_addr
    x64_mov_mr(a,true,R8,272,RAX);
    x64_mov_rm(a,true,RAX,RDX,160); // REG_RSP
    x64_mov_mr(a,true,R8,280,RAX);
    x64_mov_rm(a,true,RAX,RDX,168); // REG_RIP
    x64_mov_mr(a,true,R8,344,RAX);
    x64_mov_mi32(a,true,RBX,8,0x7fff0007);
    x64_jmp(a,done);
    x64_bind(a,ready);
}

// A scoped Store worker enters just one native stack segment. It has no
// Goose allocator or host callbacks. The owner joins before reading the
// result or servicing a parked call. The private control page carries
// the mask, State address and resume flag at offsets 16, 24 and 32.
fn store_clone_thread(a: X64Asm&) {
    let child = x64_new_label(a);
    let enter = x64_new_label(a);
    let done = x64_new_label(a);
    view_clone_thread(a,child,false);
    x64_bind(a,child);
    x64_pop(a,RBX);
    x64_add_ri(a,true,RSP,8);
    x64_mov_ri32(a,RAX,186); // gettid
    x64_syscall(a);
    x64_mov_rm(a,true,RDX,RBX,40);
    x64_cmp_rr(a,true,RAX,RDX);
    x64_jcc(a,CC_E,done);
    store_fault_handler(a,done);
    let run = x64_new_label(a);
    x64_mov_rm(a,false,RAX,RBX,16);
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_E,run); // unkeyed fault worker
    x64_xor_rr(a,false,RCX,RCX);
    x64_xor_rr(a,false,RDX,RDX);
    a.code.append([0x0f,0x01,0xef,0x0f,0xae,0xe8]); // wrpkru, lfence
    a.code.append([0x0f,0x01,0xee]); // rdpkru
    x64_mov_rm(a,false,RDX,RBX,16);
    x64_cmp_rr(a,false,RAX,RDX);
    x64_jcc(a,CC_NE,done);
    x64_bind(a,run);
    x64_mov_rm(a,true,RDI,RBX,24);
    x64_mov_rm(a,true,RSI,RBX,32);
    x64_push(a,RDI);
    x64_push(a,RSI);
    x64_call(a,enter);
    x64_pop(a,RAX);
    x64_mov_mr(a,true,RBX,8,RAX);
    x64_bind(a,done);
    x64_xor_rr(a,false,RDI,RDI);
    x64_mov_ri32(a,RAX,60); // exit this worker, discarding its PKRU
    x64_syscall(a);
    x64_ud2(a);
    x64_bind(a,enter);
    store_enter(a,true);
}

// Do not let exit or a guest trap in a worker terminate its siblings.
// The result stays at -1 until the thread entrypoint returns normally.
fn view_thread_exit(a: X64Asm&, normal: i64) -> i64 {
    let label = x64_new_label(a);
    x64_bind(a,label);
    if a.platform_call >= 0 {
        x64_mov_ri32(a,RAX,PLATFORM_THREAD_EXIT);
        x64_syscall(a);
        x64_jmp(a,normal);
        return label;
    }
    x64_mov_ri32(a,RAX,186);
    x64_syscall(a);
    x64_mov_rr(a,true,RSI,RAX);
    x64_mov_ri32(a,RAX,39);
    x64_syscall(a);
    x64_cmp_rr(a,true,RAX,RSI);
    x64_jcc(a,CC_E,normal);
    x64_mov_ri32(a,RAX,60);
    x64_syscall(a);
    x64_ud2(a);
    return label;
}

// A handler may run on any host thread, including during a syscall.
// Use only fixed, process-lifetime storage and raw Linux syscalls here.
// The ordinary dispatcher drains the nonblocking eventfd and runs Goose.
fn process_signal_address(a: X64Asm&) {
    if !a.signal_state {
        x64_xor_rr(a,false,RAX,RAX);
        host_return(a,1,true);
        return;
    }
    let handler = x64_new_label(a);
    let restore = x64_new_label(a);
    let get_handler = x64_new_label(a);
    let get_restore = x64_new_label(a);
    let retry = x64_new_label(a);
    let done = x64_new_label(a);
    x64_mov_rm(a,true,RAX,RSP,8);
    x64_cmp_ri(a,true,RAX,1);
    x64_jcc(a,CC_E,get_handler);
    x64_cmp_ri(a,true,RAX,2);
    x64_jcc(a,CC_E,get_restore);
    x64_lea_rip(a,RAX,3,0);
    host_return(a,1,true);
    x64_bind(a,get_handler);
    x64_lea_rip(a,RAX,0,handler);
    host_return(a,1,true);
    x64_bind(a,get_restore);
    x64_lea_rip(a,RAX,0,restore);
    host_return(a,1,true);

    x64_bind(a,handler);
    x64_lea_rip(a,R8,3,0);
    // Acquire a transient reference before loading fd+1. Teardown
    // unpublishes the descriptor and waits for these references.
    a.code.append([0xf0,0x49,0xff,0x40,0x08]); // lock inc qword [r8+8]
    x64_mov_rm(a,true,RDI,R8,0);
    x64_test_rr(a,true,RDI,RDI);
    x64_jcc(a,CC_E,done);
    x64_sub_ri(a,true,RDI,1);
    x64_lea_disp(a,RSI,R8,16);
    x64_mov_ri32(a,RDX,8);
    x64_bind(a,retry);
    x64_mov_ri32(a,RAX,1); // write(eventfd, &one, sizeof(one))
    x64_syscall(a);
    x64_cmp_ri(a,true,RAX,-4);
    x64_jcc(a,CC_E,retry);
    x64_bind(a,done);
    a.code.append([0xf0,0x49,0xff,0x48,0x08]); // lock dec qword [r8+8]
    x64_ret(a);
    x64_bind(a,restore);
    x64_mov_ri32(a,RAX,15); // rt_sigreturn
    x64_syscall(a);
    x64_ud2(a);
}

// One worker of stat_names. R8 holds the table; nothing here uses the stack.
fn stat_loop(a: X64Asm&) {
    let next = x64_new_label(a);
    let done = x64_new_label(a);
    x64_bind(a, next);
    x64_mov_ri32(a, RAX, 1);
    a.code.append([0xf0,0x49,0x0f,0xc1,0x00]); // lock xadd [r8],rax
    x64_mov_rm(a, true, RCX, R8, 8);
    x64_cmp_rr(a, true, RAX, RCX);
    x64_jcc(a, CC_AE, done);
    x64_mov_rm(a, true, RDI, R8, 16);
    x64_mov_rm(a, true, RSI, R8, 32);
    a.code.append([0x48,0x8b,0x34,0xc6]); // mov rsi,[rsi+rax*8]
    a.code.append([0x48,0x69,0xd0,0x90,0,0,0]); // imul rdx,rax,144
    x64_mov_rm(a, true, RCX, R8, 40);
    x64_add_rr(a, true, RDX, RCX);
    x64_xor_rr(a, false, R10, R10);
    x64_mov_ri32(a, RAX, 262); // newfstatat
    x64_syscall(a);
    x64_mov_mr(a, true, RDX, 136, RAX); // a spare word of struct stat
    x64_jmp(a, next);
    x64_bind(a, done);
}

// Blocks the signals whose mask is at one place of the table and saves those
// that were blocked before at another.
fn stat_signals(a: X64Asm&, mask: i32, before: i32) {
    x64_mov_ri32(a, RDI, 2); // SIG_SETMASK
    x64_lea_disp(a, RSI, R8, mask);
    x64_lea_disp(a, RDX, R8, before);
    x64_mov_ri32(a, R10, 8);
    x64_mov_ri32(a, RAX, 14); // rt_sigprocmask
    x64_syscall(a);
}

// stat_names(table, helpers): asks for many files from several threads. The
// table is { next index, count, directory, helpers done, names, struct stats,
// helpers started, all signals, signal mask }. The threads end before this returns and leave alone the
// stack, which they share.
fn stat_names(a: X64Asm&) {
    let spawn = x64_new_label(a);
    let spawned = x64_new_label(a);
    let child = x64_new_label(a);
    let wait = x64_new_label(a);
    let joined = x64_new_label(a);
    x64_mov_rm(a, true, R8, RSP, 16);
    x64_mov_rm(a, true, R9, RSP, 8);
    // A handler that runs in a helper would write to the shared stack.
    stat_signals(a, 56, 64);
    x64_bind(a, spawn);
    x64_mov_rm(a, true, RAX, R8, 48);
    x64_cmp_rr(a, true, RAX, R9);
    x64_jcc(a, CC_AE, spawned);
    x64_mov_ri32(a, RDI, 0x50f00); // CLONE_VM | FS | FILES | SIGHAND | THREAD | SYSVSEM
    x64_xor_rr(a, false, RSI, RSI);
    x64_xor_rr(a, false, RDX, RDX);
    x64_xor_rr(a, false, R10, R10);
    x64_mov_ri32(a, RAX, 56);
    x64_syscall(a);
    x64_test_rr(a, true, RAX, RAX);
    x64_jcc(a, CC_E, child);
    x64_jcc(a, CC_L, spawned);
    x64_mov_rm(a, true, RAX, R8, 48);
    x64_add_ri(a, true, RAX, 1);
    x64_mov_mr(a, true, R8, 48, RAX);
    x64_jmp(a, spawn);

    x64_bind(a, child);
    stat_loop(a);
    x64_mov_ri32(a, RAX, 1);
    a.code.append([0xf0,0x49,0x0f,0xc1,0x40,0x18]); // lock xadd [r8+24],rax
    x64_lea_disp(a, RDI, R8, 24);
    x64_mov_ri32(a, RSI, 129); // FUTEX_WAKE | FUTEX_PRIVATE_FLAG
    x64_mov_ri32(a, RDX, 1);
    x64_mov_ri32(a, RAX, 202);
    x64_syscall(a);
    x64_xor_rr(a, false, RDI, RDI);
    x64_mov_ri32(a, RAX, 60);
    x64_syscall(a);

    x64_bind(a, spawned);
    stat_signals(a, 64, 56);
    stat_loop(a);
    x64_bind(a, wait);
    x64_mov_rm(a, true, RDX, R8, 24);
    x64_mov_rm(a, true, RAX, R8, 48);
    x64_cmp_rr(a, true, RAX, RDX);
    x64_jcc(a, CC_E, joined);
    x64_lea_disp(a, RDI, R8, 24);
    x64_mov_ri32(a, RSI, 128); // FUTEX_WAIT | FUTEX_PRIVATE_FLAG
    x64_xor_rr(a, false, R10, R10);
    x64_mov_ri32(a, RAX, 202);
    x64_syscall(a);
    x64_jmp(a, wait);
    x64_bind(a, joined);
    host_return(a, 2, false);
}

// Bindings of support/snapshot.goose.
fn snapshot_primitive(a: X64Asm&, name: const u8[:], standalone: bool, guest_free_r13: bool = false) -> bool {
    if name == "guest_size" || name == "guest_globals" {
        if name == "guest_size" {
            if guest_free_r13 {
                x64_mov_rm(a, true, RAX, R15, SAVED_CTX);
                x64_mov_rm(a, true, RAX, RAX, a.mem0_len_slot);
            } else { x64_mov_rm(a, true, RAX, R15, SAVED_SIZE); }
        } else { saved_globals(a, RAX); }
        host_return(a, 0, true);
    } else if name == "guest_resize" {
        x64_mov_rm(a, true, RAX, RSP, 8);
        if guest_free_r13 {
            x64_mov_rm(a, true, RDX, R15, SAVED_CTX);
            x64_mov_mr(a, true, RDX, a.mem0_len_slot, RAX);
        } else { x64_mov_mr(a, true, R15, SAVED_SIZE, RAX); }
        host_return(a, 1, false);
    } else if name == "guest_pages" || name == "fork_state" {
        x64_mov_rm(a, true, RAX, R15, SAVED_CTX); // the page count is its first word
        if name == "fork_state" { x64_add_ri(a, true, RAX, FORK_STATE); }
        host_return(a, 0, true);
    } else if name == "find_word" {
        // The address of the first word from start to end that is less than size above low, or end.
        let next = x64_new_label(a);
        let done = x64_new_label(a);
        x64_mov_rm(a, true, RAX, RSP, 32);
        x64_mov_rm(a, true, RCX, RSP, 24);
        x64_mov_rm(a, true, RDX, RSP, 16);
        x64_mov_rm(a, true, RSI, RSP, 8);
        x64_bind(a, next);
        x64_cmp_rr(a, true, RAX, RCX);
        x64_jcc(a, CC_AE, done);
        x64_mov_rm(a, true, RDI, RAX, 0);
        x64_sub_rr(a, true, RDI, RDX);
        x64_add_ri(a, true, RAX, 8);
        x64_cmp_rr(a, true, RDI, RSI);
        x64_jcc(a, CC_AE, next);
        x64_sub_ri(a, true, RAX, 8);
        x64_bind(a, done);
        host_return(a, 4, true);
    } else if name == "guest_region_meta" || name == "guest_region_count" {
        x64_mov_ri64(a, RAX, (if name == "guest_region_meta" { a.region_meta } else { a.region_count }) as u64);
        host_return(a, 0, true);
    } else if name == "guest_globals_size" {
        x64_lea_rip(a, RAX, 2, a.snapshot_slot + 16);
        x64_mov_rm(a, true, RAX, RAX, 0);
        host_return(a, 0, true);
    } else if name == "huge_pages" {
        x64_mov_ri32(a, RAX, if x64_huge_pages { 1 } else { 0 });
        host_return(a, 0, true);
    } else if name == "snapshot_slot" {
        x64_lea_rip(a, RAX, 2, a.snapshot_slot);
        host_return(a, 0, true);
    }
    else if name == "root_cache" || name == "file_buffer" {
        if standalone {
            x64_mov_rm(a, true, RAX, R15, SAVED_CTX);
            x64_add_ri(a, true, RAX, if name == "root_cache" { ROOT_GRANT } else { FILE_BUFFER });
        } else { x64_xor_rr(a, false, RAX, RAX); }
        host_return(a, 0, true);
    }
    else if name == "output_left" {
        x64_mov_rm(a, true, RDX, R15, SAVED_CTX);
        x64_mov_rm(a, true, RAX, RDX, OUTPUT_LIMIT);
        x64_mov_rm(a, true, RCX, RDX, FILE_WRITTEN);
        x64_sub_rr(a, true, RAX, RCX);
        host_return(a, 0, true);
    } else if name == "send_buffer" {
        x64_mov_rm(a, true, RDI, RSP, 24);
        x64_mov_rm(a, true, RSI, RSP, 16);
        x64_mov_rm(a, true, RDX, RSP, 8);
        x64_mov_ri32(a, R10, 0x4000); // MSG_NOSIGNAL
        x64_xor_rr(a, false, R8, R8);
        x64_xor_rr(a, false, R9, R9);
        x64_mov_ri32(a, RAX, 44); // sendto
        x64_syscall(a);
        host_return(a, 3, true);
    }
    else if name == "stat_names" { stat_names(a); }
    else if name == "sys_map" { process_syscall(a, 9, 6, 0); }
    else if name == "sys_sendfile" { process_syscall(a, 40, 4, 0); }
    else if name == "sys_madvise" { process_syscall(a, 28, 3, 0); }
    else if name == "sys_mincore" { process_syscall(a, 27, 3, 4); }
    else if name == "sys_close_range" { process_syscall(a, 436, 3, 0); }
    else if name == "sys_poll_children" { process_syscall(a, 7, 3, 1); }
    else if name == "sys_memfd" { process_syscall(a, 319, 2, 1); }
    else if name == "sys_truncate" { process_syscall(a, 77, 2, 0); }
    else if name == "sys_preadv" { process_syscall(a, 295, 4, 2); }
    else if name == "sys_dup3" { process_syscall(a, 292, 3, 0); }
    else { return false; }
    return true;
}

fn process_primitive(a: X64Asm&, name: const u8[:], reserve: i64, wide: bool, fail: i64, thread: i64 = -1, standalone: bool = false, guest_free_r13: bool = false) {
    if snapshot_primitive(a, name, standalone, guest_free_r13) { return; }
    if name == "guest_append" || name == "append_buffer" { process_append(a, reserve, wide, fail, name == "append_buffer", guest_free_r13); }
    else if name == "reserve_guest" { process_reserve_guest(a, reserve, wide, fail, guest_free_r13); }
    else if name == "guest_copy" || name == "guest_store" || name == "guest_check" || name == "read_guest_stdin" { process_guest_access(a, name, fail, guest_free_r13); }
    else if name == "host_tls_call" { x64_host_tls(a,fail); }
    else if name == "host_tool_call" && a.platform_call >= 0 { process_syscall(a,0x10003,2,0); }
    else if name == "host_tls_address" || (name == "host_tool_address" && a.platform_call >= 0) {
        x64_mov_rm(a,true,RAX,R15,SAVED_BASE);
        x64_mov_rm(a,true,RCX,RSP,8);
        x64_add_rr(a,true,RAX,RCX);
        host_return(a,1,true);
    }
    else if name == "store_cpu_mask" { store_cpu(a); }
    else if name == "store_sha256_ready" { store_sha256_ready(a, standalone); }
    else if name == "store_sha256_ni" { store_sha256_ni(a); }
    else if name == "store_watch" { store_watch(a); }
    else if name == "store_switch" { store_enter(a,true); }
    else if name == "view_owner" {
        if standalone { view_owner(a); }
        else { x64_xor_rr(a,false,RAX,RAX); host_return(a,1,true); }
    }
    else if name == "store_clone" { store_clone_thread(a); }
    else if name == "store_get_desc" { store_describe(a); }
    else if name == "store_read_pkru" {
        x64_xor_rr(a,false,RCX,RCX);
        a.code.append([0x0f,0x01,0xee]); // rdpkru
        host_return(a,0,true);
    }
    else if name == "store_write_pkru" {
        x64_mov_rm(a,false,RAX,RSP,8);
        x64_xor_rr(a,false,RCX,RCX);
        x64_xor_rr(a,false,RDX,RDX);
        a.code.append([0x0f,0x01,0xef,0x0f,0xae,0xe8]); // wrpkru, lfence
        host_return(a,1,false);
    }
    else if name == "store_pkey_protect" { process_syscall(a,329,4,0); }
    else if name == "store_pkey_alloc" { process_syscall(a,330,2,0); }
    else if name == "store_pkey_free" { process_syscall(a,331,1,0); }
    else if name == "store_pku" { store_pku(a); }
    else if name == "store_remap" { process_syscall(a,25,5,0); }
    else if name == "store_exchange_byte" {
        x64_mov_rm(a,true,RDI,RSP,16);
        x64_mov_rm(a,true,RAX,RSP,8);
        a.code.append([0x86,0x07,0x0f,0xb6,0xc0]); // xchg [rdi],al / movzx eax,al
        host_return(a,2,true);
    }
    else if name == "store_advise" { process_syscall(a,28,3,0); }
    else if name == "tool_timer" && a.platform_call >= 0 { process_syscall(a,0x10004,2,0); }
    else if name == "store_protect" { process_syscall(a,10,3,0); }
    else if name == "store_address" {
        x64_mov_rm(a,true,RAX,R15,SAVED_BASE);
        x64_mov_rm(a,true,RCX,RSP,8);
        x64_add_rr(a,true,RAX,RCX);
        host_return(a,1,true);
    } else if name == "store_copy" {
        x64_mov_rm(a,true,RDI,RSP,24);
        x64_mov_rm(a,true,RSI,RSP,16);
        x64_mov_rm(a,true,RCX,RSP,8);
        a.code.append([0xf3,0xa4]); // rep movsb between checked regions
        host_return(a,3,false);
    }
    else if name == "sys_read" { process_syscall(a, 0, 3, 2); }
    else if name == "sys_poll" { process_syscall(a, 7, 3, 1); }
    else if name == "sys_tcgets" { process_syscall(a, 16, 3, 4); }
    else if name == "sys_linkat" { process_syscall(a, 265, 5, 10); }
    else if name == "sys_symlinkat" { process_syscall(a, 266, 3, 5); }
    else if name == "sys_pread" { process_syscall(a, 17, 4, 2); }
    else if name == "sys_pwrite" { process_syscall(a, 18, 4, 2); }
    else if name == "sys_dup" { process_syscall(a, 32, 1, 0); }
    else if name == "sys_socketpair" { process_syscall(a, 53, 4, 8); }
    else if name == "view_control" {
        if thread >= 0 {
            x64_mov_rm(a,true,RAX,R15,SAVED_CTX);
            x64_mov_rm(a,true,RAX,RAX,THREAD_CONTROL);
        } else { x64_xor_rr(a,false,RAX,RAX); }
        host_return(a,0,true);
    }
    else if name == "view_clone" && thread >= 0 { view_clone_thread(a,thread); }
    else if name == "view_entry" && thread >= 0 { view_worker_entry(a,thread); }
    else if name == "view_tid" { process_syscall(a,186,0,0); }
    else if name == "view_clock" { process_syscall(a,228,2,2); }
    else if name == "view_futex" { process_syscall(a,202,4,8); }
    else if name == "sys_clone" { process_syscall(a, 56, 5, 0); }
    else if name == "sys_epoll_create1" { process_syscall(a, 291, 1, 0); }
    else if name == "sys_epoll_ctl" { process_syscall(a, 233, 4, 8); }
    else if name == "sys_epoll_wait" { process_syscall(a, 232, 4, 0); }
    else if name == "sys_fcntl" { process_syscall(a, 72, 3, 0); }
    else if name == "sys_eventfd2" { process_syscall(a, 290, 2, 0); }
    else if name == "sys_affinity" { process_syscall(a, 204, 3, 4); }
    else if name == "sys_exit_group" { process_syscall(a, 231, 1, 0); }
    else if name == "sys_getpid" { process_syscall(a, 39, 0, 0); }
    else if name == "sys_getppid" { process_syscall(a, 110, 0, 0); }
    else if name == "sys_prctl" { process_syscall(a, 157, 5, 0); }
    else if name == "sys_setattr" { process_syscall(a, 314, 3, 2); }
    else if name == "sys_getattr" { process_syscall(a, 315, 4, 2); }
    else if name == "signal_address" { process_signal_address(a); }
    else if name == "sys_sigaction" { process_syscall(a, 13, 4, 6); }
    else if name == "sys_getaction" { process_syscall(a, 13, 4, 4); }
    else if name == "sys_sigprocmask" { process_syscall(a, 14, 4, 6); }
    else if name == "sys_signalfd" { process_syscall(a, 289, 4, 2); }
    else if name == "sys_kill" { process_syscall(a, 62, 2, 0); }
    else if name == "sys_wait4" { process_syscall(a, 61, 4, 2); }
    else if name == "sys_socket" { process_syscall(a, 41, 3, 0); }
    else if name == "sys_bind" { process_syscall(a, 49, 3, 2); }
    else if name == "sys_connect" || name == "sys_resolve_connect" { process_syscall(a, 42, 3, 2); }
    else if name == "sys_listen" { process_syscall(a, 50, 2, 0); }
    else if name == "sys_accept" { process_syscall(a, 288, 4, 6); }
    else if name == "sys_local" { process_syscall(a, 51, 3, 6); }
    else if name == "sys_remote" { process_syscall(a, 52, 3, 6); }
    else if name == "sys_shutdown" { process_syscall(a, 48, 2, 0); }
    else if name == "sys_set_option" { process_syscall(a, 54, 5, 8); }
    else if name == "sys_sock_error" { process_syscall(a, 55, 5, 24); }
    else if name == "sys_fionread" { process_syscall(a, 16, 3, 4); }
    else if name == "sys_poll_many" { process_syscall(a, 7, 3, 0); }
    else if name == "sys_send_guest" { process_syscall(a, 44, 6, 16); }
    else if name == "sys_recv_guest" { process_syscall(a, 45, 6, 48); }
    else if name == "sys_lseek" { process_syscall(a, 8, 3, 0); }
    else if name == "sys_truncate" { process_syscall(a, 77, 2, 0); }
    else if name == "sys_fdatasync" { process_syscall(a, 75, 1, 0); }
    else if name == "sys_utimensat" { process_syscall(a, 280, 4, 6); }
    else if name == "sys_readlinkat" { process_syscall(a, 267, 4, 6); }
    else if name == "sys_write" { process_syscall(a, 1, 3, 2); }
    else if name == "sys_mkdirat" { process_syscall(a, 258, 3, 2); }
    else if name == "sys_openat" { process_syscall(a, 257, 4, 2); }
    else if name == "sys_fchmod" { process_syscall(a, 91, 2, 0); }
    else if name == "sys_geteuid" { process_syscall(a, 107, 0, 0); }
    else if name == "tool_mkdir" && a.platform_call >= 0 { process_syscall(a, 0x10001, 1, 1); }
    else if name == "tool_message" && a.platform_call >= 0 { process_syscall(a, 0x10000, 3, 2); }
    else if name == "sys_fstatat" { process_syscall(a, 262, 4, 6); }
    else if name == "sys_fstat" { process_syscall(a, 5, 2, 2); }
    else if name == "sys_fsync" { process_syscall(a, 74, 1, 0); }
    else if name == "sys_getdents" { process_syscall(a, 217, 3, 2); }
    else if name == "read_buffer" { process_syscall(a, 0, 3, 0); }
    else if name == "write_buffer" { process_syscall(a, 1, 3, 0); }
    else if name == "pread_buffer" { process_syscall(a, 17, 4, 0); }
    else if name == "free_buffer" { process_syscall(a, 11, 2, 0); }
    else if name == "sys_close" { process_syscall(a, 3, 1, 0); }
    else if name == "sys_random" { process_syscall(a, 318, 3, 1); }
    else if name == "sys_sleep" { process_syscall(a, 35, 2, 3); }
    else if name == "sys_cwd" { process_syscall(a, 79, 2, 1); }
    else if name == "sys_readlink" { process_syscall(a, 89, 3, 3); }
    else if name == "sys_openat2" { process_syscall(a, 437, 4, 6); }
    else if name == "sys_unlinkat" { process_syscall(a, 263, 3, 2); }
    else if name == "sys_renameat" { process_syscall(a, 264, 4, 10); }
    else if name == "alloc_buffer" || name == "alloc_shared_buffer" || name == "store_reserve" {
        x64_xor_rr(a, false, RDI, RDI);
        x64_mov_rm(a, true, RSI, RSP, 8);
        x64_mov_ri32(a, RDX, if name == "store_reserve" { 0 } else { 3 });
        // The private runner needs a shareable reservation only for views.
        x64_mov_ri32(a, R10, if name == "alloc_shared_buffer" { 0x4021 } else { 0x4022 });
        x64_mov_ri64(a, R8, 0xffffffffffffffff);
        x64_xor_rr(a, false, R9, R9);
        x64_mov_ri32(a, RAX, 9);
        x64_syscall(a);
        host_return(a, 1, true);
    } else if name == "buffer_cas" {
        x64_mov_rm(a,true,RDI,RSP,24);
        x64_mov_rm(a,true,RAX,RSP,16);
        x64_mov_rm(a,true,RDX,RSP,8);
        a.code.append([0xf0,0x48,0x0f,0xb1,0x17]); // lock cmpxchg [rdi],rdx
        host_return(a,3,true);
    } else if name == "view_fence" {
        a.code.append([0x0f,0xae,0xf0]); // mfence
        host_return(a,0,false);
    } else if name == "buffer_get" || name == "buffer_byte" {
        x64_mov_rm(a, true, RDI, RSP, 8);
        if name == "buffer_get" { x64_mov_rm(a, true, RAX, RDI, 0); }
        else {
            x64_xor_rr(a, false, RCX, RCX);
            x64_load_idx8_zx(a, RAX, RDI, RCX);
        }
        host_return(a, 1, true);
    } else if name == "buffer_set" || name == "buffer_put" {
        x64_mov_rm(a, true, RDI, RSP, 16);
        x64_mov_rm(a, true, RAX, RSP, 8);
        if name == "buffer_set" { x64_mov_mr(a, true, RDI, 0, RAX); }
        else {
            x64_xor_rr(a, false, RCX, RCX);
            x64_store_idx8(a, RDI, RCX, RAX);
        }
        host_return(a, 2, false);
    } else if name == "charge_output" {
        x64_mov_rm(a, true, RDX, R15, SAVED_CTX);
        x64_mov_rm(a, true, RAX, RDX, FILE_WRITTEN);
        x64_mov_rm(a, true, RCX, RSP, 8);
        x64_add_rr(a, true, RAX, RCX);
        x64_jcc(a, CC_B, fail);
        x64_mov_rm(a, true, RCX, RDX, OUTPUT_LIMIT);
        x64_cmp_rr(a, true, RAX, RCX);
        x64_jcc(a, CC_A, fail);
        x64_mov_mr(a, true, RDX, FILE_WRITTEN, RAX);
        host_return(a, 1, false);
    } else if name == "arg_entry" {
        let finish = x64_new_label(a);
        x64_mov_rm(a, true, RDX, R15, SAVED_CTX);
        x64_mov_rm(a, true, RCX, RSP, 8);
        x64_mov_rm(a, true, RAX, RDX, PROGRAM);
        x64_test_rr(a, true, RCX, RCX);
        x64_jcc(a, CC_E, finish);
        x64_mov_rm(a, true, R8, RDX, 16);
        x64_xor_rr(a, false, RAX, RAX);
        x64_cmp_rr(a, true, RCX, R8);
        x64_jcc(a, CC_A, finish);
        x64_mov_rm(a, true, RDX, RDX, 24);
        x64_sub_ri(a, true, RCX, 1);
        x64_shift_imm(a, true, 4, RCX, 3);
        x64_load_idx64(a, RAX, RDX, RCX);
        x64_bind(a, finish);
        host_return(a, 1, true);
    } else if name == "argc" || name == "env_count" || name == "env_keys" || name == "envp" {
        x64_mov_rm(a, true, RAX, R15, SAVED_CTX);
        if name == "env_keys" { x64_add_ri(a, true, RAX, ENV_KEYS); }
        else {
            let slot = if name == "envp" { ENVP } else { if name == "env_count" { ENV_COUNT } else { 16 } };
            x64_mov_rm(a, true, RAX, RAX, slot);
        }
        host_return(a, 0, true);
    } else if name == "output_limit" {
        x64_mov_rm(a, true, RAX, R15, SAVED_CTX);
        x64_mov_rm(a, true, RAX, RAX, OUTPUT_LIMIT);
        host_return(a, 0, true);
    } else if name == "grant_fd" {
        let finish = x64_new_label(a);
        x64_mov_rm(a, true, RDX, R15, SAVED_CTX);
        x64_mov_rm(a, true, RCX, RDX, DIR_COUNT);
        x64_mov_rm(a, true, R8, RSP, 8);
        x64_mov_ri64(a, RAX, 0xffffffffffffffff);
        x64_cmp_rr(a, true, R8, RCX);
        x64_jcc(a, CC_AE, finish);
        x64_shift_imm(a, true, 4, R8, 3);
        x64_add_ri(a, true, R8, DIR_FDS);
        x64_load_idx64(a, RAX, RDX, R8);
        x64_bind(a, finish);
        host_return(a, 1, true);
    } else { x64_jmp(a, fail); }
}

// Switch to the state that x64_host_state made for a --host module. The
// saved base and size serve its checked access to the program's memory.
fn host_enter(a: X64Asm&, guest_free_r13: bool = false) {
    x64_push(a, R12); x64_push(a, R13); x64_push(a, R14); x64_push(a, R15);
    if guest_free_r13 { x64_mov_rm(a, true, R13, R15, a.mem0_len_slot); }
    x64_mov_rm(a, true, R15, R15, HOST_STATE);
    x64_mov_mr(a, true, R15, SAVED_BASE, R12);
    x64_mov_mr(a, true, R15, SAVED_SIZE, R13);
    x64_lea_disp(a, R14, R15, CTX_BYTES);
    x64_lea_disp(a, R12, R15, 4096);
    x64_mov_rm(a, true, R13, R15, HOST_SIZE);
}

fn host_leave(a: X64Asm&) {
    x64_mov_mr(a, true, R15, HOST_SIZE, R13);
    x64_pop(a, R15); x64_pop(a, R14); x64_pop(a, R13); x64_pop(a, R12);
}

// A negative init selects the --host module.
fn process_call(a: X64Asm&, m: const wdec::Module&, imp: wdec::ImportRec, init: i64,
                target: i64, argc: i64, result: bool, fail: i64, guest_free_r13: bool = false) {
    let ty = m.subtypes[imp.type_idx];
    let name = wdec::mod_slice(m, imp.name_span);
    let slices = argc - ty.len1;
    if slices < 0 || slices > ty.len1 || ty.len2 != (if result { 1 } else { 0 }) {
        x64_jmp(a, fail);
        return;
    }
    for i in ty.len1 {
        let k = m.val_types[ty.start1 + i].kind;
        if k != wtype::ValKind.I64 && (i < slices || k != wtype::ValKind.I32) {
            x64_jmp(a, fail);
            return;
        }
    }
    if result {
        let k = m.val_types[ty.start2].kind;
        if k != wtype::ValKind.I32 && k != wtype::ValKind.I64 { x64_jmp(a, fail); return; }
    }
    let host = init < 0;
    if host { host_enter(a, guest_free_r13); } else { support_enter(a, init); }
    for i in ty.len1 {
        let k = m.val_types[ty.start1 + i].kind;
        let off = (if host { 32 } else { SUPPORT_SAVED }) + ((ty.len1 + (if i < slices { i } else { slices })) * 8) as i32;
        x64_mov_rm(a, k != wtype::ValKind.I32, RAX, RSP, off);
        if i < slices {
            x64_mov_rr(a, false, RCX, RAX);
            x64_push(a, RCX);
            x64_shift_imm(a, true, 5, RAX, 32);
        } else if k == wtype::ValKind.I32 &&
            (name == "gs_os_sleep_ms" || (name == "gs_os_read_stdin_max" && i == 1) ||
             (name == "gs_find_pair" && i + slices == 3)) {
            x64_movsx_r32(a, RAX, RAX);
        }
        x64_push(a, RAX);
    }
    x64_call(a, target);
    if result { x64_pop(a, RAX); }
    if host { host_leave(a); } else { support_leave(a); }
    host_return(a, ty.len1 as i32, result);
}
