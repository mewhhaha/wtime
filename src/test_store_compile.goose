import std;
import os;
import binary;
import aot.serialized;
import aot.store_compile;
import runtime.digest;

// Exercise the embedding API with either ModuleVersionStrategy::None
// or an explicit sequence of little-endian definition ordinals.
fn main() {
    let argv = args();
    if argv.len != 3 && argv.len != 4 { exit(2); }
    let profile = waot::StoreProfile {};
    var raw: u8[>..] = [];
    var elf: u8[>..] = [];
    var error: u8[>..] = [];
    if !read_file(argv[1],raw) { exit(2); }
    var order: u32[>..] = [];
    if argv.len == 4 {
        var data: u8[>..] = [];
        if !read_file(argv[3],data) || data.len%4 != 0 { exit(2); }
        for i in data.len/4 { order.push(binary::u32le(data,i*4)); }
    }
    if !waot::store_compile(raw,profile,elf,error,false,order) { write_stderr(error); exit(1); }
    var version: u8[>..] = [];
    waot::store_version(profile,version,argv.len == 3);
    var hash: u8[>..] = [];
    wrt::sha256(raw,hash);
    var out: u8[>..] = [];
    if !waot::write_module_image(out,elf,version,hash,0) || !write_file(argv[2],out) { exit(2); }
}
