# onepass: wtime's x64 compiler rebuilt small

An experiment, not a replacement. It asks whether `wtime-aot` could be rebuilt
from scratch with less code, more predictable speed and faster compiles. It
takes a Wasm module from goosew and writes a standalone Linux x64 program, like
`wtime-aot module.wasm -o program`.

Everything is Goose, about 6,000 lines, the runtime of the compiled programs
included. wtime's x64 generator alone is 58,000 lines (`src/aot/**/x64_*.goose`),
but does much more: see "What is missing".

```
./build.sh                      # needs goosew and wtime-aot, writes build/onepass
build/onepass module.wasm -o program [--jobs N] [--time] [--trust]
python3 -B check.py --count 50  # random programs against wtime-aot, see --kind
```

The compiled programs need a processor with AVX2, BMI and PCLMULQDQ (x86-64-v3
and carry-less multiplication, so about 2013 or later).

## Design

One path for every program. Nothing depends on the size of the module or of a
function. Each function goes through linear passes and is then forgotten:

1. **Scan** (`scan.goose`): checks that the body is valid, and notes which
   variables each loop sets. Instructions that aren't supported are refused here.
2. **Build** (`build.goose`, `fold.goose`, `range.goose`, `ir.goose`): Wasm
   bytes become optimized SSA code directly. Constant folding, common values,
   known conditions, value ranges, moving work out of loops, reuse of loaded
   values and removal of address checks all happen while a value is made, so
   there is never an unoptimized version to clean up. Phis are made only when a
   variable is read.
3. **Loops** (`vector.goose`): counted loops that combine arrays word by word
   run four words at a time. Loops that compute a CRC one byte at a time, found
   by what they do with their table, use carry-less multiplication.
4. **Sums** (`refine.goose`): long sums are reordered so that the value that is
   ready last is added last.
5. **Lifetimes** (`alloc.goose`), backwards: drops dead values, folds loads,
   shifts, masks and carries into the instructions that use them, finds where
   each value ends.
6. **Allocate** (`alloc.goose`), forwards: each value gets one place for its
   whole life, a register or a stack slot. The denser value keeps the register,
   and can lend it where it isn't used itself.
7. **Emit** (`emit.goose`): x64 code. Blocks are ordered by how often they are
   likely to run, loop conditions go to the end of loops, and conditions with
   several parts jump once per part. A function saves registers only behind the
   first tests that end it early.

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
  `host.bin` is that code. A program gets only the functions of it that its
  imports can reach.
- Compiled programs take the same options as wtime-aot's before their own
  arguments: `--allow-files DIR`, `--allow-env NAME`, `--allow-fork`,
  `--no-clock`, `--clock-coarsen-ns N`, `--output-limit N`. Without them a
  program reaches no files and no variables. `--trust` makes a program that may
  do everything and has no options, for tools such as onepass and goosew.
- With several jobs, forked processes take chunks of functions and write into
  shared arrays. The result is the same for any number of jobs.

## Numbers

Against wtime-aot built from main at dfa6d7d (2026-12-31, newer than v0.18.59)
on a cloud machine with 4 cores. onepass is compiled by itself.

Compile time in ms, best of 6, and size of the program:

| Program | Wasm | wtime, 1 job | onepass, 1 job | wtime, 4 jobs | onepass, 4 jobs | wtime size | onepass size |
|---|--:|--:|--:|--:|--:|--:|--:|
| sieve | 5 KB | 11.0 | 3.7 | 10.7 | 3.8 | 29 KB | 29 KB |
| tour | 19 KB | 18.6 | 4.9 | 16.9 | 4.6 | 51 KB | 55 KB |
| goose-crypto's benchmark | 108 KB | 53 | 13 | 26 | 6.8 | 283 KB | 147 KB |
| goose-codecs' benchmark | 384 KB | 123 | 33 | 46 | 12 | 615 KB | 469 KB |
| goosew | 6.9 MB | 932 | 472 | 297 | 176 | 10.7 MB | 9.1 MB |
| scriptw | 14.1 MB | 1,000 | 956 | 451 | 313 | 21.6 MB | 21.2 MB |

Both check the module first. Peak memory for goosew with one job is 21 MB
against 65 MB.

Run time, onepass divided by the other (above 1 is slower):

| | wtime | Clang -O2, x86-64-v3 |
|---|--:|--:|
| goose-crypto, 22 benchmarks, average | 0.98 | 1.05 |
| best and worst of them | 0.79 to 1.10 | 0.92 to 1.29 |
| the same inside a 3 MB program | 0.83 | not measured |
| gzip pack, unpack | 0.91, 1.00 | 0.81, 0.52 |
| Brotli pack, unpack | 1.08, 0.98 | 1.31, 1.10 |
| Zstandard pack, unpack | 0.91, 0.98 | 1.07, 1.03 |
| goosew compiling itself | 0.92 | not measured |
| 11 small general benchmarks, average | 1.00 | not measured |
| best and worst of them | 0.93 to 1.11 | not measured |

Timings on this machine vary by 5 to 20% from run to run, so a single row within
a few percent of 1 says little.

- Still slower than wtime: Brotli packing, and SHA-2 on long inputs. For a
  SHA-256 loop wtime unrolls the rounds, which onepass never does.
- "Inside a 3 MB program" is the crypto benchmark with 30 copies of its own
  functions added, never called. wtime takes its size limits from the module, so
  its code gets slower there: Argon2 1.70 times, HMAC-SHA-1 1.62, Ed25519 signing
  1.38. onepass makes the same code either way.

## Checks

- 1,443 Goose programs from the tests of goosew and the Goose libraries, compiled
  with both and run with and without permissions: 1,428 do the same. In 11 of the other 15 wtime
  returns 0 from `bench_barrier` in standalone programs, so their benchmarks do
  nothing there. The rest print clock readings, or differ in the wording of a
  trap.
- The codecs and the crypto benchmark give the same results.
- onepass compiles itself, and goosew built by onepass compiles itself, to the
  same bytes that wtime's builds of them make.
- 3,000 random programs of five kinds (`check.py`) agree with wtime-aot after the
  last fix. Such programs found several wrong results on the way. Each new kind
  found faults that the older ones had missed, so a few are likely to be left.
- 46,000 damaged modules: onepass accepts only what V8 accepts too, except for
  two that ask for more memory than V8 allows, and it never crashed.

## What is missing

- Most SIMD instructions: only splat, lane, load, store and constants work.
- Several memories, threads and atomics, GC, exceptions, continuations, passive
  segments. `return_call` is an ordinary call and return, so it uses stack.
  Modules with a 32-bit memory compile but are hardly tested.
- Shared libraries, embedding, component and Store interfaces, snapshots, debug
  information, profiles, WASI.
- ARM64, macOS, Windows and the C backend.
- In the runtime: `--timing-json`, sending work between forks, reading a part of
  a file, waiting for input. A program that imports something missing is refused.
- wtime's own test suite hasn't been run against it.
