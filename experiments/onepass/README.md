# onepass: wtime's x64 compiler rebuilt small

An experiment, not a replacement. It asks whether `wtime-aot` could be rebuilt
from scratch with less code, more predictable speed and faster compiles. It
takes a Wasm module from goosew and writes a standalone Linux x64 program, like
`wtime-aot module.wasm -o program`.

Everything is Goose, about 4,000 lines, the runtime of the compiled programs
included. wtime's x64 generator alone is 57,000 lines (`src/aot/**/x64_*.goose`),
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

Against wtime-aot v0.18.59 on a cloud machine with 4 cores (2026-12-31).
onepass is compiled by itself.

Compile time in ms, best of 5 or more, and size of the program:

| Program | Wasm | wtime, 1 job | onepass, 1 job | wtime, 4 jobs | onepass, 4 jobs | wtime size | onepass size |
|---|--:|--:|--:|--:|--:|--:|--:|
| sieve | 5 KB | 8.4 | 1.8 | 8.1 | 2.0 | 29 KB | 46 KB |
| tour | 19 KB | 15.6 | 2.9 | 14.0 | 2.7 | 51 KB | 63 KB |
| goose-crypto's benchmark | 104 KB | 40.6 | 8.5 | 23.6 | 4.6 | 163 KB | 172 KB |
| goose-codecs' benchmark | 384 KB | 108 | 21.4 | 43.7 | 8.5 | 590 KB | 523 KB |
| goosew | 7.0 MB | 852 | 429 | 310 | 137 | 10.7 MB | 10.1 MB |
| scriptw | 14.1 MB | 1,429 | 845 | 469 | 261 | 21.6 MB | 23.2 MB |

Per byte of Wasm that is 56 to 82 ns for the four larger ones with onepass, and
101 to 390 ns with wtime. Peak memory for goosew with one job is 21 MB against
65 MB. Building onepass from its source takes about 50 ms:
goosew needs about 40 and onepass, with four jobs, 6.

Run time, onepass divided by the other (above 1 is slower):

| | wtime | Clang -O2, x86-64-v3 |
|---|--:|--:|
| goose-crypto, 23 benchmarks, average | 1.19 | 1.26 |
| best and worst of them | 0.86 to 1.80 | 0.86 to 2.00 |
| the same inside a 3 MB program | 1.02 | not measured |
| gzip pack, unpack | 1.32, 1.94 | 1.19, 1.08 |
| Brotli pack, unpack | 1.06, 1.23 | 1.45, 1.32 |
| Zstandard pack, unpack | 1.10, 1.12 | 1.27, 1.26 |
| goosew compiling itself | 0.96 | not measured |

Timings on this machine vary by about 10% from run to run.

- wtime's lead comes mostly from loops that it recognizes: CRC-32 one byte at a
  time (gzip unpack), and loops over arrays that it runs with vectors (Argon2,
  the tables in Ed25519 signing). The rest of the code is close.
- "Inside a 3 MB program" is the crypto benchmark with 30 copies of its own
  functions added, never called. wtime takes its size limits from the module, so
  Argon2 then runs 1.69 times slower than before, HMAC-SHA-1 1.33 and Ed25519
  signing 1.18, although wtime leaves the copies out of the program. onepass
  makes the same code either way.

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
