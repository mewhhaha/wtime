import std;
import os;
import aot.serialized;
import aot.store_compile;
import runtime.digest;

// The CLI always uses default module versioning. Exercise the embedding
// API with the test engine's ModuleVersionStrategy::None as well.
fn main() {
    let argv = args();
    if argv.len != 3 { exit(2); }
    let profile = waot::StoreProfile {};
    var raw: u8[>..] = [];
    var elf: u8[>..] = [];
    var error: u8[>..] = [];
    if !read_file(argv[1],raw) { exit(2); }
    if !waot::store_compile(raw,profile,elf,error) { write_stderr(error); exit(1); }
    var version: u8[>..] = [];
    waot::store_version(profile,version,true);
    var hash: u8[>..] = [];
    wrt::sha256(raw,hash);
    var out: u8[>..] = [];
    if !waot::write_module_image(out,elf,version,hash,0) || !write_file(argv[2],out) { exit(2); }
}
