namespace waot;

import std;
import types.error;
import runtime.store;

fn format_compile_error(error: u8[>..]&, err: const wtype::Error&, stage: wrt::CompileStage) {
    error.append("wtime-aot x64 compile failed: ");
    if stage == wrt::CompileStage.Intern && err.kind == wtype::ErrorKind.Validation {
        format(error, "x64: ", err.msg);
        return;
    }
    if err.kind == wtype::ErrorKind.DisabledFeature || err.kind == wtype::ErrorKind.ResourceLimit {
        error.append("x64: ");
    } else {
        error.append("invalid wasm: ");
    }
    wtype::format_error(error,err);
}
