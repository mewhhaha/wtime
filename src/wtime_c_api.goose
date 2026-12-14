import c_api.scalar;

// Preserve the original scalar Wasm entrypoint. The Linux C library
// reserves wtime_instance_new for the three-argument public ABI.
export fn wtime_instance_new(mod_id: i64) -> i64 {
    return wcapi::wtime_scalar_instance_new(mod_id);
}

fn main() {
    let _ = wcapi::wtime_engine_init_default();
}
