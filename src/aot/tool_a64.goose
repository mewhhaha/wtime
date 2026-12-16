namespace waot;

import types.error;
import decode.module;
import aot.pgo;
import tool_platform;
import aot.a64_codegen;
import aot.a64_asm;

fn tool_compile(m: const wdec::Module&, numbers: const u8[:], process: const u8[:], imports: ToolImports&, image: u8[>..]&) -> wtype::Error {
    var host = A64Asm {};
    var pgo = Pgo {};
    tool_prefix(host,imports);
    if !a64_patch(host) { return wtype::err_new(wtype::ErrorKind.Link,"invalid tool prefix"); }
    return compile_aarch64_elf(m,false,numbers,process,pgo,image,false,false,false,host.words);
}
