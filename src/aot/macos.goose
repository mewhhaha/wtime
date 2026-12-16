namespace waot;

import std;
import binary;
import aot.x64_asm;
import aot.tool_layout;

// Keep the generated tool and its constants in one position-independent
// section. Only calls to the OS need external branch relocations.
root struct ToolImports {
    calls: i64[>..] = [],
    names: u8[>..] = [],
    offsets: i64[>..] = [],
    startup: i64 = 0,
    guest: i64 = 0,
}

fn mac_call(a: X64Asm&, m: ToolImports&, name: const u8[:]) {
    a.code.push(0xe8);
    m.calls.push(a.code.len);
    binary::write_u32le(a.code,0);
    m.offsets.push(m.names.len);
    m.names.append(name);
    m.names.push(0);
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
    let numbers: i32[8] = [5,9,60,228,231,437,0x10000,0x10001];
    let targets: i64[8] = [stat,alloc,quit,clock,quit,open,message,mkdir];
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

    x64_bind(a,clock);
    x64_mov_ri32(a,RDI,6); // CLOCK_MONOTONIC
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

    // main(argc, argv). Copy the pointer vector and append an empty
    // environment rather than assuming anything about dyld's stack layout.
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
    x64_mov_mi32(a,true,RDI,8,0);
    a.code.push(0xe9);
    m.guest = a.code.len;
    binary::write_u32le(a.code,0);
    x64_patch_fixups_pic(a,0,0,0);
}

fn tool_image(m: ToolImports&, image: const u8[:], out: u8[>..]&) -> bool {
    if image.len < 4096 || image.len > 0x7fff0000 || binary::u16le(image,56) != 3 { return false; }
    let entry = (binary::u64le(image,24) as i64)-0x401000;
    let size = image.len-4096;
    let reloc = (320+size+7)& -8;
    let symbols = reloc + 8*m.calls.len;
    let strings = symbols + 16*(1+m.calls.len);
    out.resize(320,0);
    // MH_OBJECT, CPU_TYPE_X86_64, one code section, build version,
    // symbol table and dynamic symbol table.
    tool_patch(out,0,0xfeedfacf);
    tool_patch(out,4,0x01000007);
    tool_patch(out,8,3);
    tool_patch(out,12,1);
    tool_patch(out,16,4);
    tool_patch(out,20,280);
    tool_patch(out,24,0x2000);
    tool_patch(out,32,0x19);
    tool_patch(out,36,152);
    tool_patch(out,64,size);
    tool_patch(out,72,320);
    tool_patch(out,80,size);
    tool_patch(out,88,7);
    tool_patch(out,92,5);
    tool_patch(out,96,1);
    for c,i in "__text" { out[104+i] = c; }
    for c,i in "__TEXT" { out[120+i] = c; }
    tool_patch(out,144,size);
    tool_patch(out,152,320);
    tool_patch(out,156,4);
    tool_patch(out,160,reloc);
    tool_patch(out,164,m.calls.len);
    tool_patch(out,168,0x400);
    tool_patch(out,184,0x32);
    tool_patch(out,188,24);
    tool_patch(out,192,1);
    tool_patch(out,196,0xc0000);
    tool_patch(out,200,0xc0000);
    tool_patch(out,208,2);
    tool_patch(out,212,24);
    tool_patch(out,216,symbols);
    tool_patch(out,220,m.calls.len+1);
    tool_patch(out,224,strings);
    tool_patch(out,228,m.names.len);
    tool_patch(out,232,11);
    tool_patch(out,236,80);
    tool_patch(out,252,1);
    tool_patch(out,256,1);
    tool_patch(out,260,m.calls.len);
    out.append(image[4096..]);
    tool_patch(out,320+m.guest,entry-(m.guest+4));
    out.resize(strings,0);
    tool_patch(out,symbols,1);
    tool_patch(out,symbols+4,0x10f);
    tool_patch(out,symbols+8,m.startup);
    for pos,i in m.calls {
        let r = reloc+8*(m.calls.len-i-1);
        tool_patch(out,r,pos);
        tool_patch(out,r+4,0x2d000000+i+1); // X86_64_RELOC_BRANCH, ext, pcrel
        tool_patch(out,symbols+16*(i+1),m.offsets[i]);
        tool_patch(out,symbols+16*(i+1)+4,1);
    }
    out.append(m.names);
    return true;
}
