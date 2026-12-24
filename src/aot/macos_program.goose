namespace waot;

import std;
import types.error;
import decode.module;
import aot.a64_asm;
import aot.a64_codegen;
import aot.host_module;
import aot.mac_frame;
import aot.macho;
import aot.pgo;

// Programs for Apple silicon reuse the Linux code generator. Every Linux
// system call becomes a call to this layer, which asks libSystem instead
// and answers with Linux conventions. Requests outside the list below
// fail with ENOSYS.

root struct MacHost {
    names: u8[>..] = [],
    labels: i64[>..] = [],
    failure: i64 = -1,
    integer: i64 = -1,
    result: i64 = -1,
    done: i64 = -1,
}

fn host_call(a: A64Asm&, h: MacHost&, name: const u8[:]) {
    var slot: i64 = 0;
    var start: i64 = 0;
    for b,i in h.names {
        if b != 0 { continue; }
        if h.names[start..i] == name { a64_bl(a,h.labels[slot]); return; }
        slot += 1;
        start = i+1;
    }
    let label = a64_new_label(a);
    h.names.append(name);
    h.names.push(0);
    h.labels.push(label);
    a64_bl(a,label);
}

fn host_case(a: A64Asm&, nr: u32) -> i64 {
    let next = a64_new_label(a);
    a64_mov_imm64(a,9,nr as u64);
    a64_cmp(a,8,9,1,next);
    return next;
}

// Replace the Linux AT_FDCWD in a register holding a directory.
fn host_directory(a: A64Asm&, reg: u32) {
    let done = a64_new_label(a);
    a64_mov_imm64(a,9,100);
    a64_emit(a,0x2b09001f | (reg<<5)); // cmn wreg,w9
    a64_bcond(a,1,done);
    a64_mov_imm64(a,reg,0xfffffffffffffffe);
    a64_bind(a,done);
}

// X10 receives the bits of X9 selected by mask, moved to their Darwin value.
fn host_flag(a: A64Asm&, linux: u64, darwin: u64) {
    let next = a64_new_label(a);
    a64_mov_imm64(a,11,linux);
    a64_and(a,true,12,9,11);
    a64_cbz(a,true,12,false,next);
    a64_mov_imm64(a,11,darwin);
    a64_orr(a,true,10,10,11);
    a64_bind(a,next);
}

// Convert the Linux ARM64 open flags in X9 to Darwin flags in X10.
fn host_open_flags(a: A64Asm&) {
    a64_mov_imm64(a,11,3);
    a64_and(a,true,10,9,11);
    host_flag(a,0x40,0x200);        // O_CREAT
    host_flag(a,0x80,0x800);        // O_EXCL
    host_flag(a,0x200,0x400);       // O_TRUNC
    host_flag(a,0x400,8);           // O_APPEND
    host_flag(a,0x4000,0x100000);   // O_DIRECTORY
    host_flag(a,0x8000,0x100);      // O_NOFOLLOW
    host_flag(a,0x80000,0x1000000); // O_CLOEXEC
    // O_PATH needs no permission on the file itself. Darwin offers
    // O_SEARCH for directories and O_EVTONLY for everything else.
    let regular = a64_new_label(a);
    let done = a64_new_label(a);
    a64_mov_imm64(a,11,0x200000);
    a64_and(a,true,12,9,11);
    a64_cbz(a,true,12,false,done);
    a64_mov_imm64(a,11,0x4000);
    a64_and(a,true,12,9,11);
    a64_cbz(a,true,12,false,regular);
    a64_mov_imm64(a,11,0x40000000);
    a64_orr(a,true,10,10,11);
    a64_b(a,done);
    a64_bind(a,regular);
    a64_mov_imm64(a,11,0x8004); // O_EVTONLY | O_NONBLOCK
    a64_orr(a,true,10,10,11);
    a64_bind(a,done);
}

// Darwin rejects transfers above 2 GiB. Callers already retry short ones.
fn host_transfer(a: A64Asm&) {
    let small = a64_new_label(a);
    a64_mov_imm64(a,9,0x40000000);
    a64_cmp(a,2,9,9,small);
    a64_mov_rr(a,true,2,9);
    a64_bind(a,small);
}

fn host_simple(a: A64Asm&, h: MacHost&, nr: u32, name: const u8[:], wide: bool = false) {
    let next = host_case(a,nr);
    if nr == 63 || nr == 64 { host_transfer(a); }
    if nr == 34 { host_directory(a,0); }
    if nr == 38 { host_directory(a,0); host_directory(a,2); }
    host_call(a,h,name);
    a64_b(a,if wide { h.result } else { h.integer });
    a64_bind(a,next);
}

// Copy the Darwin stat to the caller's buffer, whose address was saved at slot.
fn host_stat(a: A64Asm&, h: MacHost&, slot: u32) {
    a64_cbz(a,false,0,true,h.failure);
    a64_mov_imm64(a,0,0); // an int result leaves the upper half of X0 undefined
    a64_ldr64_uoff(a,1,31,slot);
    a64_emit(a,0x79416be2); // ldrh w2,[sp,#180] (st_mode)
    a64_str64_uoff(a,2,1,16);
    a64_ldr64_uoff(a,2,31,272); // st_size
    a64_str64_uoff(a,2,1,48);
    a64_b(a,h.done);
}

fn macos_host(a: A64Asm&, m: MacImports&) {
    var h = MacHost {};
    h.failure = a64_new_label(a);
    h.integer = a64_new_label(a);
    h.result = a64_new_label(a);
    h.done = a64_new_label(a);
    mac_frame(a,true);
    host_simple(a,h,64,"_write",true);
    host_simple(a,h,63,"_read",true);
    host_simple(a,h,57,"_close");
    host_simple(a,h,94,"__exit");
    host_simple(a,h,101,"_nanosleep");
    host_simple(a,h,215,"_munmap");
    host_simple(a,h,226,"_mprotect");
    host_simple(a,h,82,"_fsync");
    host_simple(a,h,52,"_fchmod");
    host_simple(a,h,34,"_mkdirat");
    host_simple(a,h,38,"_renameat");

    var next = host_case(a,113);
    let realtime = a64_new_label(a);
    a64_cbz(a,true,0,false,realtime);
    a64_mov_imm64(a,0,4); // CLOCK_MONOTONIC_RAW has the finest resolution
    a64_bind(a,realtime);
    host_call(a,h,"_clock_gettime");
    a64_b(a,h.integer);
    a64_bind(a,next);

    next = host_case(a,222);
    a64_mov_imm64(a,3,0x1042); // MAP_PRIVATE | MAP_ANON | MAP_NORESERVE
    host_call(a,h,"_mmap");
    a64_b(a,h.result);
    a64_bind(a,next);

    next = host_case(a,278);
    host_call(a,h,"_arc4random_buf");
    a64_ldr64_uoff(a,0,31,16); // saved X1, the requested length
    a64_b(a,h.done);
    a64_bind(a,next);

    next = host_case(a,56); // openat
    host_directory(a,0);
    a64_mov_rr(a,true,9,2);
    host_open_flags(a);
    a64_mov_rr(a,true,2,10);
    // Variadic arguments travel on the stack.
    a64_str64_uoff(a,3,31,0);
    host_call(a,h,"_openat");
    a64_b(a,h.integer);
    a64_bind(a,next);

    next = host_case(a,437); // openat2, X2 = { flags, mode, resolve }
    host_directory(a,0);
    a64_ldr64_uoff(a,9,2,0);
    // Every caller asks for RESOLVE_BENEATH. Darwin refuses O_NOFOLLOW
    // together with O_NOFOLLOW_ANY, which already covers the last component.
    a64_mov_imm64(a,11,0xffffffffffff7fff);
    a64_and(a,true,9,9,11);
    host_open_flags(a);
    a64_ldr64_uoff(a,11,2,8);
    a64_str64_uoff(a,11,31,0);
    a64_ldr64_uoff(a,9,2,16);
    host_flag(a,8,0x20000000); // RESOLVE_BENEATH becomes O_NOFOLLOW_ANY
    a64_mov_rr(a,true,2,10);
    host_call(a,h,"_openat");
    a64_b(a,h.integer);
    a64_bind(a,next);

    next = host_case(a,35); // unlinkat
    host_directory(a,0);
    let file = a64_new_label(a);
    a64_cbz(a,true,2,false,file);
    a64_mov_imm64(a,2,0x80); // AT_REMOVEDIR
    a64_bind(a,file);
    host_call(a,h,"_unlinkat");
    a64_b(a,h.integer);
    a64_bind(a,next);

    next = host_case(a,78); // readlinkat
    host_directory(a,0);
    host_call(a,h,"_readlinkat");
    a64_b(a,h.result);
    a64_bind(a,next);

    next = host_case(a,17); // getcwd returns the length with its terminator
    host_call(a,h,"_getcwd");
    a64_cbz(a,true,0,false,h.failure);
    host_call(a,h,"_strlen");
    a64_add_imm(a,true,0,0,1);
    a64_b(a,h.done);
    a64_bind(a,next);

    next = host_case(a,61); // getdents64
    a64_add_imm(a,true,3,31,176);
    host_call(a,h,"___getdirentries64");
    a64_b(a,h.result);
    a64_bind(a,next);

    next = host_case(a,80); // fstat supplies the type, mode and size
    a64_add_imm(a,true,1,31,176);
    host_call(a,h,"_fstat");
    host_stat(a,h,16);
    a64_bind(a,next);

    next = host_case(a,79); // newfstatat, always with AT_SYMLINK_NOFOLLOW
    host_directory(a,0);
    a64_add_imm(a,true,2,31,176);
    a64_mov_imm64(a,3,0x20);
    host_call(a,h,"_fstatat");
    host_stat(a,h,24);
    a64_bind(a,next);

    next = host_case(a,MAC_SIGACTION);
    a64_mov_imm64(a,2,0);
    host_call(a,h,"_sigaction");
    a64_b(a,h.integer);
    a64_bind(a,next);

    next = host_case(a,MAC_FD_PATH);
    a64_str64_uoff(a,1,31,0);
    a64_mov_imm64(a,1,50); // F_GETPATH
    host_call(a,h,"_fcntl");
    a64_b(a,h.integer);
    a64_bind(a,next);

    if HOST_MODULE.len > 0 {
        next = host_case(a,MAC_SYMBOL);
        a64_mov_rr(a,true,1,0);
        a64_mov_imm64(a,0,0xfffffffffffffffe); // RTLD_DEFAULT
        host_call(a,h,"_dlsym");
        a64_b(a,h.done);
        a64_bind(a,next);

        // The function in X0 receives X1..X6 as its arguments. Variadic
        // functions such as fcntl, open and ioctl look for the third one and
        // those after it on the stack, so pass these there too.
        next = host_case(a,MAC_CALL);
        a64_frame(a,32,true);
        for i in 4 { a64_str64_uoff(a,(i as u32)+3,31,8*(i as u32)); }
        a64_mov_rr(a,true,16,0);
        for i in 6 { a64_mov_rr(a,true,i as u32,(i as u32)+1); }
        a64_emit(a,0xd63f0200); // blr x16
        a64_frame(a,32,false);
        a64_b(a,h.done);
        a64_bind(a,next);
    }

    a64_mov_imm64(a,0,0xffffffffffffffda); // ENOSYS
    a64_b(a,h.done);
    a64_bind(a,h.integer);
    a64_emit(a,0x93407c00); // sxtw x0,w0
    a64_bind(a,h.result);
    a64_mov_imm64(a,1,0xffffffffffffffff);
    a64_cmp(a,0,1,1,h.done);
    a64_bind(a,h.failure);
    host_call(a,h,"___error");
    a64_emit(a,0xb9400001); // ldr w1,[x0]
    // Only these two of the codes checked by callers differ.
    let codes: u64[4] = [35,11,62,40]; // EAGAIN, ELOOP
    for i in 2 {
        let other = a64_new_label(a);
        a64_mov_imm64(a,9,codes[2*i]);
        a64_cmp(a,1,9,1,other);
        a64_mov_imm64(a,1,codes[2*i+1]);
        a64_bind(a,other);
    }
    a64_sub_rr(a,true,0,31,1);
    a64_bind(a,h.done);
    mac_frame(a,false);
    a64_ret(a);

    // main(argc, argv, envp). Rebuild the initial Linux stack: the count,
    // the arguments and a null, the environment and a null.
    m.startup = 4*a.words.len;
    a64_mov_rr(a,false,0,0);
    a64_mov_imm64(a,3,0);
    let count = a64_new_label(a);
    let counted = a64_new_label(a);
    a64_bind(a,count);
    a64_emit(a,0xf8637844); // ldr x4,[x2,x3,lsl #3]
    a64_cbz(a,true,4,false,counted);
    a64_add_imm(a,true,3,3,1);
    a64_b(a,count);
    a64_bind(a,counted);
    a64_add_rr(a,true,4,0,3);
    a64_add_imm(a,true,4,4,4); // three more words, rounded up to a pair
    a64_emit(a,0xd341fc84); // lsr x4,x4,#1
    a64_emit(a,0xcb2473ff); // sub sp,sp,x4,lsl #4
    a64_str64_uoff(a,0,31,0);
    a64_add_imm(a,true,5,31,8);
    for source in [1,2] {
        let copy = a64_new_label(a);
        let size: u32 = if source == 1 { 0 } else { 3 };
        let end = a64_new_label(a);
        a64_bind(a,copy);
        a64_cbz(a,true,size,false,end);
        a64_emit(a,0xf8408404 | ((source as u32)<<5)); // ldr x4,[source],#8
        a64_emit(a,0xf80084a4); // str x4,[x5],#8
        a64_sub_imm(a,true,size,size,1);
        a64_b(a,copy);
        a64_bind(a,end);
        a64_emit(a,0xf80084bf); // str xzr,[x5],#8
    }
    m.guest = 4*a.words.len;
    a64_nop(a);

    m.count = h.labels.len;
    m.names.append(h.names);
    m.stubs = 4*a.words.len;
    for label in h.labels {
        a64_bind(a,label);
        for _ in 3 { a64_nop(a); }
    }
}

fn macos_words(m: MacImports&, words: u32[>..]&) -> bool {
    var a = A64Asm {};
    macos_host(a,m);
    if !a64_patch(a) { return false; }
    words.append(a.words);
    return true;
}
