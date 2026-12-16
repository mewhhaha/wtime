namespace wwasi;

import aot.serialized;
import wasi.store_machine;
import aot.store_compile;
import aot.store_incremental;

let COMMAND_ARM64 = false;

fn compile_command(raw: const u8[:], profile: waot::StoreProfile, image: u8[>..]&, error: u8[>..]&) -> bool {
    var session = waot::StoreSession {};
    return waot::try_store_compile(session,raw,profile,image,error,false,[],[],"") == waot::CompileOutcome.Compiled;
}

fn command_timer(timeout: i64) -> i64 {
    return watch_native_store(-1,timeout);
}
