namespace wwasi;

import runtime.store;
import aot.serialized;
import aot.a64_store;

fn runner_module(eng: wrt::Engine&, raw: const u8[:], profile: waot::StoreProfile,
                 out: u8[>..]&, error: u8[>..]&) -> waot::CompileOutcome {
    if waot::arm_store_emit(eng,profile,out,true) { return waot::CompileOutcome.Compiled; }
    return waot::CompileOutcome.Unsupported;
}

fn runner_image(raw: const u8[:], profile: waot::StoreProfile, out: u8[>..]&, error: u8[>..]&,
                dir: i64, serialized: bool, component: bool) -> waot::CompileOutcome {
    if dir >= 0 { error.append("native Store cache unavailable on ARM64"); return waot::CompileOutcome.Failed; }
    let status = waot::arm_store_compile_image(raw,profile,out,error,!serialized);
    if serialized && status == waot::CompileOutcome.Unsupported { return waot::CompileOutcome.Failed; }
    return status;
}
