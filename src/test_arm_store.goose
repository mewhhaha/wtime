import std;
import binary;
import aot.a64_asm;
import aot.a64_library;
import aot.a64_store_wait;
import aot.elf;
import os;
import aot.serialized;
import aot.a64_store;

// Expose the resident callbacks to the Linux test driver so independent
// host threads can use the same queue, including mixed-width waiters.
fn wait_library(path: const u8[:]) {
    var a = waot::A64Asm {};
    var names: u8[>..] = [];
    var syms: waot::ElfSym[>..] = [];
    waot::a64_symbol(a,names,syms,"store_wait");
    waot::a64_resident_wait(a);
    waot::a64_symbol(a,names,syms,"store_notify");
    waot::a64_resident_notify(a);
    if !waot::a64_patch(a,false,0,waot::ELF_ARM_GAP) { exit(1); }
    var text: u8[>..] = [];
    for w in a.words { binary::write_u32le(text,w); }
    syms[1].size = (text.len as u64)-syms[1].code_off;
    var out: u8[>..] = [];
    waot::emit_cdylib_elf64(waot::EM_AARCH64,text,a.rodata,names,syms,out);
    if !write_file(path,out) { exit(2); }
}

fn main() {
    let argv = args();
    if argv.len < 3 || argv.len > 5 { exit(2); }
    if argv.len == 3 && argv[1] == "--wait-library" { wait_library(argv[2]); return; }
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
        else if argv[4] == "debug" { profile.debug_info = true; }
        else if argv[4] != "default" { exit(2); }
    }
    var raw: u8[>..] = [];
    var out: u8[>..] = [];
    var error: u8[>..] = [];
    if !read_file(argv[1],raw) { exit(2); }
    if !waot::arm_store_precompile(raw,profile,out,error,target) { write_stderr(error); exit(1); }
    if !write_file(argv[2],out) { exit(2); }
}
