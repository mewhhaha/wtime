namespace waot;

import std;
import binary;
import aot.x64_asm;
import aot.tool_layout;
import platform.files;

// Private host for the trusted, statically linked tools. Guest Wasm runs
// inside the tool's interpreter and has no access to these imports.
root struct ToolImports {
    host_env: bool = false,
    platform: bool = false,
    calls: i64[>..] = [],
    names: u8[>..] = [],
    offsets: i64[>..] = [],
    libraries: u8[>..] = [],
    startup: i64 = 0,
    guest: i64 = 0,
}

fn win_call(a: X64Asm&, w: ToolImports&, name: const u8[:], lib: u8 = 0) {
    w.libraries.push(lib);
    a.code.append([0xff,0x15]); // call [rip + IAT slot]
    w.calls.push(a.code.len);
    binary::write_u32le(a.code,0);
    w.offsets.push(w.names.len);
    w.names.append([0,0]); // import by name
    w.names.append(name);
    w.names.push(0);
    if (w.names.len & 1) != 0 { w.names.push(0); }
}

// The standard Goose clock import expects a timespec. The private
// Preview 1 import also needs process and thread times and QPC frequency.
fn win_clock(a: X64Asm&, w: ToolImports&, done: i64, ok: i64) {
    let wall = x64_new_label(a);
    let elapsed = x64_new_label(a);
    let ticks = x64_new_label(a);
    let zero = x64_new_label(a);
    let overflow = x64_new_label(a);
    let ns = x64_new_label(a);
    x64_cmp_ri(a,false,RDI,0);
    x64_jcc(a,CC_E,wall);
    x64_cmp_ri(a,false,RDI,1);
    x64_jcc(a,CC_E,elapsed);
    x64_cmp_ri(a,false,RDI,4);
    x64_jcc(a,CC_E,elapsed);
    for id in 2..4 {
        let next = x64_new_label(a);
        x64_cmp_ri(a,false,RDI,id as i32);
        x64_jcc(a,CC_NE,next);
        win_call(a,w,if id == 2 { "GetCurrentProcess" } else { "GetCurrentThread" });
        x64_mov_rr(a,true,RCX,RAX);
        x64_lea_disp(a,RDX,RSP,48);
        x64_lea_disp(a,R8,RSP,56);
        x64_lea_disp(a,R9,RSP,64);
        x64_lea_disp(a,RAX,RSP,72);
        x64_mov_mr(a,true,RSP,32,RAX);
        win_call(a,w,if id == 2 { "GetProcessTimes" } else { "GetThreadTimes" });
        x64_test_rr(a,false,RAX,RAX);
        x64_jcc(a,CC_E,zero);
        x64_mov_rm(a,true,RAX,RSP,64);
        x64_mov_rm(a,true,RCX,RSP,72);
        x64_add_rr(a,true,RAX,RCX);
        x64_jcc(a,CC_B,overflow);
        x64_jmp(a,ticks);
        x64_bind(a,next);
    }
    x64_jmp(a,zero);

    x64_bind(a,wall);
    x64_lea_disp(a,RCX,RSP,64);
    win_call(a,w,"GetSystemTimePreciseAsFileTime");
    x64_mov_rm(a,true,RAX,RSP,64);
    x64_mov_ri64(a,RCX,116444736000000000);
    x64_sub_rr(a,true,RAX,RCX);
    x64_jcc(a,CC_B,zero);
    x64_bind(a,ticks);
    x64_mov_ri64(a,RCX,184467440737095516);
    x64_cmp_rr(a,true,RAX,RCX);
    x64_jcc(a,CC_A,overflow);
    x64_imul_rri(a,true,RAX,RAX,100);
    x64_jmp(a,ns);

    x64_bind(a,elapsed);
    x64_lea_disp(a,RCX,RSP,64);
    win_call(a,w,"QueryPerformanceFrequency");
    let fallback = x64_new_label(a);
    let frequency = x64_new_label(a);
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_E,fallback);
    x64_mov_rm(a,true,RAX,RSP,64);
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_G,frequency);
    x64_bind(a,fallback);
    x64_mov_ri32(a,RAX,10000000);
    x64_mov_mr(a,true,RSP,64,RAX);
    x64_bind(a,frequency);
    x64_cmp_ri(a,false,RDI,4);
    x64_jcc(a,CC_E,done);
    x64_lea_disp(a,RCX,RSP,72);
    win_call(a,w,"QueryPerformanceCounter");
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_E,zero);
    x64_mov_rm(a,true,RAX,RSP,72);
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_LE,zero);
    x64_mov_ri32(a,RCX,1000000000);
    a.code.append([0x48,0xf7,0xe1]); // mul rcx into RDX:RAX
    x64_mov_rm(a,true,RCX,RSP,64);
    x64_cmp_rr(a,true,RDX,RCX);
    x64_jcc(a,CC_AE,overflow);
    x64_div(a,true,RCX);
    x64_jmp(a,ns);

    x64_bind(a,overflow);
    x64_mov_ri64(a,RAX,0xffffffffffffffff);
    x64_jmp(a,ns);
    x64_bind(a,zero);
    x64_xor_rr(a,false,RAX,RAX);
    x64_bind(a,ns);
    x64_cmp_ri(a,true,RSI,0);
    x64_jcc(a,CC_E,done);
    x64_xor_rr(a,false,RDX,RDX);
    x64_mov_ri32(a,RCX,1000000000);
    x64_div(a,true,RCX);
    x64_mov_mr(a,true,RSI,0,RAX);
    x64_mov_mr(a,true,RSI,8,RDX);
    x64_jmp(a,ok);
}

fn win_dispatch(a: X64Asm&, w: ToolImports&) {
    // Adapt the internal register convention to Win64. The caller can
    // have live vector registers and a non-aligned operand stack.
    x64_push(a,RBP);
    x64_mov_rr(a,true,RBP,RSP);
    let saved: u8[6] = [RCX,RDX,R8,R9,R10,R11];
    for r in saved { x64_push(a,r); }
    x64_alu_ri(a,true,4,RSP,-16);
    // Home space, outgoing args, result, six XMM spills, UTF-16 path.
    x64_sub_ri(a,true,RSP,192+8192);
    for i in 6 { x64_movdqu_mr(a,RSP,96+16*(i as i32),i as u8); }
    let fail = x64_new_label(a);
    let done = x64_new_label(a);
    let ok = x64_new_label(a);
    let boolean = x64_new_label(a);
    let alloc = x64_new_label(a);
    let protect = x64_new_label(a);
    let release = x64_new_label(a);
    let quit = x64_new_label(a);
    let clock = x64_new_label(a);
    let open = x64_new_label(a);
    let stat = x64_new_label(a);
    let close = x64_new_label(a);
    let read = x64_new_label(a);
    let write = x64_new_label(a);
    if w.platform {
        let skip = x64_new_label(a);
        x64_cmp_ri(a,false,RAX,0x10003);
        x64_jcc(a,CC_NE,skip);
        // RDI selects a fixed import. RSI points to twelve checked words.
        // Leave the 32-byte shadow space and saved XMM registers intact.
        for i in 4..12 {
            x64_mov_rm(a,true,RAX,RSI,8*(i as i32));
            x64_mov_mr(a,true,RSP,8*(i as i32),RAX);
        }
        let regs: u8[4] = [RCX,RDX,R8,R9];
        for r,i in regs { x64_mov_rm(a,true,r,RSI,8*(i as i32)); }
        for name,i in wosapi::WINDOWS {
            let next = x64_new_label(a);
            x64_cmp_ri(a,true,RDI,i as i32);
            x64_jcc(a,CC_NE,next);
            win_call(a,w,name,if i >= wosapi::NTDLL { 3 } else { 0 });
            x64_jmp(a,done);
            x64_bind(a,next);
        }
        x64_jmp(a,fail);
        x64_bind(a,skip);
    }
    let numbers: i32[11] = [0,1,3,5,9,10,11,60,228,231,437];
    let targets: i64[11] = [read,write,close,stat,alloc,protect,release,quit,clock,quit,open];
    for n,i in numbers {
        x64_cmp_ri(a,false,RAX,n);
        x64_jcc(a,CC_E,targets[i]);
    }
    x64_cmp_ri(a,false,RAX,0x10002);
    x64_jcc(a,CC_E,clock);
    let random = x64_new_label(a);
    x64_cmp_ri(a,false,RAX,318);
    x64_jcc(a,CC_E,random);
    let sleep = x64_new_label(a);
    x64_cmp_ri(a,false,RAX,35);
    x64_jcc(a,CC_E,sleep);
    let mkdir = x64_new_label(a);
    x64_cmp_ri(a,false,RAX,0x10001);
    x64_jcc(a,CC_E,mkdir);
    x64_cmp_ri(a,false,RAX,0x10000);
    x64_jcc(a,CC_NE,fail);
    x64_mov_ri32(a,RCX,0x1200); // FORMAT_MESSAGE_FROM_SYSTEM | IGNORE_INSERTS
    x64_xor_rr(a,false,RDX,RDX);
    x64_mov_rr(a,false,R8,RDI);
    x64_xor_rr(a,false,R9,R9);
    x64_lea_disp(a,RAX,RSP,192);
    x64_mov_mr(a,true,RSP,32,RAX);
    x64_mov_mi32(a,true,RSP,40,4096);
    x64_mov_mi32(a,true,RSP,48,0);
    win_call(a,w,"FormatMessageW");
    x64_mov_rr(a,false,R9,RAX);
    x64_mov_ri32(a,RCX,65001);
    x64_xor_rr(a,false,RDX,RDX);
    x64_lea_disp(a,R8,RSP,192);
    x64_mov_mr(a,true,RSP,32,RSI);
    x64_mov_rm(a,false,RAX,RBP,-16);
    x64_mov_mr(a,true,RSP,40,RAX);
    x64_mov_mi32(a,true,RSP,48,0);
    x64_mov_mi32(a,true,RSP,56,0);
    win_call(a,w,"WideCharToMultiByte");
    x64_jmp(a,done);

    x64_bind(a,quit);
    x64_mov_rr(a,false,RCX,RDI);
    win_call(a,w,"ExitProcess");

    x64_bind(a,sleep);
    x64_mov_rm(a,true,RAX,RDI,8);
    x64_mov_ri32(a,RCX,1000000);
    x64_xor_rr(a,false,RDX,RDX);
    x64_div(a,true,RCX);
    x64_mov_rm(a,true,RCX,RDI,0);
    x64_imul_rri(a,true,RCX,RCX,1000);
    x64_add_rr(a,true,RCX,RAX);
    win_call(a,w,"Sleep");
    x64_jmp(a,ok);
    x64_bind(a,random);
    // The process helper supplies bounded slices. Return an error if
    // the system RNG failed so the guest never receives invented bytes.
    x64_xor_rr(a,false,RCX,RCX);
    x64_mov_rr(a,true,RDX,RDI);
    x64_mov_rr(a,false,R8,RSI);
    x64_mov_ri32(a,R9,2); // BCRYPT_USE_SYSTEM_PREFERRED_RNG
    win_call(a,w,"BCryptGenRandom",2);
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_NE,fail);
    x64_mov_rr(a,false,RAX,RSI);
    x64_jmp(a,done);

    x64_bind(a,clock);
    win_clock(a,w,done,ok);

    // Large linear memories reserve address space. Commit the initial
    // extent and each successful grow separately.
    x64_bind(a,alloc);
    x64_mov_ri32(a,R8,0x2000);
    x64_test_rr(a,false,RDX,RDX);
    let reserve = x64_new_label(a);
    x64_jcc(a,CC_E,reserve);
    x64_mov_ri32(a,R8,0x3000);
    x64_bind(a,reserve);
    x64_mov_rr(a,true,RCX,RDI);
    x64_mov_rr(a,true,RDX,RSI);
    x64_mov_ri32(a,R9,4);
    win_call(a,w,"VirtualAlloc");
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_E,fail);
    x64_jmp(a,done);
    x64_bind(a,protect);
    x64_mov_rr(a,true,RCX,RDI);
    x64_mov_rr(a,true,RDX,RSI);
    x64_mov_ri32(a,R8,0x1000);
    x64_mov_ri32(a,R9,4);
    win_call(a,w,"VirtualAlloc");
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_E,fail);
    x64_jmp(a,ok);
    x64_bind(a,release);
    x64_mov_rr(a,true,RCX,RDI);
    x64_xor_rr(a,false,RDX,RDX);
    x64_mov_ri32(a,R8,0x8000);
    win_call(a,w,"VirtualFree");
    x64_jmp(a,boolean);

    let convert = x64_new_label(a);
    x64_bind(a,mkdir);
    x64_mov_mi32(a,true,RSP,80,-1);
    x64_mov_rr(a,true,R8,RDI);
    x64_jmp(a,convert);
    x64_bind(a,open);
    x64_mov_rm(a,true,RAX,RDX,0);
    x64_mov_mr(a,true,RSP,80,RAX);
    x64_mov_rr(a,true,R8,RSI);
    x64_bind(a,convert);
    x64_mov_ri32(a,R9,0xffffffff);
    x64_mov_ri32(a,RCX,65001);
    x64_mov_ri32(a,RDX,8); // MB_ERR_INVALID_CHARS
    x64_lea_disp(a,RAX,RSP,192);
    x64_mov_mr(a,true,RSP,32,RAX);
    x64_mov_mi32(a,true,RSP,40,4096);
    win_call(a,w,"MultiByteToWideChar");
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_E,fail);
    x64_lea_disp(a,RCX,RSP,192);
    let create = x64_new_label(a);
    let attributes = x64_new_label(a);
    let ordinary = x64_new_label(a);
    let invoke = x64_new_label(a);
    let last_error = x64_new_label(a);
    x64_mov_rm(a,false,RAX,RSP,80);
    x64_cmp_ri(a,false,RAX,-1);
    x64_jcc(a,CC_NE,ordinary);
    x64_xor_rr(a,false,RDX,RDX);
    win_call(a,w,"CreateDirectoryW");
    x64_jmp(a,boolean);
    x64_bind(a,ordinary);
    x64_mov_ri32(a,R8,7);
    x64_xor_rr(a,false,R9,R9);
    x64_mov_mi32(a,true,RSP,48,0);
    x64_mov_mi32(a,true,RSP,32,3); // OPEN_EXISTING
    x64_mov_mi32(a,true,RSP,40,0x80);
    x64_cmp_ri(a,false,RAX,0x280000);
    x64_jcc(a,CC_E,attributes);
    x64_test_ri(a,false,RAX,1);
    x64_jcc(a,CC_NE,create);
    x64_mov_ri32(a,RDX,0x80000000); // GENERIC_READ
    x64_jmp(a,invoke);
    x64_bind(a,attributes);
    x64_xor_rr(a,false,RDX,RDX);
    x64_mov_mi32(a,true,RSP,40,0x02000000); // include directories
    x64_jmp(a,invoke);
    x64_bind(a,create);
    x64_mov_ri32(a,RDX,0x40000000); // GENERIC_WRITE
    x64_mov_mi32(a,true,RSP,32,2); // CREATE_ALWAYS
    x64_bind(a,invoke);
    win_call(a,w,"CreateFileW");
    x64_cmp_ri(a,true,RAX,-1);
    x64_jcc(a,CC_E,last_error);
    x64_jmp(a,done);
    x64_bind(a,stat);
    x64_mov_rr(a,true,RCX,RDI);
    x64_lea_disp(a,RDX,RSP,192);
    win_call(a,w,"GetFileInformationByHandle");
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_E,fail);
    x64_mov_rm(a,false,RAX,RSP,192);
    x64_mov_mi32(a,true,RSI,24,0x8000);
    x64_test_ri(a,false,RAX,16);
    let file = x64_new_label(a);
    x64_jcc(a,CC_E,file);
    x64_mov_mi32(a,true,RSI,24,0x4000);
    x64_bind(a,file);
    x64_mov_rm(a,false,RAX,RSP,192+32);
    x64_mov_mr(a,false,RSI,52,RAX);
    x64_mov_rm(a,false,RAX,RSP,192+36);
    x64_mov_mr(a,false,RSI,48,RAX);
    x64_jmp(a,ok);
    x64_bind(a,close);
    x64_mov_rr(a,true,RCX,RDI);
    win_call(a,w,"CloseHandle");
    x64_jmp(a,boolean);
    for i in 2 {
        x64_bind(a,if i == 0 { read } else { write });
        let file_handle = x64_new_label(a);
        x64_mov_rr(a,true,RCX,RDI);
        x64_cmp_ri(a,true,RDI,2);
        x64_jcc(a,CC_A,file_handle);
        x64_mov_ri32(a,RCX,0xfffffff6); // STD_INPUT_HANDLE - fd
        x64_sub_rr(a,false,RCX,RDI);
        win_call(a,w,"GetStdHandle");
        x64_mov_rr(a,true,RCX,RAX);
        x64_bind(a,file_handle);
        x64_mov_rr(a,true,RDX,RSI);
        x64_mov_rm(a,false,R8,RBP,-16); // original count
        x64_lea_disp(a,R9,RSP,64);
        x64_mov_mi32(a,true,RSP,32,0);
        win_call(a,w,if i == 0 { "ReadFile" } else { "WriteFile" });
        x64_test_rr(a,false,RAX,RAX);
        x64_jcc(a,CC_E,last_error);
        x64_mov_rm(a,false,RAX,RSP,64);
        x64_jmp(a,done);
    }
    x64_bind(a,last_error);
    win_call(a,w,"GetLastError");
    x64_mov_rr(a,false,RCX,RAX);
    x64_mov_ri64(a,RAX,0xfffffffffffffc18); // -1000 - DWORD error
    x64_sub_rr(a,true,RAX,RCX);
    x64_jmp(a,done);
    x64_bind(a,boolean);
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_NE,ok);
    x64_bind(a,fail);
    x64_mov_ri64(a,RAX,0xffffffffffffffff);
    x64_jmp(a,done);
    x64_bind(a,ok);
    x64_xor_rr(a,false,RAX,RAX);
    x64_bind(a,done);
    for i in 6 { x64_movdqu_rm(a,i as u8,RSP,96+16*(i as i32)); }
    x64_lea_disp(a,RSP,RBP,-48);
    for i in saved.len { x64_pop(a,saved[saved.len-1-i]); }
    x64_pop(a,RBP);
    x64_ret(a);
}

// Build argc, argv and a null environment on the process stack.
fn win_start(a: X64Asm&, w: ToolImports&) {
    w.startup = a.code.len;
    x64_alu_ri(a,true,4,RSP,-16);
    x64_sub_ri(a,true,RSP,524288);
    win_call(a,w,"GetCommandLineW");
    x64_mov_rr(a,true,RCX,RAX);
    x64_lea_disp(a,RDX,RSP,64);
    win_call(a,w,"CommandLineToArgvW",1);
    let fail = x64_new_label(a);
    let next_arg = x64_new_label(a);
    let done = x64_new_label(a);
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_E,fail);
    x64_mov_rr(a,true,RBX,RAX);
    x64_mov_rm(a,false,R12,RSP,64);
    x64_cmp_ri(a,false,R12,32767);
    x64_jcc(a,CC_A,fail);
    x64_mov_mr(a,true,RSP,80,R12);
    x64_lea_disp(a,RDI,RSP,88);
    x64_lea_disp(a,RSI,RSP,327680);
    x64_mov_ri32(a,R13,196608);
    x64_bind(a,next_arg);
    x64_test_rr(a,true,R12,R12);
    x64_jcc(a,CC_E,done);
    x64_mov_mr(a,true,RDI,0,RSI);
    x64_mov_ri32(a,RCX,65001);
    x64_mov_ri32(a,RDX,0x80);
    x64_mov_rm(a,true,R8,RBX,0);
    x64_mov_ri32(a,R9,0xffffffff);
    x64_mov_mr(a,true,RSP,32,RSI);
    x64_mov_mr(a,true,RSP,40,R13);
    x64_mov_mi32(a,true,RSP,48,0);
    x64_mov_mi32(a,true,RSP,56,0);
    win_call(a,w,"WideCharToMultiByte");
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_E,fail);
    x64_sub_rr(a,false,R13,RAX);
    x64_jcc(a,CC_BE,fail);
    x64_add_rr(a,true,RSI,RAX);
    x64_add_ri(a,true,RDI,8);
    x64_add_ri(a,true,RBX,8);
    x64_sub_ri(a,true,R12,1);
    x64_jmp(a,next_arg);
    x64_bind(a,fail);
    x64_mov_ri32(a,RCX,2);
    win_call(a,w,"ExitProcess");
    x64_bind(a,done);
    x64_mov_mi32(a,true,RDI,0,0);
    x64_mov_mi32(a,true,RDI,8,0);
    x64_add_ri(a,true,RSP,80);
    a.code.push(0xe9);
    w.guest = a.code.len;
    binary::write_u32le(a.code,0);
}

fn tool_prefix(a: X64Asm&, w: ToolImports&) {
    win_dispatch(a,w);
    win_start(a,w);
    x64_patch_fixups_pic(a,0,0,0);
}

fn win_section(out: u8[>..]&, at: i64, name: const u8[:], start: i64, n: i64, flags: i64) {
    for c,i in name { out[at+i] = c; }
    tool_patch(out,at+8,n);
    tool_patch(out,at+12,start);
    tool_patch(out,at+16,(n+4095)& -4096);
    tool_patch(out,at+20,start);
    tool_patch(out,at+36,flags);
}

// Reuse the standalone x64 linker's page-aligned text and constants at
// identical RVAs. All addresses in the image are PC-relative. The empty
// relocation block lets the loader choose a randomized image base.
fn tool_image(w: ToolImports&, image: const u8[:], out: u8[>..]&) -> bool {
    if image.len < 4096 || image.len > 0x7fff0000 || binary::u16le(image,56) != 3 { return false; }
    let entry = (binary::u64le(image,24) as i64)-0x400000;
    let text = binary::u64le(image,120+32) as i64;
    let ro = binary::u64le(image,176+8) as i64;
    let size = binary::u64le(image,176+32) as i64;
    if ro != ((4096+text+4095)& -4096) || ro+size > image.len { return false; }
    let data = (ro+size+4095)& -4096;
    let libs: i64 = if w.platform { 4 } else { 3 };
    let directory = (libs+1)*20;
    let ilt = data+((directory+7)& -8);
    let table = 8*(w.calls.len+libs);
    let iat = ilt+table;
    let dlls = iat+table;
    let names = dlls+16*libs;
    let reloc = (names+w.names.len+3)& -4;
    let total = (reloc+12+4095)& -4096;
    out.resize(4096,0);
    out.append(image[4096..ro+size]);
    out.resize(total,0);
    tool_patch(out,0,0x5a4d);
    tool_patch(out,60,128);
    tool_patch(out,128,0x4550);
    tool_patch(out,132,0x38664); // three sections, AMD64
    tool_patch(out,148,0x002200f0);
    let opt: i64 = 152;
    tool_patch(out,opt,0x20b);
    tool_patch(out,opt+4,ro-4096);
    tool_patch(out,opt+8,total-ro);
    tool_patch(out,opt+16,4096+w.startup);
    tool_patch(out,opt+20,4096);
    tool_patch(out,opt+24,0x400000);
    tool_patch(out,opt+32,4096);
    tool_patch(out,opt+36,4096);
    tool_patch(out,opt+40,6);
    tool_patch(out,opt+48,6);
    tool_patch(out,opt+56,total);
    tool_patch(out,opt+60,4096);
    tool_patch(out,opt+68,0x01600003); // console, ASLR, high entropy, NX
    // Generated Wasm frames can cross multiple guard pages in one step.
    tool_patch(out,opt+72,33554432);
    tool_patch(out,opt+80,33554432);
    tool_patch(out,opt+88,1048576);
    tool_patch(out,opt+96,4096);
    tool_patch(out,opt+108,16);
    tool_patch(out,opt+120,data);
    tool_patch(out,opt+124,directory);
    tool_patch(out,opt+152,reloc);
    tool_patch(out,opt+156,12);
    tool_patch(out,opt+208,iat);
    tool_patch(out,opt+212,table);
    win_section(out,392,".text",4096,text,0x60000020);
    win_section(out,432,".rdata",ro,size,0x40000040);
    win_section(out,472,".idata",data,reloc+12-data,0xc0000040);
    tool_patch(out,reloc,4096);
    tool_patch(out,reloc+4,12);
    // Each DLL needs a zero-terminated list of lookup and address slots.
    let dlls_names: const u8[:][4] = ["kernel32.dll","shell32.dll","bcrypt.dll","ntdll.dll"];
    for c,i in w.names { out[names+i] = c; }
    var start: i64 = 0;
    for lib in libs {
        tool_patch(out,data+20*lib,ilt+start);
        tool_patch(out,data+20*lib+12,dlls+16*lib);
        tool_patch(out,data+20*lib+16,iat+start);
        for c,j in dlls_names[lib] { out[dlls+16*lib+j] = c; }
        for pos,i in w.calls {
            if w.libraries[i] != lib { continue; }
            tool_patch(out,ilt+start,names+w.offsets[i]);
            tool_patch(out,iat+start,names+w.offsets[i]);
            tool_patch(out,4096+pos,iat+start-(4096+pos+4));
            start += 8;
        }
        start += 8;
    }
    tool_patch(out,4096+w.guest,entry-(4096+w.guest+4));
    return true;
}
