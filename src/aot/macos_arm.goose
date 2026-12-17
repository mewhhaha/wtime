namespace waot;

import std;
import aot.a64_asm;
import aot.mach_object;
import aot.embedding_layout;
import platform.files;
import tls.openssl;
import aot.a64_alpn;

fn mac_call(a: A64Asm&, m: ToolImports&, name: const u8[:]) {
    m.calls.push(4*a.words.len);
    a64_emit(a,0x94000000);
    m.offsets.push(m.names.len);
    m.names.append(name);
    m.names.push(0);
}

// A private tool calls libSystem with Darwin's calling convention. The
// standalone backend expects every register except X0 to survive a syscall.
// Reserve 16 outgoing bytes, 160 for X1..X17 and LR, 144 for stat, then
// 512 for vector registers. Leave Apple's reserved X18 untouched.
fn mac_frame(a: A64Asm&, enter: bool) {
    if enter { a64_frame(a,832,true); }
    for i in 18 {
        let reg: u32 = if i == 17 { 30 } else { (i as u32)+1 };
        let off = 16+8*(i as u32);
        if enter { a64_str64_uoff(a,reg,31,off); }
        else { a64_ldr64_uoff(a,reg,31,off); }
    }
    for i in 32 {
        let op: u32 = if enter { 0x3d800000 } else { 0x3dc00000 };
        a64_emit(a,op | ((20+(i as u32))<<10) | (31<<5) | (i as u32));
    }
    if !enter { a64_frame(a,832,false); }
}

fn embedding_arm_prefix(host: A64Asm&, object: EmbeddingObject&) {
    var m = ToolImports { platform: true, embedding: true, .. };
    host.platform_call = a64_new_label(host);
    a64_bind(host,host.platform_call);
    tool_prefix(host,m);
    embedding_calls(m,object);
}

// DNSServiceGetAddrInfoReply supplies the address in x5 and context in
// x7. Keep this leaf independent of the guest stack and linear memory.
fn mac_dns_reply(a: A64Asm&) {
    let end = a64_new_label(a);
    a64_str64_uoff(a,1,7,8);
    a64_mov_rr(a,false,3,3);
    a64_cmp(a,3,31,1,end);
    a64_mov_imm64(a,9,2);
    a64_and(a,false,9,1,9);
    a64_cmp(a,9,31,0,end);
    a64_cmp(a,5,31,0,end);
    a64_ldr64_uoff(a,10,7,0);
    a64_mov_imm64(a,9,32);
    a64_cmp(a,10,9,2,end);
    a64_add_imm(a,true,10,10,1);
    a64_str64_uoff(a,10,7,0);
    a64_mov_imm64(a,9,5);
    a64_lslv(a,true,10,10,9);
    a64_add_rr(a,true,7,7,10);
    for off in 2 {
        a64_ldr64_uoff(a,10,5,(off*8) as u32);
        a64_str64_uoff(a,10,7,(off*8) as u32);
    }
    a64_emit(a,0x394000aa); // ldrb w10,[x5] (sa_len)
    a64_mov_imm64(a,9,28);
    a64_cmp(a,10,9,3,end);
    a64_ldr64_uoff(a,10,5,16);
    a64_str64_uoff(a,10,7,16);
    a64_emit(a,0xb94018aa); // ldr w10,[x5,#24]
    a64_emit(a,0xb90018ea); // str w10,[x7,#24]
    a64_bind(a,end);
    a64_ret(a);
}

fn tool_prefix(a: A64Asm&, m: ToolImports&) {
    m.arm = true;
    m.names.append("\x00_main\x00");
    mac_frame(a,true);
    let failure = a64_new_label(a);
    let result = a64_new_label(a);
    let integer = a64_new_label(a);
    let done = a64_new_label(a);
    if m.platform {
        let skip = a64_new_label(a);
        a64_mov_imm64(a,9,0x7003);
        a64_cmp(a,8,9,1,skip);
        a64_mov_rr(a,true,10,0);
        a64_mov_rr(a,true,11,1);
        for i in 8 { a64_ldr64_uoff(a,i as u32,11,(8*i) as u32); }
        for name,i in wosapi::DARWIN {
            let next = a64_new_label(a);
            a64_mov_imm64(a,9,i as u64);
            a64_cmp(a,10,9,1,next);
            // Variadic arguments on Apple Silicon travel on the stack.
            if i == wosapi::DARWIN_openat { a64_str64_uoff(a,3,31,0); }
            if i == wosapi::DARWIN_fcntl || i == wosapi::DARWIN_ioctl { a64_str64_uoff(a,2,31,0); }
            if i == wosapi::DARWIN_DNSServiceGetAddrInfo {
                let schedule = a64_new_label(a);
                a64_emit(a,0x10000045); // adr x5,.+8
                a64_b(a,schedule);
                mac_dns_reply(a);
                a64_bind(a,schedule);
            }
            mac_call(a,m,name);
            let wide = i == wosapi::DARWIN_signal || i == wosapi::DARWIN_sysconf ||
                       i == wosapi::DARWIN_calloc || i == wosapi::DARWIN_memcpy ||
                       (i >= wosapi::DARWIN_dispatch_semaphore_create && i <= wosapi::DARWIN_dispatch_release) || i == wosapi::DARWIN_pread || i == wosapi::DARWIN_pwrite || i == wosapi::DARWIN_lseek ||
                       i == wosapi::DARWIN_sendto || i == wosapi::DARWIN_recvfrom ||
                       i == wosapi::DARWIN_write || i == wosapi::DARWIN_readlinkat || i == wosapi::DARWIN_getdirentries64;
            a64_b(a,if wide { result } else { integer });
            a64_bind(a,next);
        }
        if m.tls {
            for symbol,i in wtssl::SYMBOLS {
                let next = a64_new_label(a);
                a64_mov_imm64(a,9,(wtssl::TOOL_SLOT+i) as u64);
                a64_cmp(a,10,9,1,next);
                var name: u8[..96] = "_";
                name.append(symbol);
                mac_call(a,m,name);
                a64_b(a,done);
                a64_bind(a,next);
            }
            let password = a64_new_label(a);
            let other = a64_new_label(a);
            a64_mov_imm64(a,9,(wtssl::TOOL_SLOT+wtssl::ALPN_CALLBACK) as u64);
            a64_cmp(a,10,9,1,password);
            a64_emit(a,0x10000040); // adr x0,.+8
            a64_b(a,done);
            a64_alpn_args(a);
            mac_call(a,m,"_SSL_select_next_proto");
            a64_alpn_result(a);
            a64_bind(a,password);
            a64_mov_imm64(a,9,(wtssl::TOOL_SLOT+wtssl::REJECT_PASSWORD) as u64);
            a64_cmp(a,10,9,1,other);
            a64_emit(a,0x10000040);
            a64_b(a,done);
            a64_mov_imm64(a,0,0);
            a64_ret(a);
            a64_bind(a,other);
        }
        a64_mov_imm64(a,0,0xffffffffffffffff);
        a64_b(a,done);
        a64_bind(a,skip);
    }
    let ordinary = a64_new_label(a);
    a64_mov_imm64(a,9,0x7004);
    a64_cmp(a,8,9,1,ordinary);
    a64_str64_uoff(a,0,31,160);
    a64_mov_imm64(a,0,0);
    mac_call(a,m,"_dispatch_time");
    a64_str64_uoff(a,0,31,168);
    a64_mov_imm64(a,0,0);
    a64_mov_imm64(a,1,0);
    mac_call(a,m,"_dispatch_get_global_queue");
    a64_mov_rr(a,true,1,0);
    a64_ldr64_uoff(a,0,31,168);
    a64_ldr64_uoff(a,2,31,160);
    let schedule = a64_new_label(a);
    a64_emit(a,0x10000043); // adr x3,.+8
    a64_b(a,schedule);
    a64_mov_imm64(a,1,0x7fff0002);
    a64_emit(a,0x889ffc01); // stlr w1,[x0]
    a64_ret(a);
    a64_bind(a,schedule);
    mac_call(a,m,"_dispatch_after_f");
    a64_mov_imm64(a,0,0);
    a64_b(a,done);
    a64_bind(a,ordinary);
    if m.embedding {
        let discard = a64_new_label(a);
        a64_mov_imm64(a,9,178);
        a64_cmp(a,8,9,1,discard);
        mac_call(a,m,"_pthread_self");
        mac_call(a,m,"_pthread_mach_thread_np");
        a64_b(a,done);
        a64_bind(a,discard);
        // Restore zero-filled anonymous pages for snapshots and pool reuse.
        let other = a64_new_label(a);
        a64_mov_imm64(a,9,233);
        a64_cmp(a,8,9,1,other);
        a64_mov_imm64(a,2,3);
        a64_mov_imm64(a,3,0x1012);
        a64_mov_imm64(a,4,0xffffffffffffffff);
        a64_mov_imm64(a,5,0);
        mac_call(a,m,"_mmap");
        a64_mov_imm64(a,9,0xffffffffffffffff);
        a64_cmp(a,0,9,0,failure);
        a64_mov_imm64(a,0,0);
        a64_b(a,done);
        a64_bind(a,other);
    }
    let calls: u64[14] = [94,63,64,57,101,113,222,215,226,437,80,0x7000,0x7001,278];
    for nr in calls {
        let next = a64_new_label(a);
        a64_mov_imm64(a,9,nr);
        a64_cmp(a,8,9,1,next);
        if nr == 94 { mac_call(a,m,"__exit"); }
        if nr == 63 { mac_call(a,m,"_read"); }
        if nr == 64 { mac_call(a,m,"_write"); }
        if nr == 57 { mac_call(a,m,"_close"); }
        if nr == 101 { mac_call(a,m,"_nanosleep"); }
        if nr == 278 {
            mac_call(a,m,"_arc4random_buf");
            a64_ldr64_uoff(a,0,31,16); // saved X1, the requested length
            a64_b(a,done);
        }
        if nr == 113 {
            let read_clock = a64_new_label(a);
            a64_cmp(a,0,31,0,read_clock); // CLOCK_REALTIME
            a64_mov_imm64(a,0,6); // CLOCK_MONOTONIC
            a64_bind(a,read_clock);
            mac_call(a,m,"_clock_gettime");
        }
        if nr == 222 {
            a64_mov_imm64(a,3,0x1002); // MAP_PRIVATE | MAP_ANON
            mac_call(a,m,"_mmap");
        }
        if nr == 215 { mac_call(a,m,"_munmap"); }
        if nr == 226 {
            a64_str64_uoff(a,0,31,160);
            mac_call(a,m,"_mprotect");
            a64_emit(a,0x93407c00); // sxtw x0,w0
            a64_cmp(a,0,31,1,integer);
            a64_ldr64_uoff(a,1,31,24); // saved protection
            a64_mov_imm64(a,9,5);
            a64_cmp(a,1,9,1,done);
            a64_ldr64_uoff(a,0,31,160);
            a64_ldr64_uoff(a,1,31,16); // saved byte count
            mac_call(a,m,"_sys_icache_invalidate");
            a64_mov_imm64(a,0,0);
            a64_b(a,done);
        }
        if nr == 437 {
            a64_mov_rr(a,true,0,1);
            a64_mov_imm64(a,1,0x01000000); // O_RDONLY | O_CLOEXEC
            a64_ldr64_uoff(a,2,2,0);
            a64_emit(a,0x92400043); // and x3,x2,#1
            let reading = a64_new_label(a);
            a64_cmp(a,3,31,0,reading);
            a64_mov_imm64(a,1,0x01000601);
            a64_emit(a,0x92760043); // and x3,x2,#0x400 (O_APPEND)
            a64_cmp(a,3,31,0,reading);
            a64_mov_imm64(a,1,0x01000209);
            a64_bind(a,reading);
            // The variadic mode argument is passed on the stack on Darwin.
            a64_mov_imm64(a,2,420);
            a64_str64_uoff(a,2,31,0);
            mac_call(a,m,"_open");
        }
        if nr == 80 {
            a64_add_imm(a,true,1,31,176);
            mac_call(a,m,"_fstat");
            a64_mov_rr(a,false,0,0);
            a64_cmp(a,0,31,1,failure);
            a64_ldr64_uoff(a,1,31,16);
            a64_emit(a,0x79416be2); // ldrh w2,[sp,#180] (st_mode)
            a64_str64_uoff(a,2,1,16);
            a64_ldr64_uoff(a,2,31,272); // st_size
            a64_str64_uoff(a,2,1,48);
            a64_b(a,done);
        }
        if nr == 0x7000 {
            mac_call(a,m,"_strerror");
            a64_mov_rr(a,true,3,0);
            a64_ldr64_uoff(a,1,31,16);
            a64_ldr64_uoff(a,2,31,24);
            a64_mov_imm64(a,0,0);
            let copy = a64_new_label(a);
            a64_bind(a,copy);
            a64_cmp(a,0,2,2,done);
            a64_emit(a,0x38606864); // ldrb w4,[x3,x0]
            a64_cmp(a,4,31,0,done);
            a64_emit(a,0x38206824); // strb w4,[x1,x0]
            a64_add_imm(a,true,0,0,1);
            a64_b(a,copy);
        }
        if nr == 0x7001 {
            a64_mov_imm64(a,1,511);
            mac_call(a,m,"_mkdir");
        }
        a64_b(a,if nr == 63 || nr == 64 || nr == 222 { result } else { integer });
        a64_bind(a,next);
    }
    a64_mov_imm64(a,0,0xffffffffffffffff);
    a64_b(a,done);
    a64_bind(a,integer);
    a64_emit(a,0x93407c00); // sxtw x0,w0
    a64_bind(a,result);
    a64_mov_imm64(a,1,0xffffffffffffffff);
    a64_cmp(a,0,1,1,done);
    a64_bind(a,failure);
    mac_call(a,m,"___error");
    a64_emit(a,0xb9400001); // ldr w1,[x0]
    a64_mov_imm64(a,0,0xfffffffffffffc18);
    a64_sub_rr(a,true,0,0,1);
    a64_bind(a,done);
    mac_frame(a,false);
    a64_ret(a);

    if m.embedding { return; }

    // main(argc, argv, envp). Preserve the environment vector only for
    // the direct Goose host. The private stack ends with argv's null and envp.
    m.startup = 4*a.words.len;
    a64_mov_rr(a,false,0,0);
    if m.host_env { a64_mov_rr(a,true,5,2); }
    a64_add_imm(a,true,2,0,4);
    a64_emit(a,0xd341fc42); // lsr x2,x2,#1
    a64_emit(a,0xcb2273ff); // sub sp,sp,x2,lsl #4
    a64_str64_uoff(a,0,31,0);
    a64_add_imm(a,true,3,31,8);
    let copy_args = a64_new_label(a);
    let end = a64_new_label(a);
    a64_bind(a,copy_args);
    a64_cmp(a,0,31,0,end);
    a64_emit(a,0xf8408424); // ldr x4,[x1],#8
    a64_emit(a,0xf8008464); // str x4,[x3],#8
    a64_sub_imm(a,true,0,0,1);
    a64_b(a,copy_args);
    a64_bind(a,end);
    a64_str64_uoff(a,31,3,0);
    a64_str64_uoff(a,if m.host_env { 5 } else { 31 },3,8);
    m.guest = 4*a.words.len;
    a64_emit(a,0x14000000);
}
