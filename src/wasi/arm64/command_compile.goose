namespace wwasi;

import aot.serialized;
import wasi.command_platform;
import aot.a64_store;

fn compile_command(raw: const u8[:], profile: waot::StoreProfile, image: u8[>..]&, error: u8[>..]&) -> bool {
    return waot::arm_store_compile_image(raw,profile,image,error,true) == waot::CompileOutcome.Compiled;
}

fn compile_cache_image(raw: const u8[:], profile: waot::StoreProfile, image: u8[>..]&, error: u8[>..]&, component: bool) -> bool {
    return waot::arm_store_compile_image(raw,profile,image,error,false) == waot::CompileOutcome.Compiled;
}
