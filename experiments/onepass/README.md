# onepass: wtime's x64 compiler rebuilt small

An experiment, not a replacement. It asks whether `wtime-aot` could be rebuilt
from scratch with less code, more predictable speed and faster compiles. It
takes a Wasm module from goosew and writes a standalone Linux x64 program, like
`wtime-aot module.wasm -o program`, or a shared library with `--cdylib`.

Everything is Goose, about 8,200 lines, the runtime of the compiled programs
included. wtime's x64 generator alone is 58,000 lines (`src/aot/**/x64_*.goose`),
but does much more: see "What is missing".

```
./build.sh                      # needs goosew and wtime-aot, writes build/onepass
build/onepass module.wasm -o program [--jobs N] [--time] [--trust]
build/onepass module.wasm --host host.wasm -o program  # with a host module
build/onepass module.wasm --cdylib -o library.so       # the C interface of wtime's libraries, ABI 8
python3 -B check.py --count 50  # random programs against wtime-aot, see --kind
```

`check.py` prints how many programs agree, and all of them should. It ends with
1 if one doesn't. `library.py` uses libraries of both through the whole C interface.
`--kind throws`, `vectors` and `arrays` also need `wasm-tools`.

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
   values, reading a number at once that the program puts together from bytes,
   and removal of address checks all happen while a value is made, so
   there is never an unoptimized version to clean up. Phis are made only when a
   variable is read.
3. **Loops** (`vector.goose`): counted loops that combine arrays word by word
   run four words at a time. Loops that compute a CRC one byte at a time, found
   by what they do with their table, use carry-less multiplication.
4. **Refine** (`refine.goose`): an address `base + i * size` in a loop becomes a
   value of its own that moves along with `i`. Long sums are reordered so that the
   value that is ready last is added last. An `if` that only chooses between two
   values, each a step or two away, becomes a choice without a jump.
5. **Lifetimes** (`alloc.goose`), backwards: drops dead values, folds loads,
   shifts, masks and carries into the instructions that use them, finds where
   each value ends.
6. **Allocate** (`alloc.goose`), forwards: each value gets one place for its
   whole life, a register or a stack slot. The denser value keeps the register,
   and can lend it where it isn't used itself. Another value plus a constant
   that gets no register is computed again at each use.
7. **Emit** (`emit.goose`): x64 code. Blocks are ordered by how often they are
   likely to run, loop conditions go to the end of loops, and conditions with
   several parts jump once per part. A function saves registers only behind the
   first tests that end it early.

Other choices that keep it small:

- The memory is always at address 2^42, so its base is also the limit that
  addresses are compared with. An access needs a check only if the address may
  be 2^43 or more. What lies past the end faults.
- Faults are traps. `ud2`, `hlt`, `int3` and a failed division each mean one
  kind of trap, and the signal handler reports it.
- A v128 is one value in a float register, and nearly every vector instruction is
  one AVX instruction (`lanes.goose`). goosew also copies pairs of numbers as
  vectors. In functions that do no more than that a v128 is two i64 values, which
  need no trip through a vector register.
- A shared library (`shared.goose`) has the 23 functions of wtime's C interface.
  They are Goose too (`library.goose`), with a few lines of machine code to enter
  and leave the guest. The code of the guest is made like that of a program.
- With exceptions, a function tells its caller by the carry flag whether it
  returned or threw. A call then costs one more jump that isn't taken, and nothing
  has to be looked up when something is thrown. A module without tags has none of it.
- `return_call` is a jump if the arguments fit in registers. Otherwise it is an
  ordinary call and return, so it uses stack.
- A host module (`--host`) is compiled like the runtime, at an address of its own.
  Only the functions of it that the program can reach are kept.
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

Against wtime-aot v0.18.60 (2027-01-01) on a cloud machine with 4 cores. onepass is compiled by itself.

Compile time in ms, best of 6, and size of the program:

| Program | Wasm | wtime, 1 job | onepass, 1 job | wtime, 4 jobs | onepass, 4 jobs | wtime size | onepass size |
|---|--:|--:|--:|--:|--:|--:|--:|
| sieve | 5 KB | 9.1 | 2.7 | 9.2 | 2.8 | 28 KB | 28 KB |
| tour | 19 KB | 17 | 4.0 | 15 | 3.7 | 49 KB | 49 KB |
| goose-crypto's benchmark | 108 KB | 53 | 13 | 29 | 7.0 | 275 KB | 139 KB |
| goose-codecs' benchmark | 384 KB | 124 | 33 | 46 | 12 | 600 KB | 458 KB |
| goosew | 7.0 MB | 971 | 646 | 327 | 203 | 10.5 MB | 8.8 MB |
| scriptw | 14.1 MB | 1,244 | 1,193 | 572 | 393 | 21.1 MB | 20.7 MB |

goose-surf's programs, with their host module and two processors (ms, the flags of
its build script):

| Program | wtime | onepass |
|---|--:|--:|
| ks-engine, `--whole-program` | 4,272 | 493 |
| ks-serve | 329 | 243 |
| es, `--whole-program` | 1,115 | 151 |

scriptw's small JavaScript programs compile in about 10 ms against 50.

Both check the module first. Peak memory for goosew with one job is 21 MB
against 65 MB.

Run time, onepass divided by the other (above 1 is slower), with wtime from the
newer main at 81b1b9c:

| | wtime | Clang -O2, x86-64-v3 |
|---|--:|--:|
| goose-crypto, 22 benchmarks, average | 0.99 | 1.05 |
| best and worst of them | 0.79 to 1.10 | 0.96 to 1.19 |
| the same inside a 3 MB program | 0.83 | not measured |
| gzip pack, unpack | 0.93, 1.00 | 0.83, 0.53 |
| Brotli pack, unpack | 0.98, 0.97 | 1.20, 1.10 |
| Zstandard pack, unpack | 0.92, 0.97 | 1.07, 1.03 |
| goosew compiling itself | 0.94 | not measured |
| 11 small general benchmarks against v0.18.60, average | 0.89 | not measured |
| best and worst of them | 0.28 (a CRC one bit at a time) to 1.07 | not measured |
| 10 small JavaScript programs built by scriptw, average | 0.98 | not measured |
| best and worst of them | 0.83 to 1.13 | not measured |

Timings on this machine vary by 5 to 20% from run to run, so a single row within
a few percent of 1 says little.

- Still slower than wtime: SHA-256, SHA-512 and AES-GCM on long inputs by about
  5%, SHA-1 by 8 to 10%. SHA-256 and SHA-512 are level with Clang.
- goose-surf's script engine, against wtime v0.18.59 with `--whole-program`: eleven of
  the twelve cases of its `tools/bench-js.py` are level (0.88 to 1.08),
  `same-value` takes 1.12 times as long.
- squid-lang's 29 modules, as shared libraries: all of its benchmarks run faster than
  with wtime 81b1b9c, for example blur in 5.5 to 7.9 ms against 7.2 to 11.6 and
  particles in 12 to 19 ms against 20 to 21.
- Outlines of a variable TrueType font (goose-text): 16% less time than with wtime
  v0.18.60, and 1.25 times that of Clang -O3 on the C code that goosew makes from the
  same source. onepass runs 6,450 instructions per glyph, and Clang 5,320 from the same
  Wasm without checks of addresses. Leaving those checks out saves about 4% of the time.
- "Inside a 3 MB program" is the crypto benchmark with 30 copies of its own
  functions added, never called. wtime takes its size limits from the module, so
  its code gets slower there: Argon2 1.70 times, HMAC-SHA-1 1.62, Ed25519 signing
  1.38. onepass makes the same code either way.

## Checks

- 1,443 Goose programs from the tests of goosew and the Goose libraries, compiled
  with both and run with and without permissions: 1,429 do the same. In 11 of the other 14 wtime
  returns 0 from `bench_barrier` in standalone programs, so their benchmarks do
  nothing there. The rest print clock readings, or differ in the wording of a
  trap.
- The codecs and the crypto benchmark give the same results.
- onepass compiles itself, and goosew built by onepass compiles itself, to the
  same bytes that wtime's builds of them make.
- wtime's own `scripts/test.py` passes with its tools and its 44 test programs
  built by onepass. wtime's compiler and its conformance runner, built by
  onepass, give the same output as before.
- WebAssembly's test scripts (`spec.py`): in the 1.0 scripts 16,020 calls give the right
  result, in those of 3.0 45,241 without and 24,281 with vector instructions. What
  doesn't pass is missing below, or a rule that a newer version of Wasm changed.
- scriptw's 323 differential programs and 824 programs of Test262 do the same as
  with wtime-aot. 77 more of the sample don't compile to Wasm.
- goose-surf's own tests, with its engine and server built by onepass: 359 of 440
  pass, and the rest don't pass with wtime-aot's build either, or need files that
  weren't there.
- Shared libraries: squid-lang's tests of its generated code (316), the library tests of
  scriptw and the 12 of pen's host that use wtime-aot pass with onepass in its place.
- 294 modules made by wtime's generator tests give the same results as in V8.
- 2,200 random programs of eight kinds (`check.py`) agree with wtime-aot, as do 320
  with exceptions, 580 with vector instructions and 600 with loops over arrays and 400
  with many addresses that lie a constant apart, and 700 that put numbers together
  from bytes, choose values and step through arrays of records. Such programs found several wrong results on the way. Each new kind
  found faults that the older ones had missed, so a few are likely to be left.
  wtime's own `check_x64_signatures.py` (`--kind signatures`) found the latest: results that
  follow a vector in a function with several results. 540 of its programs agree now.
  One of them found a fault in wtime: exceptions behind a tail call out of a `try_table`.
- 57,000 damaged modules: onepass accepts only what V8 accepts too, except for
  three that ask for more memory than V8 allows, and it never crashed.

## What is missing

- Relaxed SIMD.
- Memories beyond the first, except those that the host of a library lends it. Shared
  memories and atomics, GC, continuations, `exnref`, instructions that change tables.
- Typed callbacks of libraries (`--typed-callbacks`).
  Embedding, component and Store interfaces, snapshots, debug information, profiles.
- Host modules with a start function, a table, passive data or tags, and memories with pages of one
  byte.
- Of WASI only reading and writing open files, the clock, arguments and exit, and
  only with a 32-bit memory.
- ARM64, macOS, Windows and the C backend.
- In the runtime: `--timing-json`, sending work between forks, reading a part of
  a file, waiting for input. A program that imports something missing is refused.
- wtime's tests of all of these haven't been run against it.
