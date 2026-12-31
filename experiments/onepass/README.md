# onepass: wtime's x64 compiler rebuilt small

An experiment, not a replacement. It asks whether `wtime-aot` could be rebuilt
from scratch with less code, more predictable speed and faster compiles. It
takes a Wasm module from goosew and writes a standalone Linux x64 program, like
`wtime-aot module.wasm -o program`.

Everything is Goose, about 4,000 lines, the runtime of the compiled programs
included. wtime's x64 generator alone is 58,000 lines (`src/aot/**/x64_*.goose`),
but does much more: see "What is missing".

```
./build.sh                      # needs goosew and wtime-aot, writes build/onepass
build/onepass module.wasm -o program [--jobs N] [--time]
python3 -B check.py --count 50  # random programs against wtime-aot
```

## Design

One path for every program. Nothing depends on the size of the module or of a
function, and no pattern of a particular algorithm is recognized. Each function
goes through five linear passes and is then forgotten:

1. **Scan** (`build.goose`): which variables each loop assigns.
2. **Build** (`build.goose`, `ir.goose`): Wasm bytes become optimized SSA code
   directly. Constant folding, common values, known conditions, moving work out
   of loops, reuse of loaded values and removal of address checks all happen
   while a value is made, so there is never an unoptimized version to clean up.
   Phis are made only when a variable is read.
3. **Lifetimes** (`alloc.goose`), backwards: drops dead values, folds loads and
   shifts into the instructions that use them, finds where each value ends.
4. **Allocate** (`alloc.goose`), forwards: each value gets one place for its
   whole life, a register or a stack slot. The denser value keeps the register.
5. **Emit** (`emit.goose`): x64 code, loop conditions at the end of loops, code
   that fails at the end of the function.

Other choices that keep it small:

- The memory is always at address 2^40, so its base is also the limit that
  addresses are compared with. An access needs a check only if the address may
  be 2^43 or more. What lies past the end faults.
- Faults are traps. `ud2`, `hlt`, `int3` and a failed division each mean one
  kind of trap, and the signal handler reports it.
- A v128 is two i64 values.
- The program's segments in the ELF file are its initial memory, so nothing
  runs before the program does.
- The runtime (`host.goose`) is a Goose program that onepass compiles too.
  `host.bin` is that code, and is copied into each program.
- With several jobs, forked processes take chunks of functions and write into
  shared arrays. The result is the same for any number of jobs.

## Numbers

Against wtime-aot built from main at 6ea8dce (2026-12-31, newer than v0.18.59)
on a cloud machine with 4 cores. onepass is compiled by itself.

Compile time in ms, best of 4 to 7, and size of the program:

| Program | Wasm | wtime, 1 job | onepass, 1 job | wtime, 4 jobs | onepass, 4 jobs | wtime size | onepass size |
|---|--:|--:|--:|--:|--:|--:|--:|
| sieve | 5 KB | 9.7 | 1.7 | 9.6 | 1.8 | 29 KB | 46 KB |
| tour | 19 KB | 18.0 | 2.8 | 16.0 | 2.5 | 51 KB | 63 KB |
| goose-crypto's benchmark | 104 KB | 44.8 | 7.0 | 23.2 | 3.9 | 163 KB | 172 KB |
| goose-codecs' benchmark | 384 KB | 103 | 17.7 | 42.4 | 8.0 | 615 KB | 523 KB |
| goosew | 7.0 MB | 965 | 432 | 282 | 136 | 10.8 MB | 10.1 MB |
| scriptw | 14.1 MB | 1,452 | 879 | 472 | 255 | 21.6 MB | 23.2 MB |

With one job that is 46 to 67 ns per byte of Wasm for the four larger ones with
onepass, and 103 to 430 ns with wtime. wtime also validates the module, which
onepass doesn't. Peak memory for goosew with one job is 21 MB against 65 MB.
Building onepass from its source takes about 50 ms: goosew needs about 40 and
onepass, with four jobs, 6.

Run time, onepass divided by the other (above 1 is slower):

| | wtime | Clang -O2, x86-64-v3 |
|---|--:|--:|
| goose-crypto, 23 benchmarks, average | 1.2 | 1.26 |
| best and worst of them | 0.86 to 1.90 | 0.86 to 2.00 |
| the same inside a 3 MB program | 0.93 | not measured |
| gzip pack, unpack | 1.43, 2.44 | 1.26, 1.22 |
| Brotli pack, unpack | 1.23, 1.30 | 1.49, 1.37 |
| Zstandard pack, unpack | 1.33, 1.50 | 1.38, 1.54 |
| goosew compiling itself | 0.99 | not measured |

Timings on this machine vary by about 10% from run to run.

- wtime's largest leads come from loops that it recognizes: CRC-32 one byte at
  a time (gzip), and loops over arrays that it runs with vectors (Argon2, the
  tables in Ed25519 signing).
- "Inside a 3 MB program" is the crypto benchmark with 30 copies of its own
  functions added, never called. wtime takes its size limits from the module, so
  HMAC-SHA-1 then runs 1.78 times slower than before, Argon2 1.63 and ChaCha20
  1.35, although wtime leaves the copies out of the program. onepass makes the
  same code either way.

## Checks

- The ten examples, the codecs and the crypto benchmark give the same results.
- onepass compiles itself to the same bytes that wtime's build of it makes.
- goosew built by onepass compiles itself to the same bytes as goosew built by
  wtime.
- About 1,200 random programs (`check.py`), over 400 of them made to trap,
  agree with wtime-aot after the last fix. Such programs found several wrong
  results on the way, the last one only after hundreds had passed, so more are
  likely to be left.

## What is missing

- **Validation.** A malformed module can crash the compiler or give a wrong
  program. This must come first before anyone else's Wasm goes in.
- Most SIMD instructions: only splat, lane, load, store and constants work.
- Several memories, threads and atomics, GC, exceptions,
  continuations, passive segments. `return_call` is an ordinary call and return.
  Modules with a 32-bit memory compile but are hardly tested.
- Shared libraries, embedding, component and Store interfaces, snapshots, debug
  information, profiles.
- ARM64, macOS, Windows and the C backend.
- In the runtime: only what goosew's own programs import so far, without the
  permission options (`--allow-files` and so on). A program may do everything.
- The runtime is always included whole (30 KB), and functions that are never
  called stay in the program. goosew leaves those out already.
