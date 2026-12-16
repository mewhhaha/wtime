namespace wwasi;

import runtime.store;
import aot.serialized;
import aot.a64_store;
import wasi.store_cache;

fn runner_module(eng: wrt::Engine&, raw: const u8[:], profile: waot::StoreProfile,
                 out: u8[>..]&, error: u8[>..]&) -> waot::CompileOutcome {
    if waot::arm_store_emit(eng,profile,out,true) { return waot::CompileOutcome.Compiled; }
    return waot::CompileOutcome.Unsupported;
}

fn runner_image(raw: const u8[:], profile: waot::StoreProfile, out: u8[>..]&, error: u8[>..]&,
                dir: i64, serialized: bool, component: bool) -> waot::CompileOutcome {
    if serialized {
        if compile_cached(raw,profile,out,error,dir,component) { return waot::CompileOutcome.Compiled; }
        return waot::CompileOutcome.Failed;
    }
    return waot::arm_store_compile_image(raw,profile,out,error,true);
}
