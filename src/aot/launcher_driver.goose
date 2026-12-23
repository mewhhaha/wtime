namespace wbuild;

import std;
import aot.options;


// Linux uses the launcher to stage sources and run host compilers. Keep
// OS process creation out of the public, portable compiler module.
root struct Toolchain {
    stage: u8[>..] = [],
    identity: u8[>..] = [],
}

fn identify(s: Toolchain&, o: const waot::Options&, cache: u8[>..]&,
            cpu: const u8[:], start: i64) { exit(1); }
fn cleanup(s: Toolchain&) {}
fn finish(s: Toolchain&, o: const waot::Options&, cpu: const u8[:], opt: u8,
          dest: const u8[:], start: i64) { exit(1); }
fn default_program() -> const u8[:] { return DEFAULT_BACKEND; }
