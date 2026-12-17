namespace waot;

import std;
import binary;
import aot.x64_asm;
import aot.a64_asm;

// A release installer may copy just the named executable. Keep the Linux
// compiler's existing toolchain script in the image. Only the script uses
// the private re-entry argument in place of its --allow-files option.
let REENTER = "--wt-inner\x00";
let DIRECT = "--wt-direct\x00";
let BUILD = "build\x00";
let LIMIT = "--time-limit\x00";
let TRAIN = "--train\x00";
let BACKEND = "--backend\x00";
let X64_NAME = "x64\x00";
let AARCH64_NAME = "aarch64\x00";
let FILES = "--allow-files\x00/\x00--allow-env\x00*\x00--\x00";
let SHELL = "/bin/sh\x00-c\x00/proc/self/exe\x00";

fn x64_cmp_cstr(a: X64Asm&, reg: u8, lit: const u8[:], mismatch: i64) {
    for i in lit.len {
        a.code.push(0x80);
        x64_modrm_disp(a,7,reg,i as i32);
        a.code.push(lit[i]);
        x64_jcc(a,CC_NE,mismatch);
    }
}

// At process entry, argv[1] and the remainder of the kernel stack stay
// in place. sh -c receives the script, resolved executable name and the
// original argument vector. No user arguments enter the script text.
fn linux_x64_entry(data: u64, old: u64, compiler: bool, out: u8[>..]&) {
    var a = X64Asm {};
    x64_mov_rm(a,true,RBX,RSP,0);
    if compiler {
        let check_build = x64_new_label(a);
        let build_scan = x64_new_label(a);
        let build_next = x64_new_label(a);
        let build_done = x64_new_label(a);
        let scan_init = x64_new_label(a);
        let scan = x64_new_label(a);
        let next_arg = x64_new_label(a);
        let direct = x64_new_label(a);
        let shell = x64_new_label(a);
        let fail = x64_new_label(a);
        x64_cmp_ri(a,true,RBX,1);
        x64_jcc(a,CC_B,fail);
        x64_cmp_ri(a,true,RBX,2);
        x64_jcc(a,CC_B,direct);
        x64_mov_rm(a,true,RCX,RSP,16);
        x64_cmp_cstr(a,RCX,REENTER,check_build);
        x64_mov_ri64(a,RAX,data);
        x64_mov_mr(a,true,RSP,16,RAX);
        x64_mov_ri64(a,RAX,old);
        a.code.push(0xff); a.code.push(0xe0); // jmp rax

        // Route native x64/aarch64 `build` runs (without --time-limit or --train)
        // directly into the compiler; fall back to the embedded launcher for C,
        // Rust, default backend, --train, or externally supervised --time-limit runs.
        x64_bind(a,check_build);
        x64_cmp_cstr(a,RCX,BUILD,scan_init);
        x64_xor_rr(a,false,RSI,RSI); // native = 0
        x64_lea_disp(a,RDX,RSP,24);  // &argv[2]
        x64_bind(a,build_scan);
        x64_mov_rm(a,true,RCX,RDX,0);
        x64_test_rr(a,true,RCX,RCX);
        x64_jcc(a,CC_E,build_done);
        let not_limit = x64_new_label(a);
        x64_cmp_cstr(a,RCX,LIMIT,not_limit);
        x64_jmp(a,shell);
        x64_bind(a,not_limit);
        let not_train = x64_new_label(a);
        x64_cmp_cstr(a,RCX,TRAIN,not_train);
        x64_jmp(a,shell);
        x64_bind(a,not_train);
        let not_backend = x64_new_label(a);
        x64_cmp_cstr(a,RCX,BACKEND,not_backend);
        x64_add_ri(a,true,RDX,8);
        x64_mov_rm(a,true,RCX,RDX,0);
        x64_test_rr(a,true,RCX,RCX);
        x64_jcc(a,CC_E,shell);
        x64_xor_rr(a,false,RSI,RSI);
        let not_x64 = x64_new_label(a);
        x64_cmp_cstr(a,RCX,X64_NAME,not_x64);
        x64_mov_ri32(a,RSI,1);
        x64_jmp(a,build_next);
        x64_bind(a,not_x64);
        x64_cmp_cstr(a,RCX,AARCH64_NAME,build_next);
        x64_mov_ri32(a,RSI,1);
        x64_jmp(a,build_next);
        x64_bind(a,not_backend);
        // Skip values of value-taking `build` options so a path or name cannot spoof --backend.
        let value_flags: const u8[:][9] = [
            "--cache\x00", "--toolchain\x00", "--module-path\x00", "--rt\x00",
            "--jobs\x00", "--target-cpu\x00", "--pgo-gen\x00", "--pgo-use\x00", "--c-opt\x00",
        ];
        for flag in value_flags {
            let miss = x64_new_label(a);
            x64_cmp_cstr(a,RCX,flag,miss);
            x64_add_ri(a,true,RDX,8);
            x64_mov_rm(a,true,RCX,RDX,0);
            x64_test_rr(a,true,RCX,RCX);
            x64_jcc(a,CC_E,build_done);
            x64_jmp(a,build_next);
            x64_bind(a,miss);
        }
        x64_bind(a,build_next);
        x64_add_ri(a,true,RDX,8);
        x64_jmp(a,build_scan);
        x64_bind(a,build_done);
        x64_test_rr(a,false,RSI,RSI);
        x64_jcc(a,CC_NE,direct);
        x64_jmp(a,shell);

        x64_bind(a,scan_init);
        x64_lea_disp(a,RDX,RSP,16);
        x64_bind(a,scan);
        x64_mov_rm(a,true,RCX,RDX,0);
        x64_test_rr(a,true,RCX,RCX);
        x64_jcc(a,CC_E,direct);
        x64_cmp_cstr(a,RCX,LIMIT,next_arg);
        x64_jmp(a,shell);
        x64_bind(a,next_arg);
        x64_add_ri(a,true,RDX,8);
        x64_jmp(a,scan);

        // Prepend six pointers (--allow-files / --allow-env * -- --wt-direct).
        // Six 8-byte slots preserve 16-byte stack alignment without moving argv/envp.
        x64_bind(a,direct);
        x64_mov_rm(a,true,RCX,RSP,8);
        x64_sub_ri(a,true,RSP,48);
        x64_add_ri(a,true,RBX,6);
        x64_mov_mr(a,true,RSP,0,RBX);
        x64_mov_mr(a,true,RSP,8,RCX);
        let direct_offsets: u64[6] = [0,14,16,28,30,FILES.len as u64];
        for i in 6 {
            x64_mov_ri64(a,RAX,data+direct_offsets[i]);
            x64_mov_mr(a,true,RSP,16+8*(i as i32),RAX);
        }
        x64_mov_ri64(a,RAX,old);
        a.code.push(0xff); a.code.push(0xe0); // jmp rax

        x64_bind(a,shell);
        let sh = data+((FILES.len+DIRECT.len) as u64);
        x64_mov_rr(a,true,RBP,RSP);
        x64_sub_ri(a,true,RSP,4128);
        x64_mov_ri64(a,RDI,sh+11);
        x64_mov_rr(a,true,RSI,RSP);
        x64_mov_ri32(a,RDX,4096);
        x64_mov_ri32(a,RAX,89); // readlink
        x64_syscall(a);
        x64_cmp_ri(a,true,RAX,4096);
        x64_jcc(a,CC_AE,fail);
        a.code.push(0xc6); a.code.push(0x04); a.code.push(0x04); a.code.push(0); // mov byte [rsp+rax],0
        x64_mov_mr(a,true,RBP,8,RSP);
        x64_mov_ri64(a,RDI,sh);
        x64_mov_mr(a,true,RBP,-16,RDI);
        x64_mov_ri64(a,RAX,sh+8);
        x64_mov_mr(a,true,RBP,-8,RAX);
        x64_mov_ri64(a,RAX,sh+(SHELL.len as u64));
        x64_mov_mr(a,true,RBP,0,RAX);
        x64_lea_disp(a,RSI,RBP,-16);
        x64_lea_disp(a,RDX,RBP,16);
        x64_lea_sib_scale_w(a,true,RDX,RDX,RBX,3);
        x64_mov_ri32(a,RAX,59); // execve
        x64_syscall(a);
        x64_bind(a,fail);
        x64_mov_ri32(a,RDI,126);
        x64_mov_ri32(a,RAX,60);
        x64_syscall(a);
    } else {
        x64_mov_rm(a,true,RCX,RSP,8);
        x64_sub_ri(a,true,RSP,48);
        x64_add_ri(a,true,RBX,5);
        x64_mov_mr(a,true,RSP,0,RBX);
        x64_mov_mr(a,true,RSP,8,RCX);
        let offsets: u64[5] = [0,14,16,28,30];
        for i in 5 {
            x64_mov_ri64(a,RAX,data+offsets[i]);
            x64_mov_mr(a,true,RSP,16+8*(i as i32),RAX);
        }
        // Preserve the ABI's 16-byte alignment with five extra options.
        // Shift the remaining argv and envp pointers down one slot each.
        x64_lea_disp(a,RDX,RSP,56);
        for _ in 2 {
            let again = x64_new_label(a);
            x64_bind(a,again);
            x64_mov_rm(a,true,RAX,RDX,8);
            x64_mov_mr(a,true,RDX,0,RAX);
            x64_add_ri(a,true,RDX,8);
            x64_test_rr(a,true,RAX,RAX);
            x64_jcc(a,CC_NE,again);
        }
        x64_mov_ri64(a,RAX,old);
        a.code.push(0xff); a.code.push(0xe0);
    }
    x64_patch_fixups_pic(a,0,0,0);
    out.append(a.code);
}

fn linux_arm_entry(data: u64, old: u64, compiler: bool, out: u8[>..]&) {
    var a = A64Asm {};
    a64_add_imm(a,true,9,31,0);
    a64_ldr64_uoff(a,10,9,0);
    if compiler {
        let shell = a64_new_label(a);
        let fail = a64_new_label(a);
        a64_mov_imm64(a,0,2);
        a64_cmp(a,10,0,3,shell);
        a64_ldr64_uoff(a,1,9,16);
        for i in REENTER.len {
            a64_emit(a,0x39400020|((i as u32)<<10)); // ldrb w0,[x1,#i]
            a64_mov_imm64(a,2,REENTER[i] as u64);
            a64_cmp(a,0,2,1,shell);
        }
        a64_mov_imm64(a,0,data);
        a64_str64_uoff(a,0,9,16);
        a64_mov_imm64(a,0,old);
        a64_emit(a,0xd61f0000); // br x0
        a64_bind(a,shell);
        let sh = data+((FILES.len+DIRECT.len) as u64);
        a64_sub_imm(a,true,31,31,4128);
        a64_mov_imm64(a,0,(-100) as! u64);
        a64_mov_imm64(a,1,sh+11);
        a64_add_imm(a,true,2,31,0);
        a64_mov_imm64(a,3,4096);
        a64_syscall(a,78); // readlinkat
        a64_cmp(a,0,3,2,fail);
        a64_add_rr(a,true,1,2,0);
        a64_emit(a,0x3900003f); // strb wzr,[x1]
        a64_str64_uoff(a,2,9,8);
        a64_sub_imm(a,true,1,9,16);
        a64_mov_imm64(a,0,sh);
        a64_str64_uoff(a,0,1,0);
        a64_mov_imm64(a,2,sh+8);
        a64_str64_uoff(a,2,1,8);
        a64_mov_imm64(a,2,sh+(SHELL.len as u64));
        a64_str64_uoff(a,2,1,16);
        a64_add_imm(a,true,2,9,16);
        a64_emit(a,0x8b0a0c42); // add x2,x2,x10,lsl #3
        a64_syscall(a,221); // execve
        a64_bind(a,fail);
        a64_mov_imm64(a,0,126);
        a64_syscall(a,93);
    } else {
        // Keep SP aligned. Shift the rest of argv and envp down one slot
        // because the host grants use an odd number of arguments.
        a64_ldr64_uoff(a,1,9,8);
        a64_sub_imm(a,true,31,31,48);
        a64_add_imm(a,true,0,10,5);
        a64_str64_uoff(a,0,31,0);
        a64_str64_uoff(a,1,31,8);
        let offsets: u64[5] = [0,14,16,28,30];
        for i in 5 {
            a64_mov_imm64(a,0,data+offsets[i]);
            a64_str64_uoff(a,0,31,16+8*(i as u32));
        }
        a64_add_imm(a,true,1,9,8);
        for _ in 2 {
            let again = a64_new_label(a);
            a64_bind(a,again);
            a64_ldr64_uoff(a,0,1,8);
            a64_str64_uoff(a,0,1,0);
            a64_add_imm(a,true,1,1,8);
            a64_cmp(a,0,31,1,again);
        }
        a64_mov_imm64(a,0,old);
        a64_emit(a,0xd61f0000);
    }
    if !a64_patch(a) { exit(1); }
    for word in a.words { binary::write_u32le(out,word); }
}
