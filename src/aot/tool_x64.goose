namespace waot;

import types.error;
import decode.module;
import aot.pgo;
import tool_platform;
import aot.x64_codegen;
import aot.x64_asm;
import aot.x64_host;

fn tool_compile(m: const wdec::Module&, numbers: const u8[:], process: const u8[:], imports: ToolImports&, image: u8[>..]&) -> wtype::Error {
    var host = X64Asm {};
    tool_prefix(host,imports);
    return compile_x64_with_linker(m,false,false,numbers,process,null,image,
        "","",false,false,false,null,[],2,null,false,host.code,x64_no_pieces) {
        asm, module, imp, trap, init, functions =>
        let ty = module.subtypes[imp.type_idx];
        var stub: i64 = -1;
        if wdec::mod_slice(module,imp.name_span) == "wt_windows_clock" &&
           wdec::mod_slice(module,imp.module_span) == "env" && ty.len1 == 1 && ty.len2 == 1 {
            stub = x64_new_label(asm);
            x64_bind(asm,stub);
            x64_mov_rm(asm,true,RDI,RSP,8);
            x64_xor_rr(asm,false,RSI,RSI);
            x64_mov_ri32(asm,RAX,0x10002);
            x64_syscall(asm);
            host_return(asm,1,true);
        }
        stub
    };
}
