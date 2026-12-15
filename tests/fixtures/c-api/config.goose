// Private view for the original WASI configuration unit test. This
// entrypoint is never used to build the public library.
import c_api.wasi_config;
import c_api.native;

export fn test_wasi_field(cfg: u64, index: u64) -> u64 {
    let offsets: u64[8] = [wcapi::INHERIT_IN,wcapi::OUT_MODE,wcapi::ERR_MODE,
        wcapi::NETWORK,wcapi::HAS_BUDGET,wcapi::BUDGET,wcapi::HAS_TICKS,wcapi::EPOCH_TICKS];
    return wcapi::get_option(cfg,offsets[index]);
}

// Return the length as well as the bytes. A null buffer differs from
// a configured empty stream.
export fn test_wasi_input(cfg: u64, dest: u64, capacity: u64) -> i64 {
    if wcapi::get_option(cfg,wcapi::INPUT) == 0 { return -1; }
    var buf: u8[>..] = [];
    wcapi::read_option(cfg,wcapi::INPUT,buf);
    if buf.len > 0 && (buf.len as u64) <= capacity { wcapi::copy_out(dest,buf); }
    return buf.len;
}

fn main() {}
