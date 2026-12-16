import std;
import os;
import aot.serialized;
import aot.a64_store;

fn main() {
    let argv = args();
    if argv.len < 3 || argv.len > 5 { exit(2); }
    var target = waot::StoreTarget.LinuxA64;
    if argv.len >= 4 {
        if argv[3] == "aarch64-macos" { target = waot::StoreTarget.MacA64; }
        else if argv[3] != "aarch64-linux" { exit(2); }
    }
    var profile = waot::StoreProfile {};
    if argv.len == 5 {
        if argv[4] == "spectre" { profile.spectre = true; }
        else if argv[4] == "fuel" { profile.fuel = true; }
        else if argv[4] == "epoch" { profile.epoch = true; }
        else if argv[4] != "default" { exit(2); }
    }
    var raw: u8[>..] = [];
    var out: u8[>..] = [];
    var error: u8[>..] = [];
    if !read_file(argv[1],raw) { exit(2); }
    if !waot::arm_store_precompile(raw,profile,out,error,target) { write_stderr(error); exit(1); }
    if !write_file(argv[2],out) { exit(2); }
}
