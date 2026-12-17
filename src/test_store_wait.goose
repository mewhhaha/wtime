// Expose the same two Linux x64 callbacks installed by store_enter to a
// native test harness that runs multiple OS threads.
import std;
import os;
import aot.x64_asm;
import aot.elf;
import aot.x64_store_wait;

fn main() {
    let argv = args();
    if argv.len != 2 { exit(2); }
    var a = waot::X64Asm {};
    waot::store_wait(a);
    let at = a.code.len as u64;
    waot::store_notify(a);
    waot::x64_patch_fixups_pic(a,0,0,0);
    var syms: waot::ElfSym[>..] = [];
    syms.push(waot::ElfSym { 0,7,0,at });
    syms.push(waot::ElfSym { 7,9,at,(a.code.len as u64)-at });
    var out: u8[>..] = [];
    waot::emit_cdylib_elf64(waot::EM_X86_64,a.code,a.rodata,"wt_waitwt_notify",syms,out);
    if !write_file(argv[1],out) { exit(3); }
}
