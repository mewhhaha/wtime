namespace waot;

import std;
import binary;
import aot.elf;
import aot.embedding_layout;

// Static and desktop hosts use the very same position-independent machine
// code as the private embedding ELF linker. Reuse its resolved internal
// branches, jump tables and constants. Ask the platform assembler only for
// relocations against external procedures and the writable per-library state.
fn embedding_span(obj: const EmbeddingObject&, out: u8[>..]&, at: i64&, end: i64) {
    if end < at || end > obj.code { exit(1); }
    if at != end { format(out,".incbin \"library.so\", ",obj.file+at,", ",end-at,"\n"); }
    at = end;
}

fn embedding_asm(obj: const EmbeddingObject&, image: const u8[:], out: u8[>..]&) {
    let arm = obj.arm;
    let mac = obj.mac;
    let win = obj.windows;
    if mac { out.append(".zerofill __DATA,__bss,Lwt_state,16384,12\n"); }
    else {
        out.append(".bss\n.p2align 12\n.Lwt_state:\n.zero 16384\n");
        if win { out.append(".Lwt_linear:\n.zero 64\n"); }
    }
    out.append(".text\n.p2align 12\n");
    let state = if mac { "Lwt_state" } else { ".Lwt_state" };
    // These are ordered lists from the trusted bootstrap emitters. Merge
    // them by offset so every instruction keeps exactly its original size.
    var at: i64 = 0;
    var symbol: i64 = 0;
    var call: i64 = 0;
    var bss: i64 = 0;
    var linear: i64 = 0;
    while symbol < obj.symbols.len || call < obj.calls.len || bss < obj.state.len || linear < obj.linear.len {
        let sp = if symbol < obj.symbols.len { obj.symbols[symbol].code_off as i64 } else { obj.code };
        let cp = if call < obj.calls.len { obj.calls[call] } else { obj.code };
        let bp = if bss < obj.state.len { obj.state[bss] } else { obj.code };
        let lp = if linear < obj.linear.len { obj.linear[linear] } else { obj.code };
        if sp <= cp && sp <= bp && sp <= lp {
            embedding_span(obj,out,at,sp);
            let sym = obj.symbols[symbol];
            let name = obj.names[sym.name_start..sym.name_start+sym.name_len];
            for c in name {
                if c != 95 && !(c >= 65 && c <= 90) && !(c >= 97 && c <= 122) && !(c >= 48 && c <= 57) { exit(1); }
            }
            if !mac && !win { format(out,".type ",name,",%function\n.size ",name,",",sym.size,"\n"); }
            let prefix = if mac { "_" } else { "" };
            format(out,".globl ",prefix,name,"\n",prefix,name,":\n");
            symbol += 1;
        } else if cp <= bp && cp <= lp {
            embedding_span(obj,out,at,cp);
            let start = obj.offsets[call];
            var end = start;
            while obj.imports[end] != 0 { end += 1; }
            let name = obj.imports[start..end];
            if win {
                let libs: const u8[:][5] = ["kernel32","shell32","bcrypt","ntdll","ws2_32"];
                format(out,"# import ",libs[obj.libraries[call]]," ",name,"\n");
                format(out,"callq *__imp_",name,"(%rip)\n");
                at += 6;
            } else if arm {
                format(out,"bl ",name,"\n");
                at += 4;
            } else {
                format(out,"callq ",name,"\n");
                at += 5;
            }
            call += 1;
        } else {
            let is_linear = lp < bp;
            let pos = if is_linear { lp } else { bp };
            embedding_span(obj,out,at,pos);
            if arm {
                // arm_c_wrapper always loads the context into x26.
                if (binary::u32le(image,obj.file+pos)&0x9f00001f) != 0x9000001a { exit(1); }
                if mac { out.append("adrp x26, Lwt_state@PAGE\nadd x26, x26, Lwt_state@PAGEOFF\n"); }
                else { out.append("adrp x26, .Lwt_state\nadd x26, x26, :lo12:.Lwt_state\n"); }
                at += 8;
            } else {
                let i = obj.file+pos;
                if (image[i]&0xfb) != 0x48 || image[i+1] != 0x8d || (image[i+2]&0xc7) != 5 { exit(1); }
                let reg = ((image[i]&4)<<1) | ((image[i+2]>>3)&7);
                let regs: const u8[:][16] = ["rax","rcx","rdx","rbx","rsp","rbp","rsi","rdi",
                    "r8","r9","r10","r11","r12","r13","r14","r15"];
                format(out,"leaq ",if is_linear { ".Lwt_linear" } else { state },"(%rip), %",regs[reg],"\n");
                at += 7;
            }
            if is_linear { linear += 1; } else { bss += 1; }
        }
    }
    embedding_span(obj,out,at,obj.code);
    if obj.gap != 0 { format(out,".zero ",obj.gap,"\n"); }
    if obj.ro_len > 0 { format(out,".incbin \"library.so\", ",obj.ro_file,", ",obj.ro_len,"\n"); }
    if !mac && !win { out.append(".section .note.GNU-stack,\"\",%progbits\n"); }
}
