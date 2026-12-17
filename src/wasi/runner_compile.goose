namespace wwasi;

import runtime.store;
import aot.serialized;
import aot.store_compile;
import aot.store_incremental;
import wasi.store_cache;

fn runner_module(eng: wrt::Engine&, raw: const u8[:], profile: waot::StoreProfile,
                 out: u8[>..]&, error: u8[>..]&) -> waot::CompileOutcome {
    var session = waot::StoreSession {};
    return waot::compile_validated_store(session,eng,raw,profile,out,error,false,[],[],"");
}

fn runner_image(raw: const u8[:], profile: waot::StoreProfile, out: u8[>..]&, error: u8[>..]&,
                dir: i64, serialized: bool, component: bool) -> waot::CompileOutcome {
    if serialized {
        if compile_cached(raw,profile,out,error,dir,component) { return waot::CompileOutcome.Compiled; }
        return waot::CompileOutcome.Failed;
    }
    var session = waot::StoreSession {};
    return waot::try_store_compile(session,raw,profile,out,error,component,[],[],"");
}
