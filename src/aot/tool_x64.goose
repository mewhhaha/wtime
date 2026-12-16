namespace waot;

import types.error;
import decode.module;
import aot.pgo;
import tool_platform;
import aot.x64_codegen;
import aot.x64_asm;

fn tool_compile(m: const wdec::Module&, numbers: const u8[:], process: const u8[:], imports: ToolImports&, image: u8[>..]&) -> wtype::Error {
    var host = X64Asm {};
    tool_prefix(host,imports);
    return compile_x64_with_linker(m,false,false,numbers,process,null,image,
        "","",false,false,false,null,[],2,null,false,host.code) {
        asm, module, imp, trap, init, functions => -1 as i64
    };
}
