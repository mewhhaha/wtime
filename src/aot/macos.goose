namespace waot;

import std;
import binary;
import aot.x64_asm;
import aot.mach_object;
import aot.embedding_layout;
import platform.files;
import tls.openssl;
import aot.x64_alpn;

fn mac_call(a: X64Asm&, m: ToolImports&, name: const u8[:]) {
    a.code.push(0xe8);
    m.calls.push(a.code.len);
    binary::write_u32le(a.code,0);
    m.offsets.push(m.names.len);
    m.names.append(name);
    m.names.push(0);
}

fn embedding_x64_prefix(host: X64Asm&, object: EmbeddingObject&) {
    var m = ToolImports { platform: true, embedding: true, .. };
    tool_prefix(host,m);
    embedding_calls(m,object);
}

// DNSServiceGetAddrInfoReply receives the context as its eighth argument.
// Retain only successful additions. The returned sockaddr belongs to the
// DNS service and must be copied before the callback returns.
fn mac_dns_reply(a: X64Asm&) {
    let end = x64_new_label(a);
    x64_mov_rm(a,true,RDI,RSP,16);
    x64_mov_mr(a,false,RDI,8,RSI);
    x64_test_rr(a,false,RCX,RCX);
    x64_jcc(a,CC_NE,end);
    x64_test_ri(a,false,RSI,2);
    x64_jcc(a,CC_E,end);
    x64_test_rr(a,true,R9,R9);
    x64_jcc(a,CC_E,end);
    x64_mov_rm(a,true,RAX,RDI,0);
    x64_cmp_ri(a,true,RAX,32);
    x64_jcc(a,CC_AE,end);
    x64_add_ri(a,true,RAX,1);
    x64_mov_mr(a,true,RDI,0,RAX);
    x64_shift_imm(a,true,4,RAX,5);
    x64_add_rr(a,true,RDI,RAX);
    x64_movdqu_rm(a,0,R9,0);
    x64_movdqu_mr(a,RDI,0,0);
    x64_mov_rm(a,false,RAX,R9,0);
    x64_alu_ri(a,false,4,RAX,255);
    x64_cmp_ri(a,false,RAX,28);
    x64_jcc(a,CC_B,end);
    x64_mov_rm(a,true,RAX,R9,16);
    x64_mov_mr(a,true,RDI,16,RAX);
    x64_mov_rm(a,false,RAX,R9,24);
    x64_mov_mr(a,false,RDI,24,RAX);
    x64_bind(a,end);
    x64_ret(a);
}

fn tool_prefix(a: X64Asm&, m: ToolImports&) {
    m.names.append("\x00_main\x00");
    // Preserve all registers a system call would keep live. The internal
    // stack machine can call from either eight-byte alignment.
    x64_push(a,RBP);
    x64_mov_rr(a,true,RBP,RSP);
    let saved: u8[8] = [RCX,RDX,R8,R9,R10,R11,RDI,RSI];
    for r in saved { x64_push(a,r); }
    x64_alu_ri(a,true,4,RSP,-16);
    x64_sub_ri(a,true,RSP,448);
    for i in 16 { x64_movdqu_mr(a,RSP,16*(i as i32),i as u8); }
    let failure = x64_new_label(a);
    let done = x64_new_label(a);
    let result = x64_new_label(a);
    let integer = x64_new_label(a);
    let quit = x64_new_label(a);
    let open = x64_new_label(a);
    let stat = x64_new_label(a);
    let alloc = x64_new_label(a);
    let clock = x64_new_label(a);
    let message = x64_new_label(a);
    let mkdir = x64_new_label(a);
    let random = x64_new_label(a);
    if m.platform {
        let skip = x64_new_label(a);
        x64_cmp_ri(a,false,RAX,0x10003);
        x64_jcc(a,CC_NE,skip);
        x64_mov_rr(a,true,R10,RDI);
        x64_mov_rr(a,true,R11,RSI);
        let regs: u8[6] = [RDI,RSI,RDX,RCX,R8,R9];
        for r,i in regs { x64_mov_rm(a,true,r,R11,8*(i as i32)); }
        for name,i in wosapi::DARWIN {
            let next = x64_new_label(a);
            x64_cmp_ri(a,true,R10,i as i32);
            x64_jcc(a,CC_NE,next);
            x64_xor_rr(a,false,RAX,RAX);
            if i == wosapi::DARWIN_DNSServiceGetAddrInfo {
                let callback = x64_new_label(a);
                x64_lea_rip(a,R9,0,callback);
                x64_mov_rm(a,true,RAX,R11,48);
                x64_sub_ri(a,true,RSP,16);
                x64_mov_mr(a,true,RSP,0,RAX);
                mac_call(a,m,name);
                x64_add_ri(a,true,RSP,16);
                x64_jmp(a,integer);
                x64_bind(a,callback);
                mac_dns_reply(a);
            }
            else if i == wosapi::DARWIN_fstat { mac_call(a,m,"_fstat$INODE64"); }
            else if i == wosapi::DARWIN_fstatat { mac_call(a,m,"_fstatat$INODE64"); }
            else { mac_call(a,m,name); }
            let wide = i == wosapi::DARWIN_sysconf ||
                       i == wosapi::DARWIN_calloc || i == wosapi::DARWIN_memcpy ||
                       (i >= wosapi::DARWIN_dispatch_semaphore_create && i <= wosapi::DARWIN_dispatch_release) || i == wosapi::DARWIN_pread || i == wosapi::DARWIN_pwrite || i == wosapi::DARWIN_lseek ||
                       i == wosapi::DARWIN_sendto || i == wosapi::DARWIN_recvfrom ||
                       i == wosapi::DARWIN_write || i == wosapi::DARWIN_readlinkat || i == wosapi::DARWIN_getdirentries64;
            x64_jmp(a,if wide { result } else { integer });
            x64_bind(a,next);
        }
        if m.tls {
            for symbol,i in wtssl::SYMBOLS {
                let next = x64_new_label(a);
                x64_cmp_ri(a,true,R10,(wtssl::TOOL_SLOT+i) as i32);
                x64_jcc(a,CC_NE,next);
                var name: u8[..96] = "_";
                name.append(symbol);
                mac_call(a,m,name);
                x64_jmp(a,done);
                x64_bind(a,next);
            }
            let callback = x64_new_label(a);
            let password = x64_new_label(a);
            let other = x64_new_label(a);
            let reject = x64_new_label(a);
            x64_cmp_ri(a,true,R10,(wtssl::TOOL_SLOT+wtssl::ALPN_CALLBACK) as i32);
            x64_jcc(a,CC_NE,password);
            x64_lea_rip(a,RAX,0,callback);
            x64_jmp(a,done);
            x64_bind(a,callback);
            x64_alpn_args(a);
            mac_call(a,m,"_SSL_select_next_proto");
            x64_alpn_result(a);
            x64_bind(a,password);
            x64_cmp_ri(a,true,R10,(wtssl::TOOL_SLOT+wtssl::REJECT_PASSWORD) as i32);
            x64_jcc(a,CC_NE,other);
            x64_lea_rip(a,RAX,0,reject);
            x64_jmp(a,done);
            x64_bind(a,reject);
            x64_xor_rr(a,false,RAX,RAX);
            x64_ret(a);
            x64_bind(a,other);
        }
        x64_mov_ri64(a,RAX,0xffffffffffffffff);
        x64_jmp(a,done);
        x64_bind(a,skip);
    }
    let ordinary = x64_new_label(a);
    x64_cmp_ri(a,false,RAX,0x10004);
    x64_jcc(a,CC_NE,ordinary);
    // dispatch_after_f(time, queue, context, function). The callback
    // writes the Store interrupt code without touching guest state.
    let callback = x64_new_label(a);
    x64_xor_rr(a,false,RDI,RDI);
    mac_call(a,m,"_dispatch_time");
    x64_mov_mr(a,true,RSP,256,RAX);
    x64_xor_rr(a,false,RDI,RDI);
    x64_xor_rr(a,false,RSI,RSI);
    mac_call(a,m,"_dispatch_get_global_queue");
    x64_mov_rr(a,true,RSI,RAX);
    x64_mov_rm(a,true,RDI,RSP,256);
    x64_mov_rm(a,true,RDX,RBP,-56);
    x64_lea_rip(a,RCX,0,callback);
    mac_call(a,m,"_dispatch_after_f");
    x64_xor_rr(a,false,RAX,RAX);
    x64_jmp(a,done);
    x64_bind(a,callback);
    x64_mov_mi32(a,false,RDI,0,0x7fff0002);
    x64_ret(a);
    x64_bind(a,ordinary);
    if !m.embedding {
        let other = x64_new_label(a);
        x64_cmp_ri(a,false,RAX,PLATFORM_THREAD_EXIT as i32);
        x64_jcc(a,CC_NE,other);
        mac_call(a,m,"_pthread_main_np");
        x64_test_rr(a,false,RAX,RAX);
        x64_jcc(a,CC_NE,done);
        x64_xor_rr(a,false,RDI,RDI);
        mac_call(a,m,"_pthread_exit");
        x64_bind(a,other);
    } else {
        let discard = x64_new_label(a);
        x64_cmp_ri(a,false,RAX,186);
        x64_jcc(a,CC_NE,discard);
        mac_call(a,m,"_pthread_self");
        x64_mov_rr(a,true,RDI,RAX);
        mac_call(a,m,"_pthread_mach_thread_np");
        x64_jmp(a,done);
        x64_bind(a,discard);
        // Replacing an owned anonymous mapping restores zero-filled
        // pages for snapshots and pool reuse. MADV_DONTNEED on Darwin
        // is only a hint and does not provide this guarantee.
        let other = x64_new_label(a);
        x64_cmp_ri(a,false,RAX,28);
        x64_jcc(a,CC_NE,other);
        x64_mov_ri32(a,RDX,3);
        x64_mov_ri32(a,RCX,0x1012);
        x64_mov_ri64(a,R8,0xffffffffffffffff);
        x64_xor_rr(a,false,R9,R9);
        mac_call(a,m,"_mmap");
        x64_cmp_ri(a,true,RAX,-1);
        x64_jcc(a,CC_E,failure);
        x64_xor_rr(a,false,RAX,RAX);
        x64_jmp(a,done);
        x64_bind(a,other);
    }
    let numbers: i32[9] = [5,9,60,228,231,437,0x10000,0x10001,318];
    let targets: i64[9] = [stat,alloc,quit,clock,quit,open,message,mkdir,random];
    for n,i in numbers {
        x64_cmp_ri(a,false,RAX,n);
        x64_jcc(a,CC_E,targets[i]);
    }
    let direct: i32[6] = [0,1,3,10,11,35];
    for n,i in direct {
        let next = x64_new_label(a);
        x64_cmp_ri(a,false,RAX,n);
        x64_jcc(a,CC_NE,next);
        if i == 0 { mac_call(a,m,"_read"); }
        if i == 1 { mac_call(a,m,"_write"); }
        if i == 2 { mac_call(a,m,"_close"); }
        if i == 3 { mac_call(a,m,"_mprotect"); }
        if i == 4 { mac_call(a,m,"_munmap"); }
        if i == 5 { mac_call(a,m,"_nanosleep"); }
        x64_jmp(a,if i < 2 { result } else { integer });
        x64_bind(a,next);
    }
    x64_mov_ri64(a,RAX,0xffffffffffffffff);
    x64_jmp(a,done);

    x64_bind(a,quit);
    mac_call(a,m,"__exit");

    x64_bind(a,random);
    mac_call(a,m,"_arc4random_buf");
    x64_mov_rm(a,true,RAX,RBP,-64); // saved RSI, the requested length
    x64_jmp(a,done);

    x64_bind(a,clock);
    // CLOCK_REALTIME is zero on both hosts.
    let read_clock = x64_new_label(a);
    x64_test_rr(a,false,RDI,RDI);
    x64_jcc(a,CC_E,read_clock);
    x64_mov_ri32(a,RDI,6); // CLOCK_MONOTONIC
    x64_bind(a,read_clock);
    mac_call(a,m,"_clock_gettime");
    x64_jmp(a,integer);

    x64_bind(a,alloc);
    // The tools only request anonymous private memory.
    x64_mov_ri32(a,RCX,0x1002);
    mac_call(a,m,"_mmap");
    x64_jmp(a,result);

    x64_bind(a,stat);
    x64_lea_disp(a,RSI,RSP,256);
    mac_call(a,m,"_fstat$INODE64");
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_NE,failure);
    x64_mov_rm(a,true,RSI,RBP,-64);
    // Only the file type and length cross the private reader interface.
    x64_load_disp16_zx(a,RCX,RSP,256+4);
    x64_mov_mr(a,true,RSI,24,RCX);
    x64_mov_rm(a,true,RCX,RSP,256+96);
    x64_mov_mr(a,true,RSI,48,RCX);
    x64_xor_rr(a,false,RAX,RAX);
    x64_jmp(a,done);

    x64_bind(a,open);
    x64_mov_rr(a,true,RDI,RSI);
    x64_mov_ri32(a,RSI,0x01000000); // O_RDONLY | O_CLOEXEC
    x64_mov_rm(a,true,RAX,RDX,0);
    x64_test_ri(a,false,RAX,1);
    let reading = x64_new_label(a);
    x64_jcc(a,CC_E,reading);
    x64_mov_ri32(a,RSI,0x01000601); // create and truncate
    x64_test_ri(a,false,RAX,0x400); // Linux O_APPEND in the private file API
    x64_jcc(a,CC_E,reading);
    x64_mov_ri32(a,RSI,0x01000209); // O_CLOEXEC | O_CREAT | O_APPEND | O_WRONLY
    x64_bind(a,reading);
    x64_mov_ri32(a,RDX,420);
    x64_xor_rr(a,false,RAX,RAX);
    mac_call(a,m,"_open");
    x64_jmp(a,integer);

    x64_bind(a,mkdir);
    x64_mov_ri32(a,RSI,511);
    mac_call(a,m,"_mkdir");
    x64_jmp(a,integer);

    x64_bind(a,message);
    mac_call(a,m,"_strerror");
    x64_mov_rr(a,true,RCX,RAX);
    x64_mov_rm(a,true,RSI,RBP,-64);
    x64_mov_rm(a,true,RDX,RBP,-16);
    x64_xor_rr(a,false,RAX,RAX);
    let copy = x64_new_label(a);
    x64_bind(a,copy);
    x64_cmp_rr(a,true,RAX,RDX);
    x64_jcc(a,CC_AE,done);
    x64_load_idx8_zx(a,R8,RCX,RAX);
    x64_test_rr(a,false,R8,R8);
    x64_jcc(a,CC_E,done);
    x64_store_idx8(a,RSI,RAX,R8);
    x64_add_ri(a,true,RAX,1);
    x64_jmp(a,copy);

    x64_bind(a,integer);
    x64_movsx_r32(a,RAX,RAX);
    x64_bind(a,result);
    x64_cmp_ri(a,true,RAX,-1);
    x64_jcc(a,CC_NE,done);
    x64_bind(a,failure);
    mac_call(a,m,"___error");
    x64_mov_rm(a,false,RCX,RAX,0);
    x64_mov_ri64(a,RAX,0xfffffffffffffc18);
    x64_sub_rr(a,true,RAX,RCX);
    x64_bind(a,done);
    for i in 16 { x64_movdqu_rm(a,i as u8,RSP,16*(i as i32)); }
    x64_lea_disp(a,RSP,RBP,-64);
    for i in saved.len { x64_pop(a,saved[saved.len-1-i]); }
    x64_pop(a,RBP);
    x64_ret(a);

    if m.embedding { x64_patch_fixups_pic(a,0,0,0); return; }

    // main(argc, argv, envp). The slot following argv's null terminator
    // is an optional environment vector pointer for the direct Goose host.
    m.startup = a.code.len;
    x64_mov_rr(a,false,RCX,RDI);
    x64_mov_rr(a,true,RAX,RCX);
    x64_shift_imm(a,true,4,RAX,3);
    x64_sub_rr(a,true,RSP,RAX);
    x64_sub_ri(a,true,RSP,24);
    x64_alu_ri(a,true,4,RSP,-16);
    x64_mov_mr(a,true,RSP,0,RCX);
    x64_lea_disp(a,RDI,RSP,8);
    a.code.append([0xf3,0x48,0xa5]); // rep movsq
    x64_mov_mi32(a,true,RDI,0,0);
    if m.host_env { x64_mov_mr(a,true,RDI,8,RDX); }
    else { x64_mov_mi32(a,true,RDI,8,0); }
    a.code.push(0xe9);
    m.guest = a.code.len;
    binary::write_u32le(a.code,0);
    x64_patch_fixups_pic(a,0,0,0);
}
