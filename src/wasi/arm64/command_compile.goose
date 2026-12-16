namespace wwasi;

import aot.serialized;
import aot.a64_store;

let COMMAND_ARM64 = true;

fn compile_command(raw: const u8[:], profile: waot::StoreProfile, image: u8[>..]&, error: u8[>..]&) -> bool {
    return waot::arm_store_compile_image(raw,profile,image,error,true);
}

extern fn command_timer(timeout: i64) -> i64 = "wt_store_timer";
