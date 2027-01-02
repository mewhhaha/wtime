# Changelog

All notable changes to `wtime` are documented in this file.

## [Unreleased]

## [0.18.65] - 2027-01-02

### Fixed

- x64 functions that return two or more results could return a wrong one since
  v0.18.62. When a result was already in its register and others had to change
  places, that register could be used for the exchange.

### Changed

- With `--block-counts`, x64 code is arranged by exact counts of blocks and of
  the ways between them. Code that hardly ran goes behind all functions, and a
  way that decides later branches goes past them. Functions with the same code
  add up their counts. With the same counts as before, a translated TypeScript
  compiler takes 6% fewer jumps and about 5% fewer processor cycles.
- Frames that only some ways through an x64 function need are made where these
  ways go on, which saves jumps.
- A program that used `wt_fork` ends without waiting until its memory is freed.
- `wt_lanes_open` starts a helper that makes huge pages for lanes before they
  are needed, where the system does not do so by itself. `wt_memory_share` keeps
  the huge pages of lanes.

## [0.18.64] - 2027-01-01

### Changed

- x64 functions with exception handlers, throws or tail calls no longer save
  the stack pointer at every block after a smaller function was inlined into
  them, unless a branch leaves values behind. Scriptw programs with generators,
  async functions or linked objects run 7 to 9% fewer instructions.
- Calls into x64 and C libraries that use floats no longer clear the exception flags
  of a host that is otherwise in the guest's floating-point mode. That stalled the
  processor, and Wasm can't observe the flags. x64 libraries also compare names of
  exports up to 24 bytes four at a time. From a host with a flag set, as after most
  float operations, a call to a small function takes 8 to 11 ns through x64, where it
  took 27 to 56 ns. Where no flag is set and the function raises one, it takes up to
  17 ns longer than before.

## [0.18.63] - 2027-01-01

### Changed

- x64 conversions from integers to floats clear the register they write first.
  They used to wait for the previous operation on that register. Number loops
  of Scriptw programs run up to 1.7 times as fast.
- `wtime-aot build` confirms large cache entries on several threads, and a tool
  asks the processor for its features only once. An 8 MB library comes out of
  the cache in 10 instead of 17 ms.
- In the runtime, a table that the module neither exports nor grows takes only
  the memory of its first size instead of up to 1 MiB. Short programs start
  about 0.3 ms sooner in `wtime-goose`.

## [0.18.62] - 2027-01-01

### Changed

- x64 libraries from modules of 64 KiB and more use the optimizing compiler for
  the functions that are likely to run most, with and without `--guard-pages`.
  A game of 4 MB runs about 1.5 times as fast. Large libraries take 1.3 to 2
  times as long to compile. `--baseline` still compiles them fastest.
- The optimizing compiler for x64 makes shorter code: parameters that arrive on
  the stack stay in registers through loops, more functions return early without
  a stack frame, conditions that an earlier branch has decided are left out, and
  comparisons share their flags. With block counts, programs run 1.4% fewer
  instructions on average.
- x64 libraries keep the memory of `wtime_aot_call_pure_worker` for the next
  call instead of mapping and releasing it each time, and workers share function
  tables that the module never changes. With `--spectre-mitigations` each call
  still gets fresh memory.

- Standalone ARM64 programs reserve as much address space as the maximum of their
  64-bit memory says, up to 8 TiB as on x64. The limit was 64 GiB. Programs by
  goosew with sparse stacks can thus use more than 64 MiB for each.

### Fixed

- Optimized x64 code with more values than registers could overwrite a
  floating-point operand just before its instruction read it, so that
  `i32.trunc_sat_f32_u`, for example, converted another number.
- Programs and libraries of `wtime-aot` stopped with "Trap: out of bounds" (or
  trap 12) after 262,144 exceptions, or fewer with larger payloads, even if each
  one was caught. A caught exception now leaves no memory behind, unless
  `catch_ref` or `catch_all_ref` gives the program a reference to it. Those still
  stay as long as the instance, with room for 16 million small ones. In the
  runtime, a Store also uses the memory of caught exceptions again.

## [0.18.61] - 2027-01-01

### Changed

- In x64 programs, arrays that goosew passes as one vector of start and length
  stay in two ordinary registers, also through loops. Functions with a loop and
  more than four vector parameters, or with more than two results, now get the
  optimizing compiler in large programs too. goose-text's outlines of variable
  TrueType fonts take about 7% less time.
- On x64, exchanging the two bytes of a 16-bit number is one instruction, and
  sign extension is part of the read.
- The optimizing compiler for x64 prefers to give up registers whose next use is
  on a rare path, and knows more value ranges behind sign extension and
  narrowing, so that fewer address checks are left.
- `wt_lanes_fill` asks Linux for up to 16 huge pages at once.

### Fixed

- `wtime-aot` stopped with "array index out of bounds" on valid programs for x64
  in which a vector variable is used that was never set.

## [0.18.60] - 2027-01-01

Skip this version and use 0.18.61: its compiler crashes on some valid programs.

### Added

- `wt_processors` for x86-64 programs returns how many processors the program may
  keep busy, so that it can choose its number of children.
- `wt_lanes_renew` for x86-64 programs makes lanes empty and shared again, so
  that an executable with an image can use the ones that it was written with.
- `--count-blocks` and `--block-counts` also work for x64 libraries made with
  `--cdylib --guard-pages --whole-program`, which keep all of their checks. The
  TypeScript compiler written in Squid takes 18% less time on Zod with the
  counts of a run on its own small test files.

### Changed

- In x64 libraries with `--guard-pages`, the optimizing compiler also takes
  functions with `call_indirect`, and four times larger ones than before. Such a
  call passes its arguments in registers. The TypeScript compiler written in
  Squid does the same work with 3 to 4% fewer instructions.
- In x64 programs and libraries, a call through a table finds its function by
  halving the candidates when they are few or far apart, and only functions that
  the module exports or refers to are candidates. It compared with every function
  of the type in turn, which was 2% of the work of that compiler.
  The same now holds for calls through the first table that pass their arguments
  in registers. There, 95,000 calls took 880 instructions each.
- The optimizing compiler for x64 reads memory where the value is needed: a load
  moves into the branch that uses it, and goes away without a user if another
  access shows that it cannot trap. Fields that come from memory in one branch
  and are constants in the other become loads from an address that the branch
  chooses. Another 1% of the work of the TypeScript compiler.
- The optimizing compiler for x64 knows which registers the functions of a
  program change, so that fewer values are saved around calls, and uses two more
  float registers. Small functions whose calls only lead to a trap or to rare
  paths are inlined, as are those with up to 16 results.
- In x64 programs, jump tables are behind the code of their function, and tests
  that the value before already decides are left out.
- A standalone x64 program says when it stops because of an atomic access at an
  address that isn't a multiple of its size.

### Fixed

- With `--optimize`, an x64 program without memory checks could read and write
  wrong memory after it read a file or its input, or stop with an out of bounds
  trap.
- On x64, an exception from a `return_call` inside a `try_table` with a
  `catch_all` was lost: the caller went on with a wrong result.
- On x64, a value that is used again in a later round of an outer loop could
  lose its register too early.
- Text in the data of a WAT module is no longer taken for the names of the
  module.
- On x64, `--function-map` could put an imported function's entry just after
  its instructions. Profilers then charged samples in `wt_word_cas`, for
  example, to the previous function. Calls now enter the body directly
  when the compiler emits it at the call target.
- An x64 library could crash the host in a call through a table when two
  functions have the same type and code, and only the later one is in an element
  segment. With a direct call of the later one, such a module could fail to
  compile. With `--guard-pages` this only happened to modules that the optimizing
  compiler does not take, such as those with two memories. Older versions have
  this mistake too.
- In x64 libraries, a host can give the module a reference to one of its own
  imported functions, as an argument, a result or a global. A call of it through
  a table or with `call_ref` changed values that the caller keeps in registers,
  which could also make a loop run forever.

## [0.18.59] - 2026-12-27

### Added

- `wt_list_kinds` for x86-64 programs lists a directory and says for each entry
  whether it is a file, a directory or something else, in one call.
- `wt_lanes_fill` for x86-64 programs asks for huge pages for a large table that
  several processes share, which saves a page fault for every 4 KiB in each.
- `wt_lanes_warm` for x86-64 programs prepares a huge page in another process's
  lane.

### Changed

- `wt_lanes_open` finds the headers of the regions in x86-64 programs faster.
- x86-64 programs keep one buffer of 1 MiB for the files that they read, which
  saves a mapping and its page faults for each file.
- In trusted memory64 programs, `--optimize` also keeps the most used place in
  memory in a register if it is beyond 2 GiB.
- In x64 programs, functions that end with a call to another function jump to it
  once they have restored their registers, if the optimizing compiler makes them.
  A function that ends with a call of itself still calls.

### Fixed

- In x64 programs and libraries, a float that was read from a local just before a
  block could change when the block called a function. This needed the read to be
  the last one of that local, or the local to be set again before the next read.

## [0.18.58] - 2026-12-26

### Changed

- Programs from modules of more than 256 KiB use the optimizing compiler for x64
  too, for their busiest loops. Until now they got none of it. Brotli takes 12
  to 16% less time, unpacking Zstandard 21%, packing it 6% and unpacking gzip
  12%. `wtime-aot` picks the functions that do the most for each call, until a
  fixed amount of compile time is used up: about 60 ms, shared by the threads.
  A module of 7 MB takes 6% longer to compile, one of 364 KB 16% longer, or
  twice as long with one thread.
- `wtime-aot` for x64 uses up to 8 threads for modules of 0.3 to 1 MB when
  `--jobs` is not given. It used 2 to 7.
- The optimizing compiler for x64 adds the parts of long sums in the order in
  which they are known, which hash functions gain from: SHA-512 takes 18% less
  time and BLAKE2b 9%. It also finds byte swaps written with rotations to the
  right, and leaves out a swap that undoes another. AES-GCM takes 5 to 8% less
  time with that.
- The optimizing compiler for x64 writes shorter code for arithmetic with long
  numbers: a choice made with a mask is a conditional move, still without a
  branch, and a borrow from the next part takes two instructions instead of
  three. P-256 takes 6% less time.
- The optimizing compiler for x64 widens a number while it reads it from memory
  and leaves out masks that a write of one or two bytes ignores. Loops of a few
  rounds no longer go through the test that lets longer ones check their indexes
  only once. Packing with Brotli takes 4% fewer instructions.
- Functions with thousands of locals compile up to 19% faster, a program of
  12 MB 10%.

### Fixed

- The optimizing compiler for x64 could use a wrong register where one
  instruction uses the same number twice, as in `x / x`. A
  division then stopped the program with a hardware fault. Versions since
  0.18.51 have this fault.

## [0.18.57] - 2026-12-26

### Changed

- Faster x64 code from the optimizing compiler for modules of up to 256 KiB.
  Values that a loop rarely reads leave their registers to those it needs,
  memory checks go where the bounds of an address prove them, small copies and
  zero fills happen in place, and byte swaps take one instruction. HMAC-SHA-1
  takes 20% less time, Ed25519 signing 14%, an H.264 encoder 9%, AES-GCM 7%.
  Compiling takes up to 4% longer.
- In libraries for x64 with `--guard-pages`, functions with more than 7 results
  also go through the optimizing compiler. The results that do not fit into
  registers are on the stack. A TypeScript compiler written in Squid, where
  1,652 of 8,599 functions have 8 to 16 results, takes 11.7 seconds instead of
  14 for a project of 190,000 lines.
- The optimizing compiler for x64 leads a jump past a branch whose condition is
  known there, also when the constant went through several locals and there are
  only copies of locals in between. This is what a compiler writes for a value
  that is made as one case of a sum and then taken apart. The TypeScript compiler
  is another 10% faster with it, and its code 2.5% smaller.
- In libraries for x64 with `--guard-pages`, functions also go through the
  optimizing compiler if the module imports host functions. Before, one import
  was enough to turn it off for the whole module, and a TypeScript compiler
  written in Squid took 60% longer.
- Libraries find the allocator of a module under `squid:allocate`,
  `squid:reset` and `squid:finish_invocation` too, which is what Squid exports.
  A host callback of such a module could not allocate.
- `--function-map` also works with `--cdylib --backend x64`.
- `--native-stack-mib N` also works with `--cdylib --backend x64`, up to 1024.
  The stack of a library was always 8 MiB, too little for a program with deep
  recursion.
- On Linux x64, `wtime-aot` takes modules with up to 40 million instructions.
  The limit was 10 million, and a TypeScript compiler written in Squid has 13.
- Releases are built with `goosew` v2026.6-31 and start from `wtime-aot`
  v0.18.56.

## [0.18.56] - 2026-12-25

### Added

- `wtime-aot` compiles for ARM64 on several threads on Intel Macs and on Windows
  too. Compiling `wtime-aot` itself for Apple silicon with four threads takes
  218 ms instead of 318 on Windows, and 304 ms instead of 707 on an Intel Mac.
  The output does not depend on the number of threads.

### Changed

- Releases are built with `goosew` v2026.6-29 and start from `wtime-aot`
  v0.18.55.

## [0.18.55] - 2026-12-25

### Added

- `wtime-aot` compiles on several threads on ARM64 Linux and on Apple silicon.
  Until now it used one thread there. Compiling `wtime-aot` itself takes 216 ms
  instead of 623 with four ARM64 processors, and 206 ms instead of 451 on a Mac
  with three. The output does not depend on the number of threads.

### Changed

- On ARM64 Linux, the installed `wtime-aot` writes its output itself instead of
  starting several shell tools for each run.
- Releases start from `wtime-aot` v0.18.54.

## [0.18.54] - 2026-12-25

### Added

- x64 programs: `wt_stat_all` asks for the identities of many files at once with
  up to four threads. 10,000 files take 9 ms instead of 28.
- x64 programs: `wt_snapshot_light` writes an image that starts without huge
  pages. With `--huge-pages`, an image with 300 MB of memory starts in 1.5 ms
  instead of 19.

### Changed

- `wtime-aot` on Linux uses its threads better in large programs. Each thread now
  takes the next piece of the module when it is free, instead of a fixed share. On
  x64 the main thread links the support code meanwhile. Compiling scriptw (12 MB
  of Wasm) with four threads takes about 6 to 15% less time. The output does not
  depend on the number of threads.
- ARM64: finished code is copied once instead of four times. Compiling scriptw
  takes about 14% less time, with one thread as with four. The output is the same.
- x64: programs change in size by -0.3% to +1.9%, since each piece can repeat some
  support code.
- An executable with both a broken function and an unsupported import now always
  reports the import. Before, that depended on the number of threads.
- Releases are built with `goosew` v2026.6-27 and start from `wtime-aot` v0.18.53.

## [0.18.53] - 2026-12-25

### Changed

- x64: loops that run inside an `if` of an outer loop no longer count as much as
  loops that always run when registers are given out. Gzip compression in
  goose-codecs takes 6 to 13% less time than with v0.18.52, as with v0.18.48.
- x64: functions start on a 32-byte boundary, also in programs, so that a small
  helper never spreads over two cache lines. In goose-crypto, sealing 64 bytes
  with ChaCha20-Poly1305 takes 12 to 17% less time and HMAC-SHA256 about 10%.
  Programs do not get larger by more than 0.4%.
- Releases are built with `goosew` v2026.6-25, which keeps loops at `-O2` from
  reading or writing out of bounds. Compiling its output needs `wtime-aot`
  v0.18.51 or newer, so CI starts from v0.18.52: older ones give wrong results for
  an untyped `select` of `v128` values.

### Fixed

- The linker that builds the C library, `libwtime_tier.so` and programs with their
  own import resolver (`src/c_api_link.goose`) did not record the width of dropped
  and selected values, so native code took a dropped `v128` for half its width.
  `goosew` v2026.6-25 is the first to drop such results: a server built with this
  linker connected to wrong ports. `wtime-aot` was not affected. The code
  generators now refuse a module that did not go through `validate_for_codegen`.
- ARM64: programs of 16 KiB and more took a dropped or selected `v128` for half its
  width too, because each worker decoded a function again after validating it. An
  ARM64 `wtime-wasi` built with `goosew` v2026.6-25 stopped with exit status 3. In
  `wtime-goose` and other Stores on x64, functions that the fast compiler hands to
  the general one had the same fault.
  ARM64 compiles of large programs also take 8 to 20% less time.

## [0.18.52] - 2026-12-25

### Added

- Processes of a standalone x64 program can build data together:
  `wt_word_cas` compares and swaps a word of shared memory in a few
  instructions, the parent can use a lane as well (`wt_lanes_enter`), and some
  lanes can end before the others (`wt_lanes_settle`). See
  [the x64 ABI](docs/wtime-aot/x64-abi.md).

### Changed

- x64 and ARM64 code splits an array view into its pointer and length also when the
  length is computed in place, and the x64 passes drop a check with a known result
  also when it writes a local with `local.tee`. Tools that shorten Wasm, such as
  `wasm-opt` and the next `goosew`, write code that way. An H.264 encoder
  compiled by that `goosew` runs 15% fewer instructions.
- `wtime-aot` compiles programs of 8 KiB and more function by function on several
  threads, which so far only happened from 64 KiB on (16 KiB for ARM64,
  `--opt-size` and `--baseline`). A 27 KiB program takes 13 instead of 20 ms, and an
  H.264 encoder of 62 KiB takes 25 instead of 43 ms. The code runs at the same speed.

## [0.18.51] - 2026-12-25

### Added

- `--count-blocks PATH` builds a program that counts how often each block of
  code runs, and `--block-counts PATH` lets `--optimize` use the counts. A
  translated TypeScript compiler checks a large project with 20% fewer
  instructions and in 13–15% less time.

### Changed

- x64 executables use the code generator of `--optimize` by default for
  functions with a loop, and for longer ones that call nothing, in modules up to
  256 KiB. It keeps memory checks and needs no option. Against 0.18.50, drawing a
  picture takes 279 instead of 397 µs, encoding a 960x540 H.264 frame 402 instead
  of 484 µs and SHA-256 of 16 KiB 49.5 instead of 54 µs. Two such programs are
  11% and 15% smaller, and compile times stay about the same.
- CI and the Docker image build with `goosew v2026.6-24`.
- With `--jobs` above 1 the compiler spreads the work by the expected time of each
  function, compiles support code while other threads finish, and lets each
  thread free its own memory.
- `--optimize` keeps values that move between stack slots along edges in one
  slot, leaves a register before a loop that does not use the value, updates
  numbers in memory with one instruction, and drops tests that an earlier
  branch or jump table decided. This saves another 2.5% of the instructions.
- `--optimize` keeps the address that most memory accesses are close to in a
  register, which makes their instructions 3 to 4 bytes shorter, and orders code
  by how often it runs. With `--block-counts` it inlines less at the calls that
  matter less. The code of a translated TypeScript compiler is 16% smaller, and
  the compiler takes 2–5% less time.
- The code generator of `--optimize` orders the code of a function after its
  registers are assigned, so that the more frequent ways need fewer jumps, and
  no longer gives up on a function with a branch that turns out to be decided.
- Linux executables with `--allow-files /` check a path eight bytes at a time,
  and resolving a path or listing a directory no longer clears a 4 KiB buffer.
  A TypeScript compiler that looks up 21,000 names spends half as many
  instructions on them.

### Fixed

- With `--optimize`, a negative `i32` constant passed as the sixth or a later
  argument could arrive with wrong upper bits, so that `i64.extend_i32_u` of it
  gave another number.
- An untyped `select` between two `v128` values gave a wrong result in modules of
  64 KiB and more.
- Executables with memory checks could crash after printing a trap message, where
  they should exit with code 1.
- With 32-bit memory, a function that loads a vector and only uses its first half
  could trap although the address was valid, or not trap when only the first half
  was inside the memory.

## [0.18.50] - 2026-12-24

### Added

- x64 libraries with `--guard-pages`, one memory and no imports go through the
  code generator of `--optimize`, which keeps values in registers across a
  whole function. Modules of 64 KiB and more need `--whole-program` for
  that. A font renderer with many vector loops draws 18% faster and is level
  with the C backend. Compiling its 80 KiB of code takes 36 instead of 12 ms.

### Changed

- The code generator of `--optimize` divides by constants without a
  division, and repeats the body of short loops four times.
- `memory.fill` of 2 KiB and more uses `rep stosb` on x64.

### Fixed

- With `--optimize`, a branch on the lower half of a 64-bit value loaded from
  memory tested the whole value.

## [0.18.49] - 2026-12-24

### Added

- Add `wt_memory_share` for standalone x64 programs: children made by `wt_fork`
  and their parent read what the others write to a part of memory. See
  [the x64 ABI](docs/wtime-aot/x64-abi.md).

### Changed

- Standalone x64 functions no longer save and restore the stack height at
  every block once folding has removed the checks that left values on the
  stack. goosew writes such a check after most inlined calls. The AES-GCM
  video packet benchmark goes from 19.1 to 16.6 us, AES-CTR from 19.9 to
  18.8 us.
- Standalone x64 loops that leave through the block around them, as goosew
  writes most loops, now also borrow registers for the locals they read on
  every pass. A drawing loop built with goosew v2026.6-24 is back to its old
  speed (0.55 to 0.46 ms a frame). Ifs around an inner loop no longer make
  its locals look rarely used when registers are handed out.
- Lanes of forked children use huge pages where Linux 6.1 or later has them.
  Filling 200 MiB takes half the time, and other processes map it 5 times
  faster.
- `--optimize` inlines functions of up to 70 instructions at every call, also
  those with several results and in functions with many locals. A large
  translated type checker takes 8% less processor time.

## [0.18.48] - 2026-12-24

### Added

- Add `--optimize` for large trusted memory64 programs on standalone x64. It
  compiles most functions with a new code generator that keeps values in
  registers across a whole function, reads the same memory only once and
  removes tests whose outcome is known. A large translated type checker runs
  22% faster with it. See
  [the options](docs/development.md#options-for-large-trusted-programs).

### Changed

- Standalone x64 programs compute fewer addresses in instructions of their
  own.
- Standalone x64 programs run long stretches of integer arithmetic, as in
  ciphers and hashes, with their own register allocation, and recognize
  rotates, byte swaps and `andn` there. They also stop testing the failure
  flag of inlined Goose calls again when nothing could have set it. Against
  the previous release, SHA-256 takes 26% less time, BLAKE2b 49%, ChaCha20
  36% and AES-GCM 15%. Compile time is unchanged.
- CI and the Docker image build with `goosew v2026.6-23`. v2026.6-18 ran out
  of data stack on the macOS C API library.

## [0.18.47] - 2026-12-24

### Added

- Let a forked child of a standalone x64 program finish after its parent
  (`wt_fork_detach`), wait for any child (`wt_fork_poll`), and let children
  fill the program's arrays in shared memory (`wt_lanes_open`).

### Changed

- With a grant for the root directory, standalone x64 programs also follow
  absolute symbolic links, and ask for the kind of a path with one system call.
- Write an image (`wt_snapshot`) without reading memory that was never touched.

### Fixed

- Compile programs for aarch64 that flush standard output or report memory
  growth (`gs_os_flush_stdout`, `emscripten_notify_memory_growth`).
- Compile aarch64 programs and libraries with a branch over more than 1 MiB
  of code. They failed with "relocation out of range".

## [0.18.46] - 2026-12-24

### Fixed

- `wtime-run` on x64 could compute wrong results after a call to a function
  that ends in a tail call through a table, a reference or an import. The
  called function did not keep the registers that hold its caller's locals.
- Standalone aarch64 programs could compute wrong results after a call to a
  function that calls or tail-calls an import, directly or through a table, or
  to a function with more than about 4,000 locals.

## [0.18.45] - 2026-12-24

### Changed

- The x64 backend uses three-operand vector instructions on x86-64-v3 and
  newer, reads constants and stack slots as operands, and moves single lanes
  directly between vectors and memory. Functions with vector locals in
  shared libraries get the cleanup of repeated work that standalone programs
  already had. Drawing a glyph from an opened font with squid-font takes 5% to
  13% less time than with v0.18.44.

### Fixed

- Standalone x64 programs could compute wrong results after an unused vector
  that a block returned: the cleanup dropped one stack slot instead of two.

## [0.18.44] - 2026-12-24

### Added

- Link host modules into programs for Apple silicon too, with `--host` and
  `--backend aarch64-macos`. macOS has no stable system call numbers, so such
  a host finds C functions by name with `host_symbol` and calls them with
  `host_call`.
- Add `--whole-program`, `--unsafe-no-memory-checks`, `--huge-pages` and
  `--function-map` for standalone x64 programs, and let sparse memories
  reserve 8 TiB of address space. See
  [the options](docs/development.md#options-for-large-trusted-programs).
- Standalone x64 programs can write an executable that starts from their
  current memory (`wt_snapshot`), fork workers with `--allow-fork` (`wt_fork`
  and its message calls), read file identities (`wt_stat`) and ask whether a
  standard stream is a terminal (`gs_os_is_terminal`).
- `--native-stack-mib N` gives a standalone x64 program a larger stack.

### Changed

- Standalone x64 programs keep array views in plain registers, drop checks
  whose answer is already known, and check the bounds of simple counted loops
  once instead of for every element. Compared with v0.18.43, an H.264
  encoder runs about 1.35 times as fast, filling a picture 2.3 times, and
  SHA-256 1.2 times and BLAKE2b 1.4 times on long messages.
  Modules over 256 KB get these passes only in small functions and loops, so
  that they compile at most about 10% longer.
- Clean up inlined blocks, dead writes and trap branches before x64 code
  generation, and reuse repeated address computations and loads.
- Standalone x64 programs with a grant for a root directory open files with
  one system call, and read small files without a mapping. Reading 4,000
  files takes 63 ms instead of 154 ms.

## [0.18.43] - 2026-12-23

### Added

- Link a host module written in Goose into a standalone Linux executable (x64 or arm64) with
  `wtime-aot program.wasm --host host.wasm -o program`. The program can import the
  functions the host exports. Only the host can call the kernel or use native memory
  ([host modules](docs/wtime-aot/x64-abi.md#host-modules-for-standalone-programs)).

### Fixed

- Tell the built-in support code of x64 programs which optional instructions the
  CPU has. It read an uninitialized value before. No current support function
  depended on it (`src/aot/x64_codegen.goose`).

## [0.18.42] - 2026-12-23

### Added

- Experimental: build native executables for Apple silicon with `wtime-aot --backend aarch64-macos`,
  the default for programs on those Macs. The compiler writes and signs the Mach-O file
  itself on any platform, with no Xcode or linker, and shares code generation, guard
  pages, parallel compilation and host options with Linux ARM64
  (`src/aot/macho.goose`, `src/aot/macos_program.goose`).

### Fixed

- Compile again when `wtime-aot.host.elf` or `wtime-run.host.elf` runs with
  `--allow-files` for less than the whole file system. The 24 KiB input buffer
  of 0.18.41 left their output helpers too little stack, and they stopped with
  a host failure. The buffer is now 8 KiB (`src/aot/support/process.goose`).

## [0.18.41] - 2026-12-23

### Changed

- Stop returning out of an outer function in the store collector and the WASI
  import tables. One such return makes `goosew` check for an unwind after every
  call in the linked program and disables its scalar-replacement passes, which
  cost Pen's embedded interpreter about 20 percent per frame.
- Read standard input in 24 KiB chunks. A guest that receives 64 KiB messages
  now needs three reads for each instead of sixteen.
- Convert floats to signed 64-bit integers with one instruction and one check in
  x64 AOT code (`src/aot/x64_vreg.goose`). Such a conversion no longer moves the
  live registers of its function to the stack.
- Keep more values in registers in large x64 functions. Locals that live inside
  one straight run of code get exact liveness from a linear scan, and the
  dataflow covers 4096 of the others instead of 256.
- Leave arguments that arrive on the stack where they are instead of copying
  each one into the frame of an x64 function.
- Compile Wasm float-to-integer saturation and lane narrowing to single x86-64
  instructions in the C backend. `i32x4.trunc_sat_f32x4_s/u` and the four
  128-bit `narrow` operations use SSE4.1 where the target CPU has it, and scalar
  `i32.trunc_sat_f32_s/u` only checks for NaN and range after converting. The
  C compiler used to split these into separate lanes with branches
  (`src/aot/templates/c_simd.in`).
- Turn more of the bounds checks that Squid emits into direct jumps in x64
  libraries. Two comparisons joined by `or` before a trap now fuse with a tee or
  a lane read between them, and one branch that leaves operands behind no
  longer turns this off for its whole function. A squid-font draw loop
  that needs both runs 13 to 23% faster (`src/aot/x64_vreg.goose`).

### Fixed

- Keep all arguments of an x64 call that passes more vectors and floats than
  there are scratch registers. A later argument could overwrite an earlier one.
- Accept `nan`, `inf` and `infinity` in `env.bench_input_f64` for x64 and ARM64
  executables, as `wtime-goose` does. They stopped the program with
  a host failure (`src/aot/support/numbers.goose`).

## [0.18.40] - 2026-12-23

### Changed

- Reduce x64 AOT compile time, output size and call overhead (`#59`). On wtime-aot's own
  Wasm the output is 8% smaller and runs 4 to 10% faster:
  - Decode `return_call` of an import as `call` and `return` in native programs.
    One such tail call, which goosew emits for `write` and `abort`, made every
    function in the module spill its pinned registers around every call
    (`src/decode/decoder.goose`, `src/validate/streaming.goose`).
  - Compile modules with direct tail calls in parallel instead of starting over
    on one thread (`src/aot/x64_parallel.goose`, `src/aot/x64_dce.goose`).
  - Load the pointer and length of a Goose array view straight into registers,
    move the slow layout out of line on memory64 again, and share one sequence
    between slow calls with the same callee (`src/aot/x64_vreg.goose`).
  - Share the end of cold panic stubs, and give the most used stack slots the
    short displacements before saved registers (`src/aot/x64_vreg.goose`).

### Fixed

- Map library memories with `MAP_NORESERVE`. A memory limit above physical RAM
  stopped `wtime_aot_new` with trap 12 under Linux's default overcommit setting
  (`src/aot/x64_codegen.goose`).

## [0.18.39] - 2026-12-23

### Changed

- Improve x64 AOT register allocation, scalar float select lowering, VEX scalar
  code generation, and SIMD constant/conversion folding (`#58`, `1dc044be`):
  - Borrow idle GP pins across structured call-free loops with no escaping
    branches, saving and restoring outer pin owners once around the loop
    (`src/aot/x64_vreg.goose`, `src/aot/x64_codegen.goose`).
  - Fuse strict ordered `f32`/`f64` compare + `select` (including dead
    `local.tee` patterns) to IEEE-754 bit-exact `minss`/`maxss`/`minsd`/`maxsd`
    and keep general scalar float `select` in XMM instead of bouncing through
    GP registers and the stack (`src/aot/x64_vreg.goose`).
  - Emit 128-bit VEX scalar float destinations when AVX is enabled (with
    `vzeroupper` in wide helpers), deduplicate aligned `v128` rodata constants,
    fold RIP-relative vector constant operands, remove redundant `pxor` in
    lane-swapped zero shuffles, and extend capped `trunc_sat_f32x4 + min_u`
    fusion to signed conversions (`0xFDF8`) while preserving exact NaN,
    negative, and overflow semantics (`src/aot/x64_asm.goose`,
    `src/aot/x64_vreg.goose`).
  - Use implicit `memory32` guards in frameless guarded leaves without claiming
    subsequent loads are safe (`src/aot/x64_frameless.goose`).

## [0.18.38] - 2026-12-23

### Changed

- Speed up x64 AOT compilation (`wtime-aot`) with 100% bit-exact ELF output
  (`-16.6%` single-core, `-13.2%` wall / `-15.6%` CPU at `--jobs 4`, `-21.1%`
  at `--baseline` on the 9.15 MiB 82,100-LOC `goosew` self-build Wasm):
  - Shrink `wdec::Instruction` from 40 B to 32 B by packing `pool_start` and
    `pool_len` into `u64_val2` (`src/decode/module.goose` and callers).
  - Fuse streaming validation and instruction decoding into a single pass
    (`sv_validate_and_decode_body`, `sv_scan_fast_decode`) with expanded fast
    opcode coverage (`src/validate/streaming.goose`, `src/aot/x64_parallel.goose`).
  - Add a 256-entry `DCE_OP_KIND` lookup table with 2-byte LEB fast paths in
    `dce_scan_raw_body`, a `(type_idx, body_len)` uniqueness pre-filter in
    `x64_compute_canon_raw`, and stack-allocated sparse passes in
    `x64_scalarize_body` (`src/aot/x64_dce.goose`, `src/aot/x64_inline.goose`).
  - Reuse worker `X64VState` and `VsInitScratch` buffers across bodies, pack
    scope marks into `VsScopeMark`, guard cold vcache/flocal/gpconst/bound
    checks, extract `vs_step_fast_scalar_call` and `vs_live_128`, and split
    `vs_step` into focused sub-handlers with direct dispatch in
    `vs_step_fast_run` (`src/aot/x64_vreg.goose`, `src/aot/x64_codegen.goose`,
    `src/aot/x64_sparse.goose`, `src/aot/x64_asm.goose`).

## [0.18.37] - 2026-12-23

### Changed

- Recover guarded x64 `memory32` cdylib faults through the active ABI 8 frame
  with atomic-init signal chaining and `DF_1_NODELETE`, and use library context
  offsets for x64 capability probing and guarded GP allocation (`free_r13_r14`
  on guarded cdylibs; `src/aot/x64_library.goose`, `src/aot/x64_codegen.goose`,
  `docs/wtime-aot/x64-abi.md`).
- Match x64 loop templates before float pinning and allocate scalar and vector
  XMM registers by unified weight (`vs_init`), keeping float lanes in XMM
  (`f32x4.splat`, `f32x4.replace_lane`, NaN-guard `select`) and fusing bounded
  unsigned `i32x4.trunc_sat_f32x4_u` + `i32x4.min_u` (`src/aot/x64_vreg.goose`,
  `src/aot/x64_asm.goose`, `src/aot/x64_simd.goose`).

### Fixed

- Preserve pinned `RDI` and `R11` across `sparse_emit_enter` (via per-depth
  32-byte `RBP`-relative frame slots) and load constant/spilled limits into
  guaranteed-scratch `RCX` in `sparse_emit_latch` (`src/aot/x64_sparse.goose`,
  `src/aot/x64_codegen.goose`).
- Check post-`dlclose` signal chaining only for `DF_1_NODELETE` libraries
  (`tests/fixtures/aot/c/guard_pages.c`, `scripts/test.py`).

## [0.18.36] - 2026-12-22

### Changed

- Upgrade the pinned CI and Docker bootstrap compilers from `goosew v2026.6-7` +
  `wtime-aot v0.17.1` to `goosew v2026.6-18` + `wtime-aot v0.18.35` with
  explicit `--wasm-fixed-regions` on single-linear-memory builds, cutting
  `wtime-aot` self-hosted compile wall time by 6.3% (`-O2 --jobs 1`), 7.6%
  (`-O2 --jobs 4`), and 9.0% (`--baseline --jobs 1`) and shrinking
  `wtime-aot` by 4.5% (`scripts/build.py`, `scripts/test.py`,
  `scripts/check_examples.py`, `.github/workflows/ci.yml`, `Dockerfile`).
- Filter `goose.grown_bytes` alongside `goose.reserve` in embedding C API
  export tables (`src/aot/x64_codegen.goose`, `src/c_api_arm_link.goose`).

### Fixed

- 8-byte align all stack-allocated `u8[N]` native struct buffers passed to
  Windows `ntdll` and Win32 APIs via `wosapi::address` (`win_align_off`),
  preventing `STATUS_DATATYPE_MISALIGNMENT` when `goosew` inlines callers
  (`src/wasi/windows/`, `src/wasi/tool/{native,channel}.goose`,
  `src/aot/windows_process.goose`).

## [0.18.35] - 2026-12-22

### Changed

- Speed up pure-Goose x64 AOT compilation (`-O2` and `--baseline`) by cutting
  self-hosted compile instructions 41%–45% across the virtual register allocator,
  decoder, x64 emitter, and parallel worker:
  - Pack `vs_step` arguments into `VsStepCtx` (7-parameter fast ABI), split cold
    handlers (`calls`, `ctrl`, `float`, `v128_local`, `bulk`, `simd`, large
    `br_table`) out of `vs_step`, add a `vs_step_fast_run` basic-block loop, and
    avoid 40-byte `Instruction` copies on hot paths (`src/aot/x64_vreg.goose`,
    `src/aot/x64_codegen.goose`).
  - Replace whole-function Pass-5 liveness iteration with per-outermost-loop
    local fixpoints, tag cold-trap `if`s and precompute loop weights in Pass 1,
    bit-parallelize Pass 2/3, deduplicate and compact `bound_mods` with exact
    nonzero fact counters in `vs_on_end`/`vs_on_else`/`vs_on_sc_merge`, and skip
    bounds/switch-chain work in `--baseline` (`src/aot/x64_vreg.goose`).
  - Emit 4-byte and 8-byte words via direct inline fixed-array appends, use
    branchless `x64_rex`/`x64_rex_byte`, inline `x64_modrm_reg`, and optimize
    `x64_relax_branches` with jump-thread skip, ±400 B distance filtering,
    cursor-hinted label updates, and 4× unrolled compaction (`src/aot/x64_asm.goose`).
  - Skip unused `insn_offsets` recording in AOT workers, add 1-byte LEB and
    2-byte memarg fast paths, eliminate `Instruction` copies in
    `x64_scalarize_body`, skip scalarization in `--baseline`, tune LPT scheduling,
    and cap worker fan-out at 16 lanes for `>= 4 MB` modules
    (`src/decode/decoder.goose`, `src/aot/{x64_dce,x64_inline,x64_parallel}.goose`).

### Fixed

- Return cleanly from `run_aot_compile` on the success path instead of calling
  `exit(0)` so self-hosted `--pgo-gen` builds flush `WTPGO2` profiles
  (`src/wtime_aot.goose`).

## [0.18.34] - 2026-12-22

### Added

- Optimize the Goose register interpreter with a split hot-path `fast_exec_core`,
  wider register frames, `v128` / float / `memory.size` / `memory.grow` / `call-slow`
  lowering, constant deduplication, and a direct-indexed sparse `mem0` page cache
  (`src/runtime/{engine,exec,fast,rollback,store}.goose`).

### Fixed

- Append `.exe` during Windows `PATH` compiler lookup, place the Windows native C
  build cache under a private child directory, preserve `TEMP` and `TMP` for child
  compilers, and use the platform path separator when emitting C files
  (`src/aot/{c_codegen,desktop_driver}.goose`).
- Prove call-tree operand-stack and control-label bounds upfront via Kahn
  topological order instead of trapping mid-call in `fast_run`, and preserve
  per-frame label and frame capacities across `restore_callers`.
- Fail loudly on unreachable Fast Store register exhaustion in
  `src/aot/x64_fast_store.goose` and verify all CRC-32 alias pairs
  ([#54](https://github.com/mewhhaha/wtime/pull/54)).
- Preload `runtime.store` for macOS x64 `c_api_linux.goose` builds to stay within
  `goosew v2026.6-7`'s native call stack (`scripts/build.py`).

## [0.18.33] - 2026-12-22

### Fixed

- Require pairwise-distinct increment temporaries (`t1 != t2 && t1 != t3 && t2 != t3`)
  distinct from `cursor`, and reject `has_byte_tmp && tee_loc == byte_tmp`, in
  `src/aot/x64_crc32.goose` so aliased loops never match the unit-stride PCLMULQDQ
  accelerator ([#53](https://github.com/mewhhaha/wtime/pull/53)).
- Use `R11` instead of `R10` for large-immediate spills in `fs_flush_raw`, re-check
  live `st.reg_mask | avoid` and `st.xmm_mask | avoid` after `fs_flush_all` in
  `fs_alloc_reg` / `fs_alloc_xmm`, and allocate the result GP register before
  `ucomisd`/`ucomiss` in `src/aot/x64_fast_store.goose`
  ([#53](https://github.com/mewhhaha/wtime/pull/53)).
- Conservatively propagate interprocedural `R14` globals-base dependency across all
  direct calls including `always_throws` callees in `src/aot/x64_codegen.goose`
  ([#53](https://github.com/mewhhaha/wtime/pull/53)).

### Testing

- Fix the cold-trap negative control in `scripts/check_x64_opt_regressions.py` to
  eliminate secondary caller failure and add a guard-disabled control, and add
  `check_r22_audit_regressions` covering CRC-32 temporary aliasing, Fast Store
  register-pressure spills, and direct/transitive `R14` cold-call traps
  ([#53](https://github.com/mewhhaha/wtime/pull/53)).

## [0.18.32] - 2026-12-22

### Fixed

- Save and restore all seven volatile GP registers (`RAX`, `RCX`, `RDX`, `RDI`,
  `R11`, `R10`, `RSI`) in `vs_emit_cold_stubs` and include `vs.vol_pinned_mask`
  in `ColdGuardStub` and `ColdCallStub` `live_below` masks so lazy `VK_LOCAL`
  values on `vs.stack` survive cold stub calls when overwritten immediately
  afterward; tighten Phase-2 `RDI`/`R11` prologue swap zero-extension and
  `param_needs_home` stores ([#52](https://github.com/mewhhaha/wtime/pull/52)).
- Propagate `free_r13_r14` and `free_r14` into `vs_init` so pure leaf functions
  that address globals via `[R15 + 1024 + g*8]` (`free_r14 || free_r13_r14`) or
  memory0 bounds via `[R15 + MEM0_LEN_SLOT]` (`free_r13_r14`) set `uses_r15 = true`
  and never pin a local into `R15`, and guard `x64_vec_loop` against pinned `R15`
  ([#52](https://github.com/mewhhaha/wtime/pull/52)).

### Testing

- Add `check_cold_stub_vol_pinned` in `scripts/check_x64_opt_regressions.py`
  covering chained identity `ColdGuardStub`, void `ColdGuardStub`, `ColdCallStub`,
  and memory64/memory32 pure-leaf `R15` preservation under `free_r14`/`free_r13_r14`
  ([#52](https://github.com/mewhhaha/wtime/pull/52)).

## [0.18.31] - 2026-12-22

### Fixed

- Relocate standalone (`!cdylib`) `HW_CAPS_SLOT` from `R15 + 976` to unused
  standalone context slot `R15 + 48` so downstream Linux/HTTPS launchers retain
  slots `952..1016` without collision ([#51](https://github.com/mewhhaha/wtime/pull/51)).

### Performance

- Skip inlining provably non-returning void trap stubs in `x64_inline.goose`
  (`ty.len2 == 0 && !need_wrap && end-2 == unreachable`), preserving
  `vs_match_cold_trap` folding, deferred `i64x2` `vpair` scalar registers, and
  dominated bounds checks across slice reads ([#51](https://github.com/mewhhaha/wtime/pull/51)).
- Add intra-basic-block scalar local copy propagation (`Pass C`) in
  `x64_scalarize_body` and require `use_count > 0` before pinning GP registers
  in `x64_vreg.goose` ([#51](https://github.com/mewhhaha/wtime/pull/51)).

### Testing

- Add `check_cold_trap_inline_and_copy_prop` in `scripts/check_x64_opt_regressions.py`
  verifying `HW_CAPS_SLOT = 48`, zero `punpcklqdq` on deferred `vpair` cold traps,
  out-of-bounds trap preservation, and differential copy-propagation soundness
  ([#51](https://github.com/mewhhaha/wtime/pull/51)).

## [0.18.30] - 2026-12-22

### Performance

- Add a runtime CPUID-guarded 4-way PCLMULQDQ IEEE 802.3 CRC-32 loop accelerator
  (`src/aot/x64_crc32.goose`) for x86-64 AOT (`memory32` and `memory64`), verifying
  the exact 1,024-byte lookup table at entry before accelerating 64-byte chunks
  ([#50](https://github.com/mewhhaha/wtime/pull/50)).
- Add runtime CPUID-guarded AVX2 bulk `memory.fill` (64 B/iter) and overlap-safe
  `memory.copy` (128 B/iter) fast paths with `vzeroupper`, propagating `has_hw_caps`
  across parallel compilation chunks ([#50](https://github.com/mewhhaha/wtime/pull/50)).
- Exclude outlined cold-trap calls from volatile/call-clobber interference so
  hot loops with bounds-check traps retain `RDI`/`R11` pinning while restoring
  `R14` before taken traps when required ([#50](https://github.com/mewhhaha/wtime/pull/50)).

### Fixed

- Avoid an `--opt-size` double-clone panic when `x64_inline_module` rejects
  callees exceeding the inline budget ([#50](https://github.com/mewhhaha/wtime/pull/50)).

### Testing

- Add x86-64 regressions covering PCLMULQDQ CRC-32 (exact/corrupted-table/unaligned),
  AVX2 `memory.fill`/`memory.copy` overlap directions, and cold-trap volatile
  register preservation in `scripts/check_x64_opt_regressions.py` ([#50](https://github.com/mewhhaha/wtime/pull/50)).

## [0.18.29] - 2026-12-21

### Performance

- Optimize x86-64 `memory64` property-lookup and probe loops with `R14`/`RDI`/`R11`
  register pinning, loop-tail exit outlining, dominating slice `min_len` bounds
  elimination, immutable copy-root tracking, and scoped dominated-comparison facts
  ([#44](https://github.com/mewhhaha/wtime/issues/44)).
- Add a direct Linux x86-64 ELF startup path and parallel one-pass fast Store
  compiler (`src/aot/x64_fast_store.goose`) for `wtime-goose`, with per-worker
  local trap/helper stubs, contiguous chunking, memory64 offset-folding checks,
  and a zero-copy single-lane fast path for small/medium modules
  ([#25](https://github.com/mewhhaha/wtime/issues/25)).
- Add runtime CPUID-gated pure-Goose SHA-NI acceleration and streaming zero-copy
  pinned artifact verification for the `wtime-aot` build cache, cutting large
  module cache-hit CPU time by ~10–12×, alongside parallel cdylib validation/leaves
  and single-lane streaming compile tuning.
- Hoist bounds checks, stack checks, clamp constants, and loop bounds in x86-64
  float-sum loops (`ecs_kernel` and similar kernels).
- Optimize `--backend c` by removing volatile FP spills, preferring `clang` +
  `lld` when available, folding fixed memory/global slots, and emitting direct
  internal call helpers.

### Testing

- Assert exact Wasm trap codes in cdylib OOB and panic regressions
  ([#48](https://github.com/mewhhaha/wtime/pull/48)) and add x86-64 regression
  checks for `min_len`/rotate peepholes, immutable copy roots, and dominated
  comparisons in `scripts/check_x64_opt_regressions.py`.

## [0.18.28] - 2026-12-21

### Fixed

- Use width-sensitive 64-bit immediate zero checks for `alu_noop` and fused
  zero-immediate branch tests in `src/aot/x64_vreg.goose` so 64-bit immediates
  with zero low 32 bits and nonzero high 32 bits never preserve stale `ubound`
  metadata across `i64.add`/`sub`/`or`/`xor`
  ([#47](https://github.com/mewhhaha/wtime/pull/47)).

### Testing

- Add `high-imm-alu-noop` regressions to `scripts/check_x64_opt_regressions.py`
  covering `i64.add`/`sub`/`or`/`xor` with `0x100000000` in both operand orders,
  downstream `i64.and` preservation, fused branch checks, and memory64 OOB
  traps with and without `--guard-pages`.

## [0.18.27] - 2026-12-21

### Performance

- Propagate unsigned value upper bounds (`ubound`) on x86-64 through narrow
  loads, bitwise operations, shifts, and casts; elide provably in-bounds
  memory64 checks within `min_mem0_bytes`/`MEM64_GUARD_TAIL` and fold scaled
  table lookups into `[R12 + idx*(1<<scale) + disp32]` SIB loads
  ([#46](https://github.com/mewhhaha/wtime/pull/46)).
- Eliminate redundant `and` masks when `vs_bit_cover(ubound)` already fits the
  mask and lower `& 0xFF` / `& 0xFFFF` masks to `movzx r32, r8/r16/m8/m16`.
- Defer `i64x2` scalar-pair slice descriptors (`vpair`) in GP registers across
  cold-outlined trapping `if` guards and consume `extract_lane` without XMM
  round-trips, materializing cleanly before control flow, calls, SIMD ops, and
  dynamic `memory.copy`/`memory.fill`.

### Testing

- Add `check_ubound_sib_movzx_and_vpair` to `scripts/check_x64_opt_regressions.py`
  covering scales 1/2/4/8, near-page-end OOB traps, non-power-of-two bit-cover
  preservation, deferred `vpair` across cold 3-arg panic traps, shifts, calls,
  `block`/`br`, and dynamic `memory.fill`/`memory.copy`.

## [0.18.26] - 2026-12-21

### Performance

- On x64, skip scalar global reads when the following local assignment is
  dead. Give shorter stack offsets to locals that need reloading. The
  [Surf lookup benchmark](https://github.com/mewhhaha/wtime/pull/45)
  improved by 5.9% in one toolchain and 0.1% with the CI bootstrap.

### Testing

- Check that repeated overwritten global snapshots add no code, while live
  snapshots and the value produced by `local.tee` survive.
- Exercise incremental import reference edits in multiple workers when two
  function bodies change.

## [0.18.25] - 2026-12-21

### Correctness

- Use tail-aware `vs_prepare_fast_abi(a, m, fast_lbls, false, false)` in
  sequential x86-64 `--baseline` so functions containing `return_call`,
  `return_call_indirect`, or `return_call_ref` never receive incompatible
  register-ABI fast entries or fall through to `x64_tail_frame`.
- Gate `indirect_safe` directly on `a.first_local_label == 0` so incremental
  compilation (both parent and worker lanes) preserves pinned scalar locals
  across `call_indirect` even when a sibling body edit introduces `ref.func`
  to an imported host function without changing non-code sections.

### Testing

- Add permanent baseline tail-call regressions (`return_call` `<=5` and `>5`
  scalar args, `return_call_indirect`, `return_call_ref`, chained fast->wide
  tail calls) and explicit parallel raw ICF/DCE shrinkage vs `<64 KiB`
  sequential checks to `scripts/check_x64_opt_regressions.py`.
- Add `import_ref_edit` to `scripts/check_x64_incremental.py` covering
  single-lane and multi-lane incremental reuse across sibling imported-function
  `ref.func` edits.

## [0.18.24] - 2026-12-21

### Correctness

- Fix x86-64 AOT virtual-stack cache promotion on live self-assignments
  (`local.get x; local.set/tee x`) for unpinned scalar and `v128` locals so
  dirty `IL_BB_ONLY` entries in `gp_cache`, `gp_const`, and `vcache` are
  flushed or promoted before control-flow boundaries instead of being dropped.
- Add non-vacuous scalar (`cdylib`, standalone ELF, `--guard-pages`,
  `wtime-goose`) and `v128` self-assignment regression tests to
  `scripts/check_x64_opt_regressions.py`.

### Performance

- Restores all 18/18 `wtime-goose` workloads on frozen Goose `45eb0c7` inputs
  (`errors.wasm` correctness fixed; `sorting` down from `>45 s` timeout to
  `334 ms`, `compile-functions` from `21.1 s` to `1.06 s`, and all four
  `compile64*` cases from `>45 s` timeout to `1.20–1.26 s`).

## [0.18.23] - 2026-12-21

### Performance

- Replace the x86-64 `--baseline` pure hardware-stack fallback with a
  single-pass virtual-stack path (`vs_init` forward scan with top-5 callee-saved
  scalar local pinning, standalone register-ABI direct calls, streaming
  `guard_funcs` cold stubs, `v128` slice scalarization, and raw byte-level
  parallel DCE/ICF) while keeping default (non-baseline) x86-64 output
  bit-identical (`1.90×`–`6.61×` faster across the six AOT kernels, `2.65×`
  faster self-hosted `wtime-aot` runtime, `-44.5%` to `-47.5%` binary size, and
  `~15%` lower compile CPU than default).

### Testing

- Add `check_baseline_vreg` to `scripts/check_x64_opt_regressions.py` covering
  sequential and parallel `--baseline` parity across `--guard-pages`,
  `--opt-size`, `--target-cpu x86-64-v2`, `--spectre-mitigations`,
  `guard_funcs`, `v128` slices, ICF/DCE, and `try_table` exception fallback.

## [0.18.22] - 2026-12-21

### Performance

- Add standalone x86-64 `memory64` guard-page bounds-check elimination with a
  4 MiB `PROT_NONE` tail and scoped `gslack` propagation (`-9.1%` on `wtime-cli`
  default, `-15.9%` on `--baseline`).
- Keep x86-64 Wasm `v128` SIMD operands natively in XMM registers with 3-operand
  VEX lowering and native `i8x16.popcnt`, `roundps`/`roundpd`, `i64x2`, and
  conversion sequences.
- Add AVX2 elementwise store-loop auto-vectorization (`i8`/`i32`/`i64`/`f32`/`f64`)
  with pre-loop bounds and alias/in-place guards (`32.2×` on `i8_xor_transform`,
  `8.8×` on `f32_saxpy`, `8.0×` on `i32_map_add`), static `table 0`
  `call_indirect` devirtualization (`2.6×`), and `ecs_kernel` loop hoisting.
- Overhaul AArch64 standalone codegen with `memory32`/`memory64` guard-page BCE,
  backward-shared local trap trampolines, register-only fast returns, frameless
  leaves, `LDUR`/`STUR`, and shared bulk copy/fill and `--opt-size` stack-check
  helpers (`-30.7%` on `wtime-cli`, `-22.2%` on `wtime-aot`, `1.26×` faster
  under QEMU).
- Emit single-`PT_LOAD` compact tiny x86-64 standalone ELFs (`-55.9%`), upgrade
  the pure-Goose LZMA1 encoder to an 8 MiB dictionary with probability-priced
  forward-DP optimal parsing (`--opt-size --compress`), and switch AArch64
  compression to 4-byte-aligned `lc=1, lp=2, pb=2` (`-17.0%` on compressed
  `wtime-cli` AArch64, `-10.1%` on x86-64).

### Correctness

- Reject store loops with loop-carried temporary locals read before definition,
  guard AArch64 local trap trampolines across >1 MiB functions (`imm19` range)
  with parallel determinism coverage, and use `CTR_EL0` `DminLine`/`IminLine`
  cache-line maintenance plus `mprotect` and `rt_sigaction` error checks.
- Harden x86-64/AArch64 guard-page signal handlers (`si_code > 0`), propagate
  `flat_tool` and `wt_view_spawn` worker checks consistently across serial and
  parallel compilation, and fix `vs_spill_prefix`, `call_indirect` devirt XMM
  freeing/stack checks, `v128` alias/displacement folding, `float_stack_check`,
  and zero-rodata tiny ELF file padding.

## [0.18.21] - 2026-12-21

### Performance

- Keep x86-64 scalar `f32`/`f64` operands natively in XMM registers with
  RIP-relative constant folding and cross-call/non-crossing `XMM4..XMM15` local
  pinning, while preserving specialized `float_sums`, GEMM, escape, and
  heapsort loop templates.
- Add AVX2 integer dot/reduction/load-op loop auto-vectorization
  (`x64_vec_loops.goose`), baseline SSE2 64-byte dynamic `memory.fill`,
  memory64 `base+const` bounds coalescing, and immediate-to-memory store folding.
- Enable Wasm-level small-function inlining, `v128` slice SROA, constant local
  propagation, and fast `R11` jump-table `call_indirect` dispatch on `--cdylib`
  modules.
- Add Wasm identical-code folding (ICF), shared `memset`/`memmove` and compact
  `--opt-size` bounds-check helpers, tuned LZMA1 `--compress`, and true
  single-pass `--baseline` compilation.
- Overhaul AArch64 codegen with virtual operand stack caching, callee-saved
  local pinning, fused compare+branch peepholes, canonical-order multi-threaded
  compilation (`a64_parallel.goose`), and standalone LZMA1+BCJ `--compress`
  executables (`a64_compress.goose`).

### Correctness

- Fix inverted GC guard (`a.collect < 0`) on unused `v128` parameters in
  frameless x64 functions and preserve `bytes`/`customs` slices in
  `inline_clone_module`.
- Exclude unary `i64.eqz` (`0x50`) from AArch64 binary comparison peepholes,
  mark wrapped inlined blocks as needing stack restore, and make parallel
  AArch64 builds bit-exact across worker counts and hosts.

## [0.18.20] - 2026-12-21

### Correctness

- Keep `--cdylib` AVX2/AVX-512 loop vectorizers (`escape`, `gemm`, `axpy`,
  `byte`, `word_hash`, `heap_walk`) active when `R14`/`R15` are pinned, and
  restrict volatile `RDI`/`R11` local pinning to standalone x64 modules.

## [0.18.19] - 2026-12-21

### Performance

- Add a 2-pass decoded-Wasm small-function inliner (`x64_inline.goose`) for
  standalone x86-64 AOT modules before interprocedural analysis and DCE.
- Free `R13`/`R14` for local pinning in standalone x64 modules (storing memory-0
  length and globals in `R15` slots), add exact backward-liveness volatile GP
  pinning (`RDI`, `R10`, `RSI`, `R11`) alongside 5 callee-saved GP registers,
  and track fast-ABI `i32` parameter and return zero-extension end to end.
- Outline cold throwing `if` blocks, `stack-to-fast` trampolines, and `unwind`
  handlers into a module-wide cold code section; add per-function jump
  threading, iterative binary-search/jump-table switch-chain dispatch (including
  inside `try_table`-bearing functions), and frameless unwinding for throwing
  functions with clean stack height (`x64_throws_at_clean_rsp`).
- Fuse `(x >> 48|32) cmp imm` checks into BMI2 `rorx` + 16/32-bit `cmp` (or
  direct `[rbp+disp]` 16/32-bit `cmp`), elide `i32.wrap_i64` before constant
  comparisons and ALU ops, zero-extend 32-bit `global.get` and `i64.shr_u >= 32`,
  and speed up memory-0 `memory.copy`/`memory.fill`.
- Enable direct bounded linear-memory mappings for single-memory one-shot native
  WASI commands.

### Correctness

- Reload caller-saved pinned locals before checking call exceptions in x64
  `try_table` frames, keep live locals flushed across fused conditional traps,
  and add x64 regression coverage for fused `if` locals, cold-call argument
  preservation, and post-growth WASI memory writes.

## [0.18.18] - 2026-12-21

### Performance

- Share one name lookup across global reads, writes and callback reads in
  x64 libraries with at least 16 accessible global exports. Keep the first
  export on a direct path.
- Share callback code by function type in x64 libraries with at least 128
  imported functions. Each callback keeps its import index. Squid dispatch
  retains its separate writable memory check.

### Packaging

- Align the archive checks with the tool version. The v0.18.17 tag failed
  verification before publication.

## [0.18.16] - 2026-12-20

### Performance

- Index imports by kind while preserving declaration order. Narrow x64
  named calls by export length and byte before checking the full name.
- Build a temporary name index when resolving many imports or replacing
  reordered exports. Keep direct lookups for small batches and ordered replacements.
- Initialize numeric arrays directly from data segments, preserving
  floating-point and vector bits. Write element segments directly into existing arrays.
- Skip tracing numeric array payloads and null or small integer references
  while retaining collection work limits. Move live fields in bulk during compaction.

### Build

- Load the Store first in three Linux test harnesses to reduce bootstrap
  compiler stack usage and compilation time.

## [0.18.15] - 2026-12-20

### Performance

- Validate and list large export sets without comparing every pair of names.
  Preserve the first validation error in declaration order.
- Register new module namespaces in one pass and reuse matching link slots
  when a replacement provider keeps its export order.
- Initialize repeated array references directly in the guest heap. Copy and
  fill contiguous arrays in bulk and keep untouched byte pages sparse.
- Resolve simple function references directly during table initialization
  and align the x64 loop for overlapping backward copies.

## [0.18.14] - 2026-12-20

### Build

- Load the TLS module first in the Preview 3 HTTP test harness to avoid
  a native compiler stack overflow during Linux release verification.

## [0.18.13] - 2026-12-20

### Performance

- Copy between flat and sparse private memories in 64 KiB chunks. Sparse
  reads resolve each page once. Unwritten zero pages stay unallocated.
- Write full words to private flat memory when loading data segments or
  receiving host input. Unaligned edges still use individual bytes.
- When memory grows beyond 1 MiB, migrate nonzero words into sparse
  storage with one allocation per populated chunk.
- Reuse table capacity across growth and rollback, accelerate x64 copies
  and scans, and shrink generated code for repeated data and table entries.

## [0.18.12] - 2026-12-20

### Build

- Load the Store first when cross-compiling the macOS ARM64 C API.
  This avoids a data stack overflow in goosew v2026.6-7.

## [0.18.11] - 2026-12-20

### Performance

- The interpreter now copies unaligned ranges in private flat memory
  a word at a time, including overlapping ranges. Copies with matching
  alignment use a bulk move between the leading and trailing bytes.
- Host reads from private flat memory now transfer four bytes at a time
  where possible. Bounds checks and cancellation intervals are unchanged.

## [0.18.10] - 2026-12-20

### Performance

- Private memory copies and fills now move whole spans. Sparse copies
  split at source and destination page boundaries, preserve overlapping
  writes and leave untouched zero pages unallocated. Cancellation still
  takes effect at the same 64 KiB intervals.
- With instruction fuel enabled, the interpreter can run more counted
  loops in registers, including Clang countdowns and unrolled loops with
  a separate pointer. It charges the exact instruction count when it can
  prove the loop bounds and memory accesses are safe.

### Added

- The x64 AOT backend supports opt-in typed host callbacks for Goosew
  memory64 modules. The existing callback ABI remains the default.

## [0.18.9] - 2026-12-20

This release supersedes the unpublished v0.18.8 tag. The worker tests
now cover cancellation of both locally compiled loops and loops that
remain in the general interpreter.

### Performance

- The interpreter can run call-free loops in registers even when the Wasm
  omits an enclosing block. Aligned word sums over private sparse memory
  resolve each 64 KiB chunk once and skip missing chunks.
- With instruction fuel enabled, eligible counted loops can pay their
  exact cost up front. When the remaining fuel or safe memory range is
  insufficient, source execution preserves the original trap and write order.

## [0.18.7] - 2026-12-20

### Performance

- On x64 with AVX2, loops that count occurrences of a constant byte can
  compare 32 bytes at once. Both orders of addition are supported. Short
  tails and accesses outside the proven memory range use the scalar loop.
- Independent floating-point escape loops can now process several pixels
  at once with signed or unsigned less-than conditions on either counter.
  The compiler keeps the original loop when the counter range is unsafe.

## [0.18.6] - 2026-12-20

### Performance

- Native x64 code can keep intermediate values in registers inside
  functions that catch or throw WebAssembly exceptions. Catch targets
  recover scalar and vector locals from the function's stack frame.

## [0.18.5] - 2026-12-20

### Performance

- The x64 compiler skips native code generation for unreachable function
  bodies while validating the whole module. Parallel workers share a single
  reachability analysis.
- Recompile x64 modules to pick up faster graph traversals, sparse scans,
  byte sums, hashes, image filters, matrix multiplication, heap sorting and
  escape-time loops. Eligible loops use AVX2 on supported CPUs.
- Builds share compiler work and reuse support modules. Short export calls
  and snapshots have less overhead. The shared library ABI remains at 8.
- Use `wtime-aot module.wasm --backend x64 --compress -o app` to trade
  compilation and startup time for smaller standalone Linux executables.
  Compression is off by default and independent of `--opt-size`.
- The native x64 compiler keeps values in registers in ordinary functions
  even when the module declares exception tags. Calls still propagate
  exceptions to their enclosing handlers.

### Fixes

- The packaged ARM64 compiler preserves executable permissions when
  staging output through its launcher.
- Fixed an x64 shared library crash when an instance's memory limit is
  below its initial size. The constructor now reports the limit trap.

## [0.18.4] - 2026-12-18

### Performance

- The x64 AOT compiler feeds paired fields and cached helper results
  directly into floating-point arithmetic on AVX targets. Consecutive
  inlined expressions can reuse a successful stack check.
- Paired field loads in fixed-size private memories use simpler bounds
  checks. Eligible small copies reuse the preceding stores’ address and values.
- Some i32 multiplications by constants such as 31 now use a shift and
  subtraction. Recompile x64 libraries to pick up these changes. The
  public ABI remains at version 8.

## [0.18.3] - 2026-12-18

### Performance

- The x64 AOT compiler keeps floating-point sums and adjacent field pairs
  in SIMD registers across eligible loop updates. It reuses repeated numeric
  results, simplifies constant clamps and avoids reloading fields for small
  overlapping copies in private memory.
- Integer loops can keep an accumulator in a register across inlined helpers.
  Unsigned division and remainder by constants use multiplication and shifts
  where safe. Recompile existing libraries to pick up these changes. The
  public ABI remains at version 8.
- The interpreter caches sparse page offsets and reuses checked word readers
  for register loads and decoding.

## [0.18.2] - 2026-12-18

### Performance

- The x64 AOT compiler keeps small checked helpers in registers and skips
  redundant stack frames. It reuses successful checks in loops and across
  calls when it can prove the inputs and memory are unchanged. Recompile
  existing libraries to pick up these improvements. The public ABI remains
  at version 8.
- The interpreter keeps more direct and indirect calls in registers and
  resumes callers after falling back to the dispatcher. Sparse memory
  operations reuse page lookups across consecutive loads and copies.
- Creating a Store instance reuses the executable mapping for compatible
  serialized images and reads only the metadata needed to initialize a slot.

## [0.18.1] - 2026-12-17

### Performance

- The x64 AOT compiler inlines small numeric helpers and passes eligible
  arguments in registers across parallel compilation workers. It also
  vectorizes selected double-precision loops while preserving separate
  rounding for multiplication and addition. Recompile existing libraries
  to pick up these improvements. The public ABI remains at version 8.
- The interpreter can keep more calls in registers, lower branch tables
  directly and reuse sparse page lookups for consecutive field transfers.
- The [benchmark suite](docs/benchmarks.md) restores six kernels and
  adds a two-worker ECS check. CI verifies their results on every change.

### Fixed

- The macOS reactor test waits for listener readiness before accepting
  connections, addressing an intermittent failure on busy runners.

## [0.18.0] - 2026-12-17

- ARM64 AOT code keeps more values in registers through scalar memory operations
  and direct calls. Bulk copies and fills use 16-byte chunks. Recompile existing
  programs to pick up these improvements. The public ABI remains at version 8.
- The interpreter handles common recursive tail calls with less dispatch work.
- Packaged Linux x64 CLI and runner binaries target x86-64-v2. The release
  workflow runs the published Docker image by digest on each architecture
  and compares the runner checksum with the tested archive.
- **Breaking**. Removed Rust output from `wtime-aot` and `wtime-bindgen`, including generated projects, guest shims and host bindings. Linux AOT builds default to the selected native architecture. Desktop builds default to C library generation. WIT output defaults to Goose.
- CI bootstraps with the v0.17.1 Goose compiler. Recorded fixtures and native Goose tests replace the live comparison checkout. The release gate requires every verification job to succeed.

## [0.17.3] - 2026-12-17

### Fixed

- The packaged Linux x64 `wtime-aot` now targets x86-64-v2. Earlier
  archives could require AVX2 or AVX-512 at startup depending on the
  release builder. The release check runs the installed compiler and a
  generated executable on an emulated Nehalem CPU. The v0.17.2 tag
  did not ship because QEMU 8.2 lacked the required `openat2` syscall.

## [0.17.1] - 2026-12-17

### Fixed

- Linux x64 standalone AOT executables now return the working directory
  and resolve paths through `getcwd` and `gs_os_realpath` when the caller
  grants access. This restores relative symlink and configuration path
  resolution for memory32 and memory64 guests. Recompile affected
  executables with v0.17.1 to pick up the fix. ([#30](https://github.com/mewhhaha/wtime/pull/30))

## [0.17.0] - 2026-12-17

### First Goose release

- The runtime, compilers, WASI hosts, component tools and bindings now
  build from Goose source with `goosew` and the previous `wtime-aot`.
  Only the optional host TLS build links to a system TLS provider.
- The release includes the CLI, runner, AOT compiler, binding generator
  and C SDK. Linux x64 also ships the optional tier compiler.
- The public C header and AOT cdylib ABI 8 remain compatible. The Rust
  workspace ends at v0.16.0. Consumers of the Rust crates should pin that
  release or migrate to the C or Goose interfaces.
- Rebuild native caches when upgrading. The Goose reader recognizes
  [specific trusted Rust producers](docs/development.md#reading-trusted-rust-bundles-with-goose).
  An unmodified Rust receiver rejects Goose bundles. Keep a matching
  reader and writer when exchanging precompiled components.
- [Benchmark results](https://github.com/mewhhaha/wtime/issues/25) include
  remaining regressions in Pen execution and large C builds.

## [0.16.0] - 2026-12-17

### Final Rust release

- The Linux C backend supports guard pages for 32-bit memory zero.
  Static range checks can also remove redundant bounds checks on known
  addresses without guard pages.
- Generated C keeps more SIMD operations in vector registers, including
  bit selection, lane updates and integer dot products.
- The C and x64 backends recognize more read-only host input loops,
  including multiple cursors, variable strides, multiple exits and
  checked slices. The shared library interface remains ABI 8.

## [0.15.0] - 2026-12-13

### Faster default x64 Store compilation

- The default `OptLevel::Speed` now compiles eligible uncached x64 Store
  modules one function at a time. `ShortRun` and `FastCompile` are deprecated.
  Remove those settings or use `Speed`. Both configuration setters accept
  the old names and the engine reports `Speed`.
- In [local measurements](https://github.com/mewhhaha/wtime/blob/v0.18.46/docs/benchmarks.md#default-speed-for-x64-store-modules),
  compile and load time fell by 27% on Goose and 32% on Gdev compared
  with the previous whole-module optimizer. Serialized images shrank by
  4% and 10%. Guest execution times were within measurement noise.
- Cached builds retain whole-module optimization. Turning caching on or
  off can change serialized bytes. Gdev peak compilation memory increased
  by about 19 MiB.
- Loop optimization no longer depends on the order of Store exports.
  The compiler CLI, other architectures and cdylib ABI 8 are unchanged.

## [0.14.0] - 2026-12-12

### Faster compilation for short-lived x64 Store modules

- Rust hosts can select `OptLevel::FastCompile` for eligible uncached x64
  modules, including Memory64 (#4). It validates the whole module and
  selectively optimizes nested loops and small helpers. `Speed` remains
  the default and cdylib ABI 8 is unchanged.
- In [local benchmarks](https://github.com/mewhhaha/wtime/blob/v0.18.46/docs/benchmarks.md#fastcompile-for-x64-store-modules),
  FastCompile cut compile and load time by 50% on Gdev routes and 46% on
  Goose Memory64 compared with Speed. Route execution time was unchanged
  within measurement noise. Goose guest execution took 4% longer. Serialized
  images grew by 6% and 25%, respectively.
- The x64 baseline compiler now supports `--incremental` for repeated edits.
  Linux x86-64 automatic tiering can cache and restore promoted functions.
  Baseline libraries shrank by 3–4% on the three measured game modules.
- The x64 optimizer reuses register coalescing data (#2) and stops SSA
  pruning once the result converges (#3).

### WASI Preview 2

- Synchronous and asynchronous polls now sample duplicate socket readiness
  subscriptions once per scan so they agree even if data arrives mid-scan.

## [0.13.0] - 2026-12-12

### Streaming validation and smaller x64 baseline builds

- New Rust APIs `DecodedModule::stream_body`, `BodyStream` and
  `wtime_validate::try_validate_streaming_with` let consumers process function
  bodies incrementally. The validator returns results after module-wide checks.
- The x64 baseline compiler streams eligible bodies through validation and
  lowering, keeps locals in registers across loops and calls, and avoids
  redundant copies and bounds checks. The Gdev tutorial baseline library
  shrank from 15.56 MB in v0.12.0 to 14.08 MB.
- The optional Linux x86-64 tiering plugin can inline small helpers that
  read memory within the same module. It preserves bounds checks. Gdev routes
  used less guest CPU after promotion, while gameplay results were mixed.
  See the [compiler and runtime measurements](https://github.com/mewhhaha/wtime/blob/v0.18.46/docs/benchmarks.md#scalar-decoding-and-promotion-of-memory-helpers).
- Added `OptLevel::ShortRun` for eligible uncached x64 Store modules (#1).
  Fully optimized builds remain the default and cdylib ABI 8 is unchanged.

## [0.12.0] - 2026-12-12

### Faster x64 baseline builds and smaller libraries

- The x64 baseline compiler keeps more operands in registers, reuses local
  stack space and shares bounds checks across eligible scalar loads.
- Validation workers prepare compact operations for eligible inputs up to
  12 MiB. The new `wtime_validate::try_validate_projected_with` API collects
  per-function compiler data while preserving aggregate validation checks.
- Functions promoted in later batches can call previously optimized code
  directly. Fully optimized builds remain the default and cdylib ABI 8 is unchanged.
- The Gdev tutorial baseline library shrank from 17.89 MB in v0.11.0 to
  15.56 MB. See the [paired compiler measurements](https://github.com/mewhhaha/wtime/blob/v0.18.46/docs/benchmarks.md#register-reuse-and-projected-lowering)
  and [runtime results](tools/wtime-aot/host/examples/auto_tier/README.md#register-reuse-and-projected-lowering).
- Isolated the AOT host interrupt-slot exhaustion test from concurrent stores.

## [0.11.0] - 2026-12-12

### Optional online tiering for Linux x86-64

- The Linux x86-64 AOT archive includes `libwtime_tier.so`. Compatible
  Pen builds can install optimized code while a game is paused in a host
  callback. Existing guest frames keep running their original code.
  See the [integration guide](tools/wtime-aot/host/examples/auto_tier/README.md).
- Large promotion batches use up to four compiler threads. Reusing local
  stack slots reduced the measured Gdev baseline image by 660 KiB.
- Fully optimized builds remain the default. Tiering reduces cold startup
  cost and uses more guest CPU and code space on the tested tutorial.
  The public cdylib ABI stays at version 8.
- Fixed portable AOT host builds and platform selection for native tests.

## [0.10.0] - 2026-12-12

### Faster x86-64 cold builds

- Use `wtime-aot module.wasm --backend x64 --baseline --cdylib -o module.so`
  for a development build. The new tier emits common scalar and SIMD operations
  directly and falls back to SSA per function. A matching `--pgo-use` profile
  selects frequently executed functions for optimization.
- Large parallel baseline builds validate every function and retain only the
  instructions needed for x64 admission. Workers decode the full bodies again
  under the original policy. The new `wtime_validate::try_validate_projected`
  API makes this strategy available to other compilers.
- Baseline code generally runs slower and occupies more space than optimized
  code. The default compiler remains available for production builds and
  incremental edits. See the [measurements](https://github.com/mewhhaha/wtime/blob/v0.18.46/docs/benchmarks.md#x64-cold-builds)
  and [guard-page tradeoffs](tools/wtime-aot/README.md#fast-x64-cold-builds).

### Store compatibility

- Rebuild Store artifacts and snapshots with the matching host. The compressed
  GC pointer cage now spans 8 GiB with two 3 GiB semispaces and a 2 GiB
  nursery. Store metadata advances from version 3 to 5. The public cdylib
  ABI remains at version 8.

## [0.9.1] - 2026-12-07

Targeted `wtime-aot-host` performance release delivering **3.24×–3.45×** faster
peer-to-peer WebAssembly `switch` continuations (**31.3 ns/hop** median,
**28.9 ns/hop** min), **1.32×–1.34×** faster `resume`/`suspend` round-trips
(**67.9 ns/round-trip** median, **66.1 ns** min), faster 5,000-way pooled
continuation fan-out, and zero-copy Linux CoW `memfd` sharing for leaf-object
`StoreSnapshot` GC heaps. Core crates (`wtime-types`, `wtime-decode`,
`wtime-validate`, `wtime-runtime`) and `wtime-cli` remain
`#![forbid(unsafe_code)]` with zero external production dependencies.

### Stack-Switching Fast Paths & 1-Hop Direct `switch` (`tools/wtime-aot/host`)
- **Direct GPR-only `cont_fiber_switch` & hot/cold handler splitting (`cont.rs`, `signal.rs`)**:
  - Added a module-local `#[unsafe(naked)]` GPR-only `cont_fiber_switch` stub on
    Linux/macOS x86-64 (15 instructions: 6 GPR pushes, `rsp` swap, 6 pops, `ret`)
    eliminating `stmxcsr`/`fnstcw` reloads, branches, and GOT indirection on Wasm
    continuation switches.
  - Split `store_cont_op_cb` into lean dedicated handlers (`handle_cont_resume`,
    `handle_cont_suspend`, `handle_cont_switch`, cold `handle_cont_resume_throw`),
    outlined `trap_with_error`/`trap_with_trap`, `SharedMemoryReadGuards`,
    `install_thread_altstack_cold`, and cold exit arms, replaced `memcpy` calls on
    0–4 word transfers with inline `copy_words_fast`, made `FiberExitTag` a
    16-byte `Copy` type (zero drop glue), ordered hot `ContFiber` fields first,
    added single-scan `SuspendTarget` (`direct_handler_idx`), inline signature
    caches (`last_resume_sig`, `last_suspend_tag`, `last_cont_new_sig`, 2-entry
    `last_switch_sig`, `last_export_tramp`), and `#[inline(always)]`
    `ContArena::take_if_suspended` / `insert`.
- **1-hop direct peer-to-peer `switch` (`cont.rs`)**:
  - Added `direct_switch_to_peer` via `ActivePrompt::active_child_slot` so
    peer-to-peer `switch` hands prompt ownership and jumps directly
    `Fiber A -> Fiber B` in a single context switch instead of bouncing through
    `handle_cont_resume` (**101.3 ns -> 31.3 ns/hop** median, **28.9 ns/hop**
    min across 200,000 hops — **3.24×–3.45×** faster).
- **Zero-heap-alloc slab-embedded `ContFiberBox`, slim `ContSlot`, & O(1) slab lookup (`cont.rs`, `fiber.rs`, `config.rs`, `gc/collect.rs`, `snapshot.rs`)**:
  - Embedded `ContFiber` directly at the top of each `FiberStack` usable region
    (zero `Box<ContFiber>` allocation per continuation, `[MaybeUninit<u64>; 16]`
    transfer buffer without zero-init) and boxed optional `ContBoundArgs` out of
    `ContSlot` (`152 B -> 32 B`).
  - Upgraded `StackSlabPool` to `RwLock` with lock-free atomic `available` and
    `alloc_hint` counters and added a lock-free empty check in
    `EnginePool::pop_warm_stack` (`N = 5,000` pooled fan-out Wave 1:
    **27.60 -> 25.26 ms**, Wave 2: **13.26 -> 11.53 ms** median / **9.41 ms**
    min).
  - Added a 200,000-hop peer-to-peer `switch` ping-pong section to
    `bench_cont_switch_and_pooled_fanout`.

### Linux CoW `memfd` Leaf-Object GC Snapshot Restore (`tools/wtime-aot/host`)
- **Zero-copy leaf-prefix GC snapshot sharing (`snapshot.rs`, `gc/heap.rs`, `gc/collect.rs`, `gc/mod.rs`)**:
  - Partitioned relocation-free GC objects (primitive arrays, UTF-16 string
    buffers, pointer-free structs) into a dense zero-hole prefix at the start of
    `StoreSnapshot::heap_bytes` during capture while keeping the `WTSN0001` wire
    format unchanged.
  - Exposed `StoreSnapshot::cow_prefix_bytes()` and lazily backed eligible leaf
    prefixes (`>= 64 KiB`, globally capped at 64 live fds) with a sealed Linux
    `memfd` mapped `MAP_PRIVATE | MAP_FIXED` into `OLD_A` on restore, skipping
    prefix `memcpy` and sharing physical pages across isolates with zero
    relocation faults.
  - Tracked `GcHeap::old_a_cow_bytes` and routed Old Space reclamation/shrink
    through anonymous `MAP_FIXED` replacement (`discard_old_pages` /
    `shrink_old_space`) so `MADV_DONTNEED` never resurrects stale snapshot bytes.

## [0.9.0] - 2026-12-07

Contiguous guard-paged `FiberStackSlab` pooling (`4.27×` faster 5,000-way
pooled continuation fan-out) and host-captured stack-switching suspend/resume
APIs (`RunOutcome<R>` / `HostSuspension<R>`), AOT cyclic WasmGC SROA and direct
`call_ref`/`call_indirect` devirtualization (`x64-inc` v51 / `a64-inc` v35),
`1.61×–2.46×` higher pooled WASI Preview 2 & Preview 3 HTTP throughput, native
zero-dependency multi-component composition (`ComponentComposer`,
`NativeComponentComposer`, `NativeComponentContext`, `wtime-run --plug` /
`compose`), C99 host callbacks & embedded WASI HTTP server APIs in
`wtime-c-api`, and topological crates.io/Homebrew tap release automation. Core
crates (`wtime-types`, `wtime-decode`, `wtime-validate`, `wtime-runtime`) and
`wtime-cli` remain `#![forbid(unsafe_code)]` with zero external production
dependencies.

### High-Concurrency Fiber Stack Slabs & Host Continuation API (`tools/wtime-aot/host`)
- **Contiguous guard-paged `FiberStackSlab` pooling (`fiber.rs`, `config.rs`)**:
  - Replaced per-fiber pooled `mmap`/`munmap` churn with chunked guard-paged
    `FiberStackSlab` arenas (up to 256 slots / 64 MiB per slab) using a 3-state
    `Virgin`/`Warm`/`Cold` lifecycle, 1-syscall whole-slab `madvise(MADV_DONTNEED)`
    reset on Linux (`MEM_DECOMMIT` on Windows), and idle cold-slot VMA budget
    collapsing while preserving per-slot `PROT_NONE` guard pages and zeroed
    cross-`Store` isolation.
  - Speeds up `N = 5,000` pooled continuation fan-out (`keep_resident = 64 KiB`)
    from **42.63 ms** (`v0.8.0`) to **24.39 ms** (Wave 1, **1.75×**) and
    **9.98 ms** (Wave 2, **4.27×**), while maintaining sub-100 ns steady-state
    continuation switches (**90.5 ns/round-trip**).
- **Host-captured continuation suspend/resume API (`cont.rs`, `instance.rs`, `gc/collect.rs`, `snapshot.rs`)**:
  - Added `RunOutcome<R>`, `HostSuspension<R>`, `TypedFunc::{call_resumable, call_resumable_tags}`,
    and `Func::{call_resumable, call_resumable_tags}` supporting catch-all or
    tag-filtered host prompts, `resume` / `resume_throw` / `resume_throw_ref`,
    `into_cont_ref`, `abort`, `HostContPinGuard` GC rooting across `Store::gc()`,
    fuel/MPK preservation, and automatic abandoned-suspension cleanup before
    `StoreSnapshot` capture/restore.

### AOT WasmGC Escape Analysis (SROA) & Direct Devirtualization (`tools/wtime-aot`)
- **Cyclic GC SROA, dead-alloc elimination, & `ref.test`/`ref.eq` folding (`x64/opt/stage2.rs`, `x64/opt/gvn/`)**:
  - Extended multi-block GC scalar replacement to cyclic loops and `br_table`
    merges using 3-pass SSA construction over mutated fields only, eliminated
    dead/write-only non-escaping GC allocations, folded `ref.test` and `ref.eq`
    on non-escaping aggregates, and iterated GC SRA up to 6 fixpoint rounds
    (plus post-unroll GC SRA).
- **Direct unguarded `call_ref` & `call_indirect` devirtualization (`x64/opt/inline.rs`, `x64/module.rs`, `aarch64/`)**:
  - Added direct devirtualization for `call_ref`/`return_call_ref` (via
    `FuncRef`, `ConstI64`, `RefCast`, and immutable `StructGet(StructNew)`
    closure fields) and constant-index `call_indirect` on private immutable
    tables across both `Cdylib` and `StoreCdylib` (`X64CiSig::static_targets`),
    plus `FuncRef` GVN CSE and non-zero tracking.
  - Recorded post-Stage-2 devirtualized callees in incremental cache effect
    summaries (`x64-inc` v51, `a64-inc` v35) for byte-exact cold-vs-incremental
    determinism.

### WASI Preview 3 HTTP Fast Paths & Native Multi-Component Composition (`tools/wtime-aot/host`, `tools/wtime-component`, `tools/wtime-component-host`)
- **1.61×–2.46× faster pooled WASI P2 & P3 HTTP serving (`gc/heap.rs`, `store.rs`, `module.rs`, `async_abi.rs`, `canon.rs`, `wasi_p3.rs`, `instance.rs`)**:
  - Added lazy `GcHeap` arena initialization (`GcHeap::new_lazy`), lock-free
    common `FuncType` caching, `RwLock` read-lock canonical type lookups,
    `ModuleInner` trampoline caches, `PrivateMemoryData` `linear_memory_keep_resident`,
    2-tier `FastHandleMap` slabs, CoW `NativeResourcesTemplate`, zero-alloc
    flat-type skipping, cached `Arc<ValType>` + fused immediate outgoing body
    drain in `wasi_p3.rs`, direct positional core instantiation, and
    `wtime-run serve --pooling` resident defaults (`64 KiB` async stacks /
    `256 KiB` linear memories).
  - Measured on 4 pinned cores (`bench_p2_vs_p3_http_server_throughput`):
    direct no-TCP P2 **39.4 µs** (**1.90×** vs `v0.8.0`), P3 **52.7 µs**
    (**2.00×**; P3 call `22.0 µs` < P2 call `26.4 µs`); `workers=1` P2 GET
    **17,286 req/s** (**1.79×**), P3 GET **13,253 req/s** (**1.83×**, 76.7% of
    P2), P3 POST-4KiB **9,635 req/s** (**1.71×**); `workers=4` P2 GET
    **31,663 req/s** (**2.46×**), P3 GET **17,260 req/s** (**1.98×**),
    P3 POST-4KiB **15,133 req/s** (**1.61×**).
- **Native multi-component composition (`wtime-component::{encode, compose}`, `wtime-component-host::{compose, linker, async_canon, main.rs}`)**:
  - Added zero-dep `#![forbid(unsafe_code)]` Component Model binary encoder
    (`encode_component`) and static `ComponentComposer` / `compose_plug` with
    Kahn topological ordering, exact + SemVer interface resolution, diamond
    host-import deduplication, type lifting, and self-validation.
  - Added Layer A zero-recompilation `NativeComponentComposer` (`.cwasm`-serializable),
    Layer B imperative `NativeComponentContext` + `NativeComponentLinker::define_*`
    with shared guest resources and destructors, cooperative single-fiber
    `CrossComponentLowerer` across sync and Component Model Async `0.3` chains,
    repeatable `--plug [IMPORT=]PATH` on `wtime-run run|serve|compile`, and
    the `wtime-run compose` subcommand.

### C99 Embedding SDK & Release Automation (`tools/wtime-c-api`, `.github/workflows/release.yml`, `tools/checks/`)
- **Host callbacks, pooling, & embedded WASI HTTP server in `wtime-c-api` (`wtime.h`, `src/lib.rs`, `tests/c_smoke.rs`, `README.md`)**:
  - Added `wtime_error_new`, `wtime_config_pooling`, `wtime_linker_t`
    (`wtime_linker_new`, `wtime_linker_delete`, `wtime_linker_define_func` with
    RAII `user_data` finalizer, `wtime_linker_instantiate`), and WASI HTTP
    server APIs (`wtime_http_config_*`, non-blocking `wtime_http_server_start` /
    `port` / `shutdown` / `delete` with automatic P2/P3 dispatch, and blocking
    `wtime_serve_wasi_http`).
- **Release automation helpers (`.github/workflows/release.yml`, `tools/checks/release_crates.py`)**:
  - Added `tools/checks/release_crates.py` (with unit tests) to compute and
    verify the topological publish order of the 5 zero-dep core crates.
  - Added `wtime-run compose --help` smoke checks and an optional
    `HOMEBREW_TAP_TOKEN`-gated Homebrew tap push step to `.github/workflows/release.yml`.

## [0.8.0] - 2026-12-07

Sub-100 ns continuation switches and direct `call_async` / `func_wrap_async` /
fuel-yield bridging through active Wasm continuations, AOT GC mid-end GVN/LICM
and interprocedural effect analysis (`x64-inc` v50 / `a64-inc` v34), major WASI
Preview 3 HTTP throughput gains and HTTP/1.1 client connection pooling, expanded
`wtime-c-api` C99 embedding SDK (snapshots, `.cwasm`, WASI P3, config APIs),
and full release automation (20 target archives + Homebrew `wtime.rb` +
multi-arch GHCR images). Core crates (`wtime-types`, `wtime-decode`,
`wtime-validate`, `wtime-runtime`) and `wtime-cli` remain
`#![forbid(unsafe_code)]` with zero external production dependencies.

### Stack Switching & Cooperative Async Bridging (`tools/wtime-aot/host`)
- **Sub-100 ns continuation round-trips (`cont.rs`, `fiber.rs`)**:
  - Eliminated per-switch `ContFiber` scratch buffer zero-initialization and
    large `ResumeMsg`/`FiberExit` moves with in-place ABI word transfer slots,
    zero-copy `ActivePrompt` descriptors, a 1-entry inline `last_suspend_tag`
    cache, single-lookup `ContArena::take_if_suspended`, and fast-path
    `synced_code_ranges` / conditional `MXCSR`/`x87 CW` restores in
    `wtime_fiber_switch`.
  - Improves steady-state `resume`/`suspend` round-trip latency from **199.1 ns**
    to **88.3 ns/round-trip** (~44 ns per context switch, **2.25×** faster) and
    `N = 5,000` simultaneous pooled fan-out from **45.9 ms** to **42.63 ms**.
- **Direct `call_async`, `func_wrap_async`, & `fuel_async_yield_interval` through active continuations (`fiber.rs`, `cont.rs`, `instance.rs`)**:
  - Separated the enclosing `CallAsync` root fiber (`ACTIVE_ASYNC_FIBER`) from
    the active fiber (`ACTIVE_FIBER`) so Wasm `stack-switching` continuations
    running beneath `call_async` (including arbitrarily nested `resume` chains,
    peer `switch` continuations, parked continuations resumed across distinct
    `call_async` invocations, and `cont.new` wrapping async host imports) can
    transparently invoke `func_wrap_async` host imports (including WASI Preview 3
    async host calls and `waitable-set.wait`) and cooperatively yield on
    `fuel_async_yield_interval`.
  - Detaches and re-links the full `[ACTIVE_FRAME ..= async_ctrl.root_frame]`
    chain across every `Poll::Pending`, preserves moving WasmGC root relocation
    across nested continuation + async stacks, cooperatively unwinds all nested
    `ContFiber`s and Rust futures on `CallAsync::drop`, guards synchronous host
    callbacks and cross-`Store` calls from hijacking an enclosing async fiber,
    avoids holding duplicate `SharedMemoryReadGuards` across `Poll::Pending`,
    and fixes Windows CET nested `WinOsFiber` return targeting via
    `get_current_fiber()` + `win_resume_fiber`.

### AOT GC Mid-End Optimizations & Lowering Parity (`tools/wtime-aot`, `tools/wtime-aot/host`)
- **GC GVN, LICM, interprocedural effects, & tail inlining (`ssa.rs`, `x64/`, `aarch64/`)**:
  - Added GC read GVN (`struct.get`, `array.get`, `array.len`, `ref.test`,
    `ref.cast`) and loop-invariant GC hoisting (`GcEffectSummary` /
    `writes_gc` + `allocs_gc` interprocedural effect propagation across module
    call graphs, bumping `x64-inc` v49 → v50 and `a64-inc` v33 → v34).
  - Added intra-module and cross-module `return_call` tail-call inlining,
    non-null/i31 write-barrier elision across both `--backend x64` and
    `--backend aarch64`, and AArch64 GC null-check elision parity.

### WASI Preview 3 HTTP Throughput & Client Pooling (`tools/wtime-component`, `tools/wtime-component-host`)
- **2.7×–4.8× faster WASI Preview 3 HTTP serving (`async_abi.rs`, `instance.rs`, `wasi_p3.rs`, `wasi_http.rs`)**:
  - Replaced per-byte `Vec<Val>` stream boxing with contiguous byte buffers
    (`StreamStorage::Bytes`) for `stream<u8>` reads/writes/relays, `Arc`-shared
    `PreRootPlan` and component ABI tables across pooled instances, switched
    canonical ABI lookups to `std::ptr::eq`, and fast-pathed HTTP header parsing
    and host body draining.
  - Improves WASI P3 `GET /hello` from **2,667 → 7,228 req/s** (`2.71×`) on 1
    worker and **2,979 → 8,736 req/s** (`2.93×`) on 4 workers, WASI P3
    4 KiB streaming `POST /echo` + trailers from **1,226 → 5,641 req/s**
    (`4.60×`) on 1 worker and **1,959 → 9,376 req/s** (`4.79×`) on 4 workers,
    and WASI P2 `GET /fast` from **5,403 → 9,652 req/s** (`1.79×`) on 1 worker
    (**12,889 req/s** on 4 workers).
- **WASI Preview 3 HTTP/1.1 client connection pooling & `request.get-options` (`wasi_p3.rs`)**:
  - Added HTTP/1.1 Keep-Alive connection pooling (`h1_pool`) with idle socket
    eviction and automatic idempotent stale-connection retry for
    `wasi:http/client@0.3.0`, plus `[method]request.get-options`.

### C99 Embedding SDK & Release Automation (`tools/wtime-c-api`, `.github/workflows/release.yml`, `docs/`)
- **Expanded `wtime-c-api` C99 SDK (`wtime.h`, `src/lib.rs`, `tests/c_smoke.rs`, `README.md`)**:
  - Added `.cwasm` precompiled bundle serialize/deserialize, `StoreSnapshot`
    capture/restore FFI, `wtime_run_wasi_p3_command`, engine configuration and
    WASI network/epoch FFI APIs, end-to-end C99 smoke tests, and full SDK
    documentation in `tools/wtime-c-api/README.md`.
- **Release pipeline & documentation (`.github/workflows/release.yml`, `tools/wtime-component-host/README.md`, `docs/`)**:
  - Wired `wtime-c-api` archives across all 4 release targets (20 checksummed
    archives total + `SHA256SUMS.txt`), automated Homebrew formula generation
    (`wtime.rb`) attached to GitHub Releases, and native multi-arch
    (`linux/amd64` + `linux/arm64`) `ghcr.io/<owner>/wtime-run` container image
    publishing.
  - Rewrote `tools/wtime-component-host/README.md` for `wtime-run` / WASI P2 &
    P3 serving, added `v0.8.0` benchmarks to `docs/benchmarks.md`, and refreshed
    `README.md`, `docs/development.md`, `docs/release-readiness.md`,
    `tools/wtime-aot/README.md`, and `tools/wtime-bindgen/README.md`.

## [0.7.1] - 2026-12-06

Stack-switching runtime optimizations, dedicated continuation fiber stack sizing
and pooling, warm fiber pool eviction fix, and `StoreSnapshot` serialization for
unstarted continuations in `wtime-aot-host`. Core crates (`wtime-types`,
`wtime-decode`, `wtime-validate`, `wtime-runtime`) and `wtime-cli` remain
`#![forbid(unsafe_code)]` with zero external production dependencies.

### Stack Switching, Fiber Pooling, & Snapshot Support (`tools/wtime-aot/host`)
- **Zero-allocation continuation fast path & cached suspend type lookup (`cont.rs`, `types.rs`)**:
  - Replaced per-operation `Vec` allocations across `resume`, `suspend`, `switch`,
    `cont.bind`, and fiber return paths with inline stack buffers (`WordBuf` for up
    to 16 `u64` words and `HandlerBuf` for up to 8 handlers, spilling transparently
    to `Vec` for wider signatures/handler tables).
  - Removed the per-`resume` `cont_results.to_vec()` clone and added a 1-entry
    inline + per-`Store` `(tag_fcid, resume_func_cid) -> suspended_cont_cid` cache
    in `ContArena` (eliminating per-`suspend` `RwLock` + canonical rec-group key
    allocations; `intern_final_cont_cid` also now publishes the types snapshot on
    cache miss).
  - Achieves **199.1 ns/round-trip** (~100 ns per context switch) across 200,000
    `resume`/`suspend` yields in release mode.
- **Dedicated `Config::cont_stack_size`, separate continuation warm pool, & overflow scrub fix (`config.rs`, `fiber.rs`, `cont.rs`)**:
  - Added `Config::cont_stack_size(bytes)` and `Engine::get_cont_stack_size()`,
    defaulting to `min(async_stack_size, 2 MiB)` (32× leaner than the 64 MiB
    `async_stack_size` default) across both guarded fiber stacks and the Windows
    CET `CreateFiberEx` path.
  - Split `EnginePool` warm stack reuse into separate `free_stacks` (`Async`) and
    `free_cont_stacks` (`Cont`) buckets with exact-size matching so large async
    stacks and compact continuation stacks never cross-contaminate.
  - Fixed `PooledFiberStack::drop` to reserve a warm slot atomically
    (`try_reserve_warm_stack`) before running `scrub_for_reuse(keep_resident)` so
    overflow stacks evicted past `max_unused_warm_slots` skip `madvise`/`memset`
    and `munmap` directly — restoring `N = 5,000` simultaneous pooled fan-out
    (`cont_stack_size = 64 KiB`, `keep_resident = 64 KiB`, `max_unused_warm_slots = 100`)
    to **44.54 ms**.
- **Unstarted `ContBody::Start` continuation serialization in `StoreSnapshot` (`snapshot.rs`, `cont.rs`)**:
  - `capture_snapshot` and `restore_snapshot` now reject only live **suspended**
    mid-execution fibers (`has_suspended_fibers()`), while serializing and
    restoring unstarted `ContBody::Start` continuations (sweeping unreachable
    unstarted ones before compaction) and `contref` values across GC structs, GC
    arrays, defined/standalone globals, dynamic tables, and bound continuation
    arguments (scalars, `v128`, GC refs, `funcref`s, `externref`s, nested
    `contref`s, and permanently consumed handles).
  - Added backwards-compatible v1/v2 wire framing (emitting v1 when no
    continuations are present and v2 when continuations exist) with full
    `SnapshotValidator` type checking, cross-Engine `cid_remap` remapping, and
    generation bounds validation (rejecting mismatched live `contref` types and
    forged future-generation handles).

## [0.7.0] - 2026-12-06

Production WASI HTTP/1.1 & HTTP/2 (`h2` / `h2c`) serving with per-worker pooled
`NativeComponentInstancePre` + `PoolingAllocationConfig`, official WASI Preview 3
(`wasi:http/handler@0.3.0`) server support, zero-dependency RFC 9113 HTTP/2 &
RFC 7541 HPACK stack, hardened Windows `WTAOTC01` artifact cache & `WTCMP01`
precompiled `.cwasm` bundles (`wtime-run compile` / `--allow-precompiled`),
multi-file `wit/` + `wit/deps/` & guest Rust bindgen, standalone C99 embedding
SDK (`tools/wtime-c-api`), and distribution tooling (`cargo-binstall`,
`Dockerfile`, Homebrew formula generator). Core crates (`wtime-types`,
`wtime-decode`, `wtime-validate`, `wtime-runtime`) and `wtime-cli` remain
`#![forbid(unsafe_code)]` with zero external production dependencies.

### Pooled Multi-Worker HTTP Server, WASI Preview 3 HTTP Server, & Operational CLI (`tools/wtime-component-host`, `tools/wtime-wasi-host`)
- **Pooled `NativeComponentInstancePre` HTTP/1.1, HTTPS, & HTTP/2 server (`wasi_http.rs`, `wasi_p3.rs`)**:
  - Upgraded WASI Preview 2 (`serve_wasi_http` / `serve_wasi_http_fallible`) to
    pre-link once per worker via `NativeComponentInstancePre` and reuse pooled
    slots via `PoolingAllocationConfig`, doubling 1-worker throughput vs. `v0.6.0`
    (**4,618.0 req/s** HTTP/1.1, **2.04×**; **4,532.6 req/s** HTTPS TLS 1.3,
    **2.06×**; scaling to **8,619.1 req/s** H1 / **8,437.2 req/s** TLS 1.3 on 4
    pinned cores).
  - Added per-request `max_fuel`, independent per-request monotonic
    `InterruptHandle` deadlines + `EpochTimeoutFuture` (preventing multi-server
    `Engine` epoch interference and cancelling async-suspended guests), off-reactor
    `ServerShutdownWatchdog` + `ActiveStoreGuard` preempting non-yielding Wasm
    guests at `shutdown_timeout`, and RAII `RequestMetricsGuard` telemetry across
    HTTP/1.0, HTTP/1.1, and HTTP/2 (including peer-reset/cancelled streams).
- **Official WASI Preview 3 (`wasi:http/handler@0.3.0` / `0.3.*`) HTTP server (`wasi_p3.rs`, `async_abi.rs`, `instance.rs`)**:
  - Added `run_wasi_p3_http_handler_async`, `run_wasi_p3_http_handler_with_config_async`,
    `serve_wasi_p3_http`, and `serve_wasi_p3_http_fallible` with true post-`task.return`
    live streaming (`AsyncStateTable::peek_root_task_returned_in`), host-owned
    pass-through relay support (`stream_writable_is_host` / `future_writable_is_host`),
    discard-mode incoming body draining for trailers, automatic `WasiP3Types`
    resolution, and strict async-lift / nominal resource signature validation.
  - Achieves **2,775.9 → 5,532.2 req/s** (HTTP/1.1), **2,835.8 → 5,607.8 req/s**
    (`h2c`), and **2,892.6 → 5,740.6 req/s** (TLS 1.3 `h2`) across `1 → 4` workers.
- **Process `ShutdownSignal` & `wtime-run` auto-dispatch (`shutdown_signal.rs`, `main.rs`)**:
  - Added cross-platform `ShutdownSignal` (`SIGINT`/`SIGTERM` via process-lifetime
    Unix `pipe2(O_CLOEXEC | O_NONBLOCK)` self-pipe preserving `errno` and third-party
    handlers; Windows `SetConsoleCtrlHandler` with worker dispatch and graceful
    `CTRL_CLOSE`/`CTRL_SHUTDOWN` drain hold).
  - Upgraded `wtime-run` to auto-dispatch WASI Preview 3 CLI (`wasi:cli/run@0.3.0`),
    Core Wasm `wasi:threads` (with process-wide termination on trap/`proc_exit` and
    shared epoch deadline), and `wtime-run serve` (`wasi:http/incoming-handler@0.2.x`
    and `wasi:http/handler@0.3.x`) with `--pooling`, `--access-log`, `--no-http2`,
    `--max-fuel`, `--epoch-ms`, and `--shutdown-timeout-ms`.

### Zero-Dependency RFC 9113 HTTP/2 & RFC 7541 HPACK (`tools/wtime-component-host/src/http2/`)
- **100% `#![forbid(unsafe_code)]`, zero-dependency HTTP/2 server, client, & pool**:
  - Implemented RFC 7541 Appendix B Huffman codec, HPACK static/dynamic tables with
    deferred `SETTINGS_HEADER_TABLE_SIZE` ACK boundaries, RFC 9113 binary framing,
    `HEADERS`+`CONTINUATION` contiguity, stream-scoped error recovery keeping HPACK
    sync, and anti-DoS guards (`CVE-2023-44487` rapid-reset, empty `DATA`, control
    floods, and bounded receive buffers).
  - Implemented non-blocking reactor-driven `H2ServerConn` (`h2c` prior-knowledge
    sniffing & TLS 1.3 ALPN `h2` with HTTP/1.1 coexistence), `H2ClientConn`
    (full-duplex upload/response pumping, RFC 9113 §8.1 early `RST_STREAM(NO_ERROR)`
    preservation, `1xx` informational handling), `H2ClientPool` (atomic
    `H2StreamPermit` capacity reservation, idle socket caps/expiry, local `GOAWAY`
    drain), RFC 9113 §8.2.3 `Cookie` joining, `Expect: 100-continue` with pre-100
    `413`/`417` validation, `Content-Length` enforcement, true wire-flushed
    `H2SendCompletion`, and HTTP/1.1-only ALPN on HTTPS `CONNECT`.
  - Pooled WASI P2 HTTP/2 reaches **4,814.5 → 8,942.9 req/s** (`h2c`) and
    **4,825.9 → 8,607.9 req/s** (TLS 1.3 `h2`, `96.3%` of `h2c`) on 4 pinned cores.

### Hardened Windows `WTAOTC01` Cache & Precompiled `.cwasm` Bundles (`tools/wtime-aot/host`, `tools/wtime-component-host`)
- **Hardened Windows on-disk `WTAOTC01` AOT cache (`os_windows.rs`, `cache.rs`)**:
  - Enabled native Windows `WTAOTC01` artifact caching backed by strict Win32
    handle-relative directory validation, reparse-point/symlink rejection, DACL
    owner/restricted-SID checks, atomic publish (`FILE_RENAME_INFO` /
    `MOVEFILE_REPLACE_EXISTING` fallback), and bounded SHA-256 verification.
- **Precompiled `.cwasm` bundles (`WTCMP01` + `WTMS0002`, `precompiled.rs`, `wtime-run compile`)**:
  - Added signed/checksummed single-file `.cwasm` serialization for Core Wasm
    modules (`WTMS0002`) and full Component Model graphs (`WTCMP01`) with explicit
    opt-in loading (`--allow-precompiled`, `Config::enable_compiler(false)`),
    strict raw-Wasm vs. precompiled detection, and atomic temp-file writes.
  - Real `2.70 MiB` `wasm32-wasip2` Rust stdlib component serializes to `2.89 MiB`
    `.cwasm` and loads in **3.68 ms** (`3.37×` faster than `12.39 ms` cold compile)
    with `enable_compiler(false)` and zero AOT compiler invocation.

### Multi-File WIT + Guest Bindgen, C99 Embedding SDK, & Distribution (`tools/wtime-component`, `tools/wtime-bindgen*`, `tools/wtime-c-api`)
- **Multi-file `wit/` + `wit/deps/` packages & guest Rust codegen (`wit.rs`, `wtime-bindgen`, `wtime-bindgen-macro`)**:
  - Added directory-based WIT package loading (`parse_wit_path`, `wit/` +
    `wit/deps/`, forward declarations, unified namespace collision checks, exact
    SemVer + prerelease resolution) and `--guest` / `guest: true` Rust guest
    bindings (`wtime-bindgen --guest`, `bindgen!({ guest: true, ... })`) emitting
    typed guest import wrappers, canonical ABI lifting/lowering, export traits,
    and `export!` macros.
- **Standalone C99 embedding crate (`tools/wtime-c-api`, `include/wtime.h`)**:
  - Added `libwtime_c_api` (`cdylib` + `staticlib`) with a clean C99 header
    (`wtime.h`), panic-safe `catch_unwind` FFI boundary, `wtime_engine_t` /
    `wtime_module_t` / `wtime_store_t` / `wtime_instance_t`, `wtime_bytes_t`,
    fuel/epoch/memory/host-callback APIs, `wtime_instance_call` & fast
    `wtime_instance_call_i32_i32_to_i32` (**187.6–190.0 ns/call**, **5.26–5.33M
    calls/s** from `cc -std=c99 -O3`).
- **Packaging & distribution (`Cargo.toml`, `Dockerfile`, `tools/checks/homebrew_formula.py`, `.github/workflows/release.yml`)**:
  - Added `[package.metadata.binstall]` across `wtime-cli`, `wtime-aot`,
    `wtime-run`, and `wtime-bindgen`; multi-stage hardened distroless
    `Dockerfile` + `.dockerignore`; SHA-256-verified Homebrew formula generator
    (`homebrew_formula.py`); and release workflow `--version` tag-parity checks.

### Security, Quality, & Verification
- Remediated all verified findings from 8 dual GPT-6.2 Daybreak `xhigh` code
  reviews (`gpt-6.2-sol` and `gpt-6.2-astra` across all 4 roadmap domains) with
  dedicated regression tests.
- Zero violations on `dependency_budget.py`, 584/584 discharged opcodes on
  `opcode_coverage.py --require-complete`, 100% pass on `release_audit.py` and
  `release_audit.py --portable`, `RUSTDOCFLAGS="-D warnings" cargo doc`, and
  `cargo package --locked --workspace --exclude wtime-conformance`.

## [0.6.0] - 2026-12-04

Real `rustc 1.99.0 --target wasm32-wasip2` end-to-end execution with Component
Model SemVer `0.2.x`/`1.x` linking & `NativeComponentInstancePre`, multi-core
true-streaming HTTP/1.1 & inbound TLS 1.3 server termination, official WASI
Preview 3 (`0.3.0`) host interfaces & zero-dependency `wtime-bindgen-macro`
proc-macro crate, AArch64 NEON/GC/DWARF `.eh_frame` parity, hardened `WTAOTC01`
on-disk AOT artifact caching, and multi-threaded `wasi:threads` execution on
`SharedMemory`. Core crates (`wtime-types`, `wtime-decode`, `wtime-validate`,
`wtime-runtime`) and `wtime-cli` remain `#![forbid(unsafe_code)]` with zero
external production dependencies.

### Real `wasm32-wasip2` End-to-End Execution, SemVer `0.2.x` Linking, & `NativeComponentInstancePre` (`tools/wtime-component`, `tools/wtime-component-host`)
- **Component Model SemVer `0.2.x` / `1.x` compatible host-linker lookup**:
  - Added exact-match-first, highest-compatible-version SemVer resolution across
    `wtime-component` and `wtime-component-host` with overflow-free arbitrary-precision
    decimal comparison (`0.2.*` and `1.*.*` tracks), strict rejection of cross-minor
    `0.2` vs `0.3` and cross-major `1.0` vs `2.0`, exact-name enforcement on explicit
    nested `instantiate` arguments, and unified kind-aware validation/alias resolution.
- **Real `rustc 1.99.0 --target wasm32-wasip2` WASI `0.2.12` compatibility**:
  - Added additive WASI `0.2.12` exports (`wasi:filesystem/types::link-count`,
    `wasi:cli/exit::exit-with-code`, `wasi:sockets/tcp::duration`, `network`
    resource exports on `tcp-create-socket`/`udp-create-socket`), destination-capped
    `wasi:io/streams::splice` (zero byte loss on `NoSpc`), and cooperative async
    `blocking-write-zeroes-and-flush` over `OsReactor`.
  - Added `NativeComponentInstancePre<T>` (`Send + Sync`, `Clone`, upfront
    import/engine/store-bound-destructor validation via
    `NativeComponentLinker::instantiate_pre`) and real `rustc --target wasm32-wasip2 -O`
    CLI, filesystem, symlink, TCP/UDP/DNS, and 4-way concurrent barrier E2E tests
    enforced in Linux x64 & ARM64 CI via `WTIME_REQUIRE_WASIP2_TESTS=1`.
  - Real `2.70 MiB` `rustc 1.99.0 --target wasm32-wasip2 -O` Rust stdlib CLI binary:
    **8.61 ms** cold compile → **2.54 ms** warm `WTAOTC01` disk cache hit
    (**3.4× faster**), and **301.1 µs** `NativeComponentInstancePre::instantiate` +
    `run_wasi_p2_command`.

### Multi-Core Streaming HTTP/1.1 Server & Inbound TLS 1.3 Termination (`tools/wtime-component-host`)
- **Multi-core parallel worker scaling (`HttpServerConfig::workers`)**:
  - Added `workers` (`1` default, `0` auto-detect CPUs, `N > 1` parallel OS workers
    each owning an independent `AsyncComponentRuntime` + `OsReactor` +
    `NativeComponentLinker` sharing a cloned `TcpListener`, atomic `max_requests`,
    race-free stop-coordinator wakers, and `StopOnUnwindGuard` panic isolation).
- **True bidirectional incremental streaming & SSE**:
  - Flushes HTTP/1.1 status + headers immediately upon `response-outparam.set` and
    pumps guest `output-stream.write` / `flush` chunks live onto plain or TLS sockets
    while the guest continues executing/sleeping, with deduplicated wakers,
    cumulative per-request `read_timeout`, compacted receive buffers, `HEAD` error
    body suppression, prohibited trailer framing validation, and streaming chunked
    incoming request bodies with 64 KiB backpressure and `incoming-body.finish`
    discard-to-trailers mode.
- **Inbound HTTPS TLS 1.3 termination (`TlsServerConfig`, `--features tls`)**:
  - Added non-blocking reactor-driven `rustls::ServerConnection` TLS 1.3 termination
    (`ring`, ALPN `http/1.1`), authenticated `close_notify` vs `UnexpectedEof`
    handling, aborted close-delimited truncation signaling, and `wtime-run serve`
    flags `--workers`, `--tls-cert`, `--tls-key`, and `--cache-dir` with upfront
    credential validation before binding.
  - On 32 concurrent Keep-Alive clients (`3,200` reqs/round): plaintext HTTP/1.1
    scales **2,262 → 4,653 → 7,686 req/s** (`1 → 4 → 8` workers, **3.40×**);
    inbound **HTTPS TLS 1.3** scales **2,205 → 5,185 → 7,091 req/s** (**3.22×**,
    sustaining `92.3%` of plaintext throughput at 8 workers).

### Official WASI Preview 3 (`0.3.0`) Host Interfaces & Zero-Dep `wtime-bindgen-macro` (`tools/wtime-component`, `tools/wtime-component-host`, `tools/wtime-bindgen-macro`)
- **WASI Preview 3 (`0.3.0`) host interfaces (`wasi_p3.rs`, `async_abi.rs`, `canon.rs`)**:
  - Implemented `wasi:clocks/{types,monotonic-clock,system-clock}@0.3.0` (`mark`,
    signed `instant`), `wasi:random/{random,insecure,insecure-seed}@0.3.0` (OS
    CSPRNG for secure random, clamped `max-len`), `wasi:cli/{types,environment,exit,
    stdin,stdout,stderr,run,terminal-*}@0.3.0`, `wasi:filesystem/{types,preopens}@0.3.0`
    (WIT variants, `readlink-at`/`symlink-at`/`link-at`, non-blocking incremental
    cursor streaming, read-only open rights), `wasi:sockets/{types,ip-name-lookup}@0.3.0`
    (distinct socket/DNS error variants, `tcp-socket` & `udp-socket`, shared-ownership
    derived streams, undelivered resource cleanup on stream drop), and
    `wasi:http/{types,client}@0.3.0` (`fields.copy-all`, `request-options-error`,
    cancellation-safe `P3HttpSendGuard`, cooperative trailer forwarding, RFC 9112
    `1xx` + parsed chunked completion, distinct first-byte & between-bytes timeouts).
  - Multiplexes **32 concurrent WASI `0.3.0` components** (`5 ms` `wait-for`) on
    1 `AsyncComponentRuntime` thread in **7.39 ms** wall (**231.1 µs/component**,
    **21.6×** faster than `160 ms` sequential).
- **Standalone zero-dependency `#![forbid(unsafe_code)]` `wtime-bindgen-macro` (`tools/wtime-bindgen-macro`)**:
  - Added `bindgen!("...")` and `bindgen!({ inline, path, world, async_exports,
    async_imports, derive_serde, module_prefix })` proc-macro crate with
    `::core::include_bytes!` rebuild tracking, consistent relative path resolution,
    UTF-8-safe raw string unescaping, and hygienic `::core::compile_error!` diagnostics.

### AArch64 NEON/GC/DWARF Parity, Hardened `WTAOTC01` Artifact Cache, & `wasi:threads` (`tools/wtime-aot`, `tools/wtime-aot/host`, `tools/wtime-wasi-host`)
- **AArch64 NEON, GC Bulk Ops, & DWARF `.eh_frame` parity (`tools/wtime-aot/src/aarch64/`)**:
  - Vectorized AArch64 NEON GC `array.fill` (`i16`/`i32`/`i64` via `dup` + 32-byte
    `stp q30, q30` + tails) and fast non-overlapping `array.copy` (`ldp`/`stp q30, q31`).
  - Added 17 `llvm-mc`-verified ARMv8-A NEON encodings & lowerings (`REV16`/`REV32`/
    `REV64`/`TBL2`, `UMAXV`, `CMEQ+UMAXV`, `ADDV` bitmasks, `i32x4.dot_i16x8_s`,
    pure-NEON `i64x2.mul`, `MOVI`, constant SIMD shifts, `trunc_sat_f64x2`).
  - Emitted full AArch64 `StoreCdylib` DWARF `.eh_frame` FDEs for hot code,
    startup-split cold fragments, dedicated pre-frame stack-limit trap stubs, and
    exact cold epilogue restore transitions.
- **Hardened `WTAOTC01` on-disk AOT artifact cache (`Config::artifact_cache_dir`, `cache.rs`)**:
  - Added 120-byte `WTAOTC01` envelope with SHA-256 + full engine/WTPGO2 config
    fingerprint, 512 MiB bounded stream read & publish caps, Unix `O_NOFOLLOW |
    O_DIRECTORY | O_CLOEXEC` with trailing-slash/`.` normalization, `0o700`/`0o444`
    permissions, atomic `renameat`, and safe non-Unix bypass until Windows ACL &
    handle-relative validation is implemented.
- **Multi-threaded `wasi:threads` (`wasi::thread-spawn`, `threads.rs`, `memory.rs`, `preview1.rs`)**:
  - Added `WasiThreadsConfig`, `WasiThreadsCtx`, synchronous child startup handshake
    (returning `-1` on instantiation failure), WASI-threads-compliant process-wide
    termination on child trap or `proc_exit` (interrupting parent/siblings & waking
    blocked `memory.atomic.wait` waiters), cycle-free `Weak` linker snapshots,
    serialized owner `join_all_threads()`, child fuel seeding, shared Preview 1 FD
    tables across threads, live-TID uniqueness, and uniform 64-bit aligned atomic
    `SharedMemory::read_bytes`/`write_bytes`.
  - On `64M` SplitMix64 steps + `i64.atomic.rmw.xor` reduction: **68.99 ms** (`1`
    thread) → **18.66 ms** (`4` threads, **3.70×**) → **13.66 ms** (`8` threads,
    **5.05×**), bit-exact parity `0x286ecb6fe8c9dc37`.

### Security, Quality, & Verification
- Remediated all verified findings from dual GPT-6.2 Daybreak `xhigh` code reviews
  (`gpt-6.2-sol` and `gpt-6.2-astra`) across all four tracks with dedicated
  regression tests.
- Zero violations on `dependency_budget.py`, 584/584 discharged opcodes on
  `opcode_coverage.py --require-complete`, 180/180 `fuzz_tiers.py` + 35/35
  `fuzz_aot.py` zero mismatches, full `RUSTDOCFLAGS="-D warnings"`, and 100% green
  multi-OS CI across Linux x86-64, Linux ARM64, macOS Apple Silicon, and Windows x86-64.

## [0.5.0] - 2026-12-04

Zero-dependency cross-platform OS I/O reactor (`epoll`/`kqueue`/`WSAPoll`),
reactor-driven HTTP/1.1 Keep-Alive server & pooled outbound HTTP/HTTPS client
with opt-in `rustls` TLS 1.3, Component Model Async (`0.3` preview) binary
decoding/execution aligned to upstream `wasmparser` opcodes, standalone
zero-dependency WIT-to-Rust `wtime-bindgen` codegen & CLI, incremental Old-Gen
GC sweeping, x64 vectorized GC array bulk ops, seeded native AOT differential
fuzzing across 7 WebAssembly 3.0 families, and complete `register-executor`
table op closure. Core crates (`wtime-types`, `wtime-decode`, `wtime-validate`,
`wtime-runtime`) and `wtime-cli` remain `#![forbid(unsafe_code)]` with zero
external production dependencies.

### Cross-Platform OS I/O Reactor, HTTP/1.1 Keep-Alive, & Opt-In TLS 1.3 (`tools/wtime-wasi-host`, `tools/wtime-component-host`)
- **Zero-dependency native OS I/O reactor (`tools/wtime-wasi-host/src/os_reactor.rs`)**:
  - Added `OsReactor` backed by `epoll` + `eventfd` on Linux (with reactor-owned
    `F_DUPFD_CLOEXEC` descriptors and monotonic registration IDs), `kqueue` +
    `EVFILT_USER` on macOS/FreeBSD/OpenBSD/NetBSD (with full `EV_RECEIPT`
    rollback and 32-bit-safe registration IDs), and `ws2_32` `WSAPoll` +
    loopback UDP waker on Windows.
- **Event-driven `AsyncComponentRuntime` & WASI Preview 2 (`async_rt.rs`, `wasi_net.rs`, `wasi_p2.rs`)**:
  - Replaced timer threads and 1–5 ms polling loops with `OsReactor` + a
    cancellable `BinaryHeap` timer wheel (`TimerRegistration`), zero-timeout
    reactor polling between bounded runnable batches (anti-starvation),
    per-waiter `Waker` capture for combinators, `Weak<ReactorHub>` task wakers,
    non-panicking Condvar fallback, deduplicated sync WASI `poll`, cooperative
    async TCP `blocking-write-and-flush` / `blocking-flush`, and unified
    `io_timeout` deadlines on async `blocking-read`.
  - Multiplexes **64 concurrent WASI P2 components** (`32 × 5 ms` monotonic
    timers + `32 ×` loopback TCP echo clients) on a single reactor thread in
    **5.95 ms** median (**92.9 µs/component** effective).
- **Non-blocking `serve_wasi_http`, HTTP/1.1 Keep-Alive Pooling, & Opt-In `rustls` TLS 1.3 (`wasi_http.rs`)**:
  - Added non-blocking reactor-driven `serve_wasi_http` with HTTP/1.1
    Keep-Alive, `Expect: 100-continue` handling, RFC 9112 HTTP/1.0 no-chunked
    framing, lone-`1xx` final status rejection, and removable `idle_wakers`.
  - Added bounded outbound `HttpConnectionPool` for HTTP/1.1 and HTTPS
    Keep-Alive reuse with case-sensitive idempotent retry, `CONNECT` tunnel
    exclusion, and stale-connection retry (**2.13×** speedup on HTTP/1.1:
    `154.4 µs/req` → `72.6 µs/req`).
  - Added opt-in `tls` Cargo feature (`rustls 0.23` + `ring` + `webpki-roots` +
    `rustls-pemfile`) with deadline-aware TLS handshake & first-byte I/O,
    keeping default features 100% zero external deps and
    `#![forbid(unsafe_code)]` (**25.77×** speedup on TLS 1.3 Keep-Alive:
    `1,774.1 µs/req` → `68.9 µs/req` across 502 requests on 1 TLS session).

### Component Model Async (`0.3` Preview) & Standalone `wtime-bindgen` (`tools/wtime-component`, `tools/wtime-component-host`, `tools/wtime-bindgen`)
- **Component Model Async (`0.3` preview) binary format, WIT parser, & dual runtimes**:
  - Added `ValType::{Future, Stream, ErrorContext}`, `ComponentFuncType::is_async`,
    `CanonOpt::{Async, Callback}`, `MAX_FLAT_ASYNC_PARAMS = 4`, and all upstream
    `wasmparser-0.264.0`-aligned async canonical built-ins (`task.cancel`,
    `task.return`, `context.{get,set}`, `thread.yield`, `subtask.{cancel,drop}`,
    `stream.*`, `future.*`, `error-context.*`, `waitable-set.*`, `waitable.join`,
    `backpressure.{inc,dec}`) with transitive `borrow<R>` rejection, required
    `memory`/`realloc` validation, and `is_async` linker matching.
  - Implemented per-instance async handle namespaces, per-task `task.return`
    stacks, upfront buffer validation, blocked read payload commits, cooperative
    fiber/callback `waitable-set.wait`, `func_async` routing for native
    `canon lower (async)`, `may_leave` checks on all built-ins, and journaled
    owned-resource rollback across both `wtime-component` and
    `wtime-component-host`.
- **Standalone zero-dependency `#![forbid(unsafe_code)]` WIT-to-Rust `wtime-bindgen` (`tools/wtime-bindgen`)**:
  - Generates strongly-typed Rust structs/enums/variants/flags/resources,
    WASI 0.3 async handles (`FutureHandle<T>`, `StreamHandle<T>`,
    `ErrorContextHandle`), `Host`/`AsyncHost` traits, canonical package-qualified
    `add_to_linker`/`add_to_linker_async` helpers (including named type and
    resource registrations), and pre-bound `TypedComponentFunc<P, R>` world
    export wrappers with dynamic fallback and collision-free identifier hygiene,
    verified by compiling and executing generated bindings directly against
    `libwtime_component_host.rlib`.

### Incremental Old-Gen GC Sweeping, Vectorized GC Array Ops, Native AOT Differential Fuzzer, & `register-executor` (`tools/wtime-aot`, `tools/wtime-aot/host`, `crates/wtime-runtime`)
- **Incremental Old-Gen GC Sweeping (`IncrementalPhase::Sweeping`, `Store::gc_incremental_active`)**:
  - Decoupled STW Remark from full-heap Old-Gen sweeping so subsequent
    `Store::gc_incremental_step(budget)` slices sweep Old Space incrementally
    with full swept-range card finalization, Remark bump-promotion card
    recording, O(1) cross-slice free-list coalescing and dead-suffix tail
    trimming, mid-sweep Minor GC promotion safety, and fallible snapshot-restore
    preservation (**3.58 µs** median slice, **45.5 µs** max Remark pause vs
    `284.9 µs` STW and `68.7 µs` `v0.4.0` Remark+Sweep on 20k live Old-Gen
    structs).
- **x64 Vectorized GC `array.fill` (`i16`/`i32`) & Non-Overlapping `array.copy`**:
  - Packed `i16`/`i32` GC array fills into 64-bit `rep stosq` runs with exact
    tail stores, routed non-overlapping `array.copy` to fast forward copy, and
    removed the `movq xmm14, r10` bump-probe round trip (**7.52 GB/s** effective
    array write throughput).
- **Seeded Native AOT Differential Fuzzer (`tools/wtime-aot/host/tests/aot_diff_fuzz.rs`, `tools/checks/fuzz_aot.py`)**:
  - 7-family deterministic generator (scalar/wide-arith/tail-call,
    multi-memory/memory64/custom-page-sizes, SIMD/relaxed-SIMD, WasmGC/descriptors,
    exceptions, shared atomics, polymorphic `call_indirect`/`call_ref`/PGO/`stack-switching`)
    verifying bit-exact returns, quiet-NaN rules, normalized trap codes, uncaught
    exception payloads, and exported memory/global state across `Decoded`,
    `Register`, `wtime-aot-host` (`None`/`Speed`/`SpeedAndSize`/PGO/incremental GC),
    and AArch64 IR verification in CI on both x86-64 and ARM64.
- **Safe-Rust `register-executor` Closure & `table32` Bounds (`crates/wtime-runtime`)**:
  - Added inline `table.grow` (`0xfc0f`) and `table.fill` (`0xfc11`) fast paths
    (`size_of::<RegOp>() == 12`, `#![forbid(unsafe_code)]`, **2.81×** faster
    than `Decoded`) and shared `u32::MAX` enforcement for 32-bit tables across
    both `Decoded` and `Register`.
- **Multi-OS CI & 17-Asset Release Matrix**:
  - Added `wtime-bindgen`, `wtime-component-host --features tls`, and
    `tools/checks/fuzz_aot.py` across Linux x86-64/ARM64, macOS Apple Silicon,
    and Windows x86-64 CI jobs; `.github/workflows/release.yml` ships
    TLS-enabled `wtime-run` plus `wtime-bindgen`, `wtime-aot`, and `wtime-cli`
    across all 4 targets (16 archives + `SHA256SUMS.txt`).

### Audit & Hardening
- Completed dual GPT-6.2 Daybreak `xhigh` (`gpt-6.2-sol` and `gpt-6.2-astra`)
  code reviews across the entire `v0.4.0..v0.5.0` diff and remediated all 51
  verified findings (21 in OS reactor / async runtime / HTTP & TLS, 18 in
  Component Model Async 0.3 / `wtime-bindgen`, and 12 in incremental Old-Gen GC
  / `table32` / AOT differential fuzzer) with dedicated regression tests.

## [0.4.0] - 2026-12-04

Full-stack native AOT `stack-switching`, live `WTPGO2` instrumentation, AArch64
host/compiler parity, zero-dependency Windows WASI + CET fiber + incremental
SATB GC runtime, WASI Preview 2 HTTP/Sockets + cooperative async reactor +
typed Component ABI, and full WasmGC/EH/Atomics safe-Rust `register-executor`
with multi-tier differential fuzzing. Core crates (`wtime-types`,
`wtime-decode`, `wtime-validate`, `wtime-runtime`) and `wtime-cli` remain
`#![forbid(unsafe_code)]` with zero external production dependencies.

### Ahead-of-Time Compiler (`tools/wtime-aot`) & `wtime-aot-host`
- **Native AOT `stack-switching` (`0xe0..=0xe6`) & `compact-import-section`**:
  - Full x86-64 and AArch64 `StoreCdylib` codegen (`CT01` metadata marker,
    `STORE_CONT_SUPPORT_BIT`, `StoreState` ABI extended to 248 bytes with
    `STORE_OFF_CONT_OP_FN = 240`, `Config::wasm_stack_switching`,
    `CanonComposite::Cont`, opaque `ContRef` with Store isolation).
  - Fiber-backed continuation runtime (`tools/wtime-aot/host/src/cont.rs`)
    supporting all 7 instructions (`cont.new`, `cont.bind`, `resume`,
    `resume_throw`, `resume_throw_ref`, `suspend`, `switch`), precise GC root
    relocation across active/suspended fibers and cross-module continuation-only
    frames (`uses_gc == false`), sync host-callback boundary enforcement,
    top-level reclamation of unreachable continuations, pooling limits,
    snapshot rejection while continuations are live, and cooperative unwind on
    `Store::drop`.
- **Live `WTPGO2` `--pgo-gen`, AArch64 Host Parity, & x64 Codegen Optimizations**:
  - Live `WTPGO2` `--pgo-gen` instrumentation on both x86-64 and AArch64
    capturing 3-slot polymorphic inline-cache targets and conditional branch
    edge frequencies (measured **3.25×** speedup on polymorphic `StoreCdylib`
    dispatch).
  - Resident in-RAM `A64AotSession` / `WtimeAotSession::compile_aarch64` and
    AArch64 `CrossModuleInline` parity wired into `EngineInner`.
  - x86-64 GC-LICM hoisting for invariant non-null/descriptor checks and
    register-allocator GP copy + XMM coalescing.
  - Signature-independent `Func::call_async` supporting arbitrary arities,
    multi-value results, and GC-rooted arguments across pre-poll GC.
- **Incremental Tri-Color SATB Major GC Marking (`Config::incremental_gc_marking`, `Store::gc_incremental_step`)**:
  - Opt-in hardware Old-page write-watch + lock-free pre-write Yuasa SATB
    deletion backup + cooperative STW Remark (`2.8 µs` median slice vs
    `181.0 µs` STW mark pause on 20k live Old-Gen structs — **65.82×** smaller
    mark pause), synchronized with `InterruptHandle` protection transitions and
    Minor GC Nursery evacuation.
- **Windows x86-64 CET OS Fibers & `SharedMemory` Snapshot Safety**:
  - Automatic Windows OS fiber execution (`ConvertThreadToFiberEx` /
    `CreateFiberEx` / `SwitchToFiber`) under Intel CET user-mode shadow stacks
    with refcounted thread-fiber leases, per-fiber `SetThreadStackGuarantee`,
    and CET-safe trap unwinding (`RtlUnwindEx` / `wtime_win_cet_catch`).
  - Address-ordered reader-reentrant / writer-preferring `SnapshotRwLock` for
    concurrent `SharedMemory` guest atomics vs snapshot capture/restore.

### Native Windows `wtime-wasi-host` & Unified `wtime-run` (`tools/wtime-wasi-host`, `tools/wtime-component-host`)
- **Zero-dependency native Windows x86-64 `wtime-wasi-host` (`src/os_fs_windows.rs`, `clock.rs`, `random.rs`, `preview1.rs`)**:
  - Handle-anchored NT filesystem sandbox (`NtCreateFile` with `RootDirectory`
    and `FILE_OPEN_REPARSE_POINT`, `SetFileInformationByHandle` disposition,
    `NtSetInformationFile` rename/hardlink, `FSCTL_SET_REPARSE_POINT` symlink),
    kernel handle-stack confinement honoring `FileCaseSensitiveInfo` and
    `FileIdInfo`, non-cancelling `..` resolution, atomic `OVERLAPPED` EOF
    append, `FilePipeLocalInformation` pipe writability polling, bounded
    streaming `fd_readdir`, `ProcessCpuTime`/`ThreadCpuTime` clocks, dynamic
    `SYNC`/`DSYNC` `fdflags`, and superscript DOS-device filtering.
- **Typed Component ABI (`TypedComponentFunc<P, R>`) & Direct Composed Flat Bypass**:
  - Zero-allocation `TypedComponentFunc<P, R>` (`16.2 ns/call` on scalar
    `add(s32, s32) -> s32`, **17.76×** faster than dynamic `ComponentVal`;
    `116.1 ns/call` on 68-byte string echo, **4.77×** faster) and direct
    core-to-core flat scalar adapter bypass (`1.27 ns/call`) with strict
    component exception boundaries and `may_leave` enforcement.
- **Full WASI Preview 2 (`0.2.0`) HTTP, Sockets, & Cooperative Single-Threaded Async Reactor**:
  - `wasi:sockets@0.2.0` (`instance-network`, `ip-name-lookup`, `tcp`,
    `tcp-create-socket`, `udp`, `udp-create-socket`, default-deny network
    policy with explicit loopback/CIDR/DNS/quota allowlists, buffered
    nonblocking TCP output, UDP reassociation & `check-send` permits).
  - `wasi:http@0.2.0` (`types`, `outgoing-handler`, `incoming-handler`,
    RFC 9110/9112 framing, `1xx` informational handling, request/response
    chunked trailers, independent connect/first-byte/between-bytes timeouts,
    strict `Host` validation, `serve_wasi_http`, and `wtime-run serve`).
  - `wasi:cli/terminal-*`, per-Store isolated `wasi:random/insecure*`, and
    zero-dependency cooperative `AsyncComponentRuntime` wired directly to
    `wtime-aot-host::Func::call_async` (zero synchronous fallback for any
    signature) with transactional `own<R>` async cancellation rollback.
- **Multi-OS CI & 13-Asset Release Matrix**:
  - Added Windows `wtime-wasi-host`, `wtime-component-host`, and `wtime-run`
    CI checks plus `wtime-run` release packaging across Linux x86-64, Linux
    ARM64, macOS Apple Silicon, and Windows x86-64 (12 archives +
    `SHA256SUMS.txt`).

### Safe-Rust `register-executor` & Multi-Tier Differential Fuzzing (`crates/wtime-runtime`, `tools/checks/fuzz_tiers.py`)
- **Complete inline WasmGC, Exception Handling, & Shared Atomics fast paths (`#![forbid(unsafe_code)]`, `size_of::<RegOp>() == 12`)**:
  - Inline WasmGC allocations, bulk array ops, casts, and `custom_descriptors`
    (`0xfb00..=0xfb26`), inline `try_table` / `throw` / `throw_ref` with fast
    exception unwinding, and all 67 shared/`memory64` atomics (`0xfe00..=0xfe4e`)
    with full parity to `Decoded` (`7.94×` hot compute inside `try_table`,
    `2.66×` shared atomics, `2.06×` descriptor alloc+cast).
- **Deterministic Multi-Tier Differential Fuzzer**:
  - Added `crates/wtime-runtime/tests/multi_tier_fuzz.rs`,
    `tools/checks/fuzz_tiers.py`, and `tools/checks/tests/test_fuzz_tiers.py`
    fuzzing `Decoded`, `Register`, and `Compact` tiers across 6 feature
    families in CI.

### Audit & Hardening
- Completed dual `gpt-6-sol` + `gpt-6.2-astra` (Daybreak `xhigh`) code reviews
  across the entire `v0.3.0..v0.4.0` diff and remediated all 51 verified
  findings (4 in `wtime-aot`, 4 in `wtime-runtime`, 12 in `wtime-aot-host`,
  9 in `wtime-wasi-host`, and 22 in `wtime-component-host`) with dedicated
  regression suites.

## [0.3.0] - 2026-12-03

Native cross-platform AOT expansion, Component Model + WASI Preview 2 native
execution, AOT `custom_descriptors` + polymorphic PGO + cross-module leaf
inlining, and safe-Rust `register-executor` WasmGC/multi-memory/SIMD fast
paths. Core crates (`wtime-types`, `wtime-decode`, `wtime-validate`,
`wtime-runtime`) and `wtime-cli` remain `#![forbid(unsafe_code)]` with zero
external production dependencies.

### Native Windows x86-64 `wtime-aot-host`, CI, & Release Packaging
- **Zero-dependency Win32 AOT runtime (`tools/wtime-aot/host/src/os_windows.rs`, `signal.rs`, `fiber.rs`, `abi.rs`)**:
  - Enabled native Windows x86-64 execution of self-contained `StoreCdylib`
    SysV x86-64 ELFs directly in `VirtualAlloc` / `VirtualProtect` memory
    without `LoadLibrary`, bridging the guest boundary with `extern "sysv64"`
    across all 11 host callbacks and trampolines and moving `libc` to
    `[target.'cfg(unix)'.dependencies]`.
  - Added Win64 `global_asm!` `wtime_win_try_call` / `wtime_win_longjmp`
    (preserving callee-saved GPRs, `XMM6..XMM15`, MXCSR, x87 FCW, shadow
    space, and stack alignment), Vectored Exception Handler (VEH) trap and
    `_resetstkoflw` stack-overflow recovery gated strictly to registered guest
    code PCs and initialized jump buffers (`recovery_ready`), Win64 guest
    fibers with TEB stack-limit switching, fail-closed CET user-mode shadow
    stack detection (`ProcessUserShadowStackPolicy`), and infallible in-place
    zeroing in `reset_private_pages`.
  - Added the `wtime-aot-windows` CI job on `windows-latest`
    (`.github/workflows/ci.yml`) and Windows `wtime-aot-*-x86_64-pc-windows-msvc.zip`
    release packaging (`.github/workflows/release.yml`, 9 checksum-verified
    assets across Linux x86-64, Linux ARM64, macOS Apple Silicon, and Windows
    x86-64).

### Native AOT Component Model, WASI Preview 2 (`0.2.0`), & `wtime-run` CLI (`tools/wtime-component-host`)
- **Native AOT Component Model runtime (`#![forbid(unsafe_code)]`, `#![warn(missing_docs)]`, zero external deps)**:
  - Precompiles embedded core modules natively with `wtime-aot-host::Module::new`
    while reusing `wtime-component`'s binary decoder, validator, WIT parser,
    and `ResourceTable` (inheriting AOT x64/AArch64 execution, Spectre v1
    opt-in, fuel, epoch preemption, pooling, and caching).
  - Full Canonical ABI lifting and lowering with instantiation-time core
    lift/`cabi_realloc`/`post-return`/destructor signature validation,
    per-instance resource ownership & cross-component borrow lowering,
    transactional `own<R>` transfer rollback on pre-call or return-area
    failures, capacity-neutral `transfer_own` at `max_resource_handles`,
    strict `eq` type-export checks, intersected component/linker limits, and
    alignment-2 compact Latin-1 handling under `latin1+utf16`.
- **Direct WASI Preview 2 (`0.2.0`) host & unified `wtime-run` CLI**:
  - Wires all 13 core WASI `0.2.0` interfaces (including `descriptor.link-at`,
    `descriptor.set-times-at`, `descriptor.advise`, and `requested-write-sync`
    /`O_RSYNC` translation) directly onto `wtime-wasi-host::WasiHostCtx` with
    refcounted shared FDs across derived streams/pollables, nonblocking
    zero-timeout `poll` readiness checks, strict `check-write` permit
    enforcement (zero silent truncation on `write-zeroes`), and bounded
    streaming `fdopendir`/`readdir` directory pagination (`OsDirCursor`).
  - Added the unified `wtime-run` CLI auto-detecting Core Wasm (WASI P1) vs
    Component Wasm (WASI P2) with `--dir`, `--ro-dir`, `--env`, `--spectre`,
    `--fuel`, monotonic `--epoch-ms`, and non-UTF-8 Unix path support.
  - Added `tools/wtime-component-host` fmt/clippy/rustdoc/test checks to Linux
    x86-64, Linux ARM64, and macOS ARM64 CI.

### Ahead-of-time compiler (`tools/wtime-aot`) & `wtime-aot-host`
- **AOT `custom_descriptors` across x86-64 & AArch64 (`Cdylib` & `StoreCdylib`)**:
  - Enabled `custom_descriptors` (`0xfb20` `struct.new_desc`, `0xfb21`
    `struct.new_default_desc`, `0xfb22` `ref.get_desc`, `0xfb23`/`0xfb24`
    `ref.cast_desc_eq[ null]`, `0xfb25`/`0xfb26` `br_on_cast_desc_eq[_fail]`,
    exact heap casts, and descriptor const expressions) with first-class
    `descriptor`/`describes` metadata in `WTST0001` (100% bit-identical for
    non-descriptor modules), exact `RefType` enforcement across host
    `Global::set`, `Table::set`, imports, `StructRef`, Cheney/Mark-Sweep GC
    tracing of the implicit `+8` descriptor slot, and `StoreSnapshot`
    capture/verification (`Config::wasm_custom_descriptors`, `x64-inc` v47,
    `a64-inc` v30).
- **Polymorphic 2–3 target inline caches, `WTPGO2` edge profiles, & opt-in cross-module leaf inlining**:
  - Extended `pgo.rs` with backward-compatible `WTPGO2` ranked 2–3 target
    polymorphic ICs and basic-block/branch edge counts wired into x64 &
    AArch64 devirtualization, inliner budgets, Stage 2 cold-loop suppression,
    regalloc hot/cold block placement, and `Config::pgo_profile`.
  - Added opt-in `CrossModuleInline` (`Config::cross_module_inlines`) with
    strict signature validation, pure scalar/SIMD/control IR allowlist
    (`<= 48` ops), regular/tail-call inlining, incremental cache salt binding,
    and serialized compatibility hash binding.

### Core safe-Rust `register-executor` & Fresh Benchmarks (`crates/wtime-runtime`, `docs/benchmarks.md`)
- **Expanded safe-Rust `register-executor` fast tier (`#![forbid(unsafe_code)]`)**:
  - Added safe `Arena::split_index_mut` for multi-memory (`mem >= 1`) dense
    fast paths (**2.05×** vs `Decoded`), inline WasmGC `i31`/`struct`/`array`
    fast ops (**4.94×–6.96×** vs `Decoded`), and unboxed SIMD
    splat/extend/zero/lane loads & stores (**9.17×** vs `Decoded`) while
    keeping `size_of::<RegOp>() <= 12` and preserving exact fuel, GC rooting,
    cancellation, and trap backtraces.
- **Fresh `v0.2.0` / `register-executor` benchmarks (`docs/benchmarks.md` Section 3d)**:
  - Recorded freshly executed measurements on Ryzen 7 7800X3D (`rustc 1.99.0`):
    `WtimeAotSession` 1-fn warm rebuild **6.97×–8.83×**, `TypedFunc::call`
    **15.30 ns/call**, hardware MPK/PKU **+27.45 ns** (`+4.56%` on 16 KiB
    `mem_sum`), in-place Mark-Sweep Old-Gen **2,836.1 MiB/s** at `~1.00×` cap,
    and `wtime-wasi-host` AOT **28.18×–43.23×** faster than interpreter.

### Security & Verification
- Remediated all 21 findings from dual read-only GPT-6 Daybreak `xhigh`
  reviews (`gpt-6.2-astra` and `gpt-6-sol`) with dedicated regression tests
  across Windows VEH/CET/page-reset, host `ExactDefined` refs, serialized
  cross-module-inline hashes, nested component borrow lowering, `own<R>`
  transfer rollback, capacity-neutral `transfer_own`, refcounted WASI P2
  derived streams, nonblocking stream readiness, write-permit enforcement,
  incremental `readdir`, monotonic `--epoch-ms`, and non-UTF-8 Unix paths.
- Verified with `python3 -B tools/checks/release_audit.py` (strict and
  `--portable`), `python3 -B tools/checks/opcode_coverage.py --require-complete`,
  `python3 -B tools/checks/dependency_budget.py`,
  `RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps --workspace --all-features`,
  and full multi-OS CI across Linux x86-64/ARM64, macOS Apple Silicon, and
  Windows x86-64.

## [0.2.0] - 2026-12-03

Milestone ecosystem, async-fiber, GC, compiler, and hardware-isolation release:
native WASI Preview 1 host with OS handle-relative `openat2`/`RESOLVE_BENEATH`
confinement (`tools/wtime-wasi-host` + `wtime-wasi-run` CLI), WebAssembly
Component Model + WASI Preview 2 (`tools/wtime-component`, `#![forbid(unsafe_code)]`,
zero external dependencies), managed guest fibers + cooperative `call_async` +
Store-wide native backedge fuel metering, in-place Mark-Sweep Old-gen GC +
direct-to-Old large objects, opt-in x86-64 Linux hardware MPK/PKU isolation,
opt-in `.eh_frame`/DWARF + Linux `jitdump`, AOT `custom_page_sizes`,
multi-block WasmGC PEA/sinking + general integer SLP + list scheduling,
in-RAM `WtimeAotSession` incremental compilation (**6.06×** 1-fn rebuild),
core `TypedFunc` / `TypedStore<T>` ergonomics, and Windows `wtime-cli` release
packaging. Core crates (`wtime-types`, `wtime-decode`, `wtime-validate`,
`wtime-runtime`) and `wtime-cli` remain `#![forbid(unsafe_code)]` with zero
external production dependencies.

### WebAssembly Component Model & WASI (`tools/wtime-component`, `tools/wtime-wasi-host`)
- **Standalone Component Model & WASI Preview 2 (`tools/wtime-component`)**:
  - `#![forbid(unsafe_code)]`, `#![warn(missing_docs)]`, zero external
    production dependencies: full Component Model binary decoder & validator
    (sections `0..=11`, anti-DoS `ComponentLimits`, `memory64` canonical memory
    rejection), spec-accurate Canonical ABI lifting/lowering (primitives,
    UTF-8/UTF-16/Latin-1 strings, lists, records, variants, results, flags,
    `cabi_realloc` + `post-return`, checked non-wrapping pointer arithmetic),
    `ResourceTable` (`own`/`borrow`, `num_lends`, lock-free deferred host/guest
    destructors), zero-dep WIT parser, and all 13 core WASI `0.2.0`
    interfaces (`wasi:io`, `wasi:clocks`, `wasi:random`, `wasi:cli`,
    `wasi:filesystem`) with RAII fd guards and 4 KiB cookie-paginated directory
    streaming.
- **Native AOT WASI Preview 1 Host & OS Handle Sandbox (`tools/wtime-wasi-host`)**:
  - Wired all 46 `wasi_snapshot_preview1` imports into `wtime-aot-host`'s
    `Linker<T>` plus runnable `wtime-wasi-run` CLI (`--dir`, `--ro-dir`,
    `--env`, `--spectre`, `--fuel`, `--epoch-ms`).
  - OS handle-relative filesystem confinement using Linux `SYS_openat2`
    (`RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS`, with `EAGAIN` retry) and
    macOS/`ENOSYS` dirfd-relative `openat(..., O_NOFOLLOW)` traversal,
    `utimensat(..., AT_SYMLINK_NOFOLLOW)`, real Unix `poll(2)`/`FIONREAD`, and
    strict trailing-`/.` named-directory resolution.

### Embedded native host (`tools/wtime-aot/host`)
- **Managed guest fibers & cooperative async (`fiber.rs`)**:
  - Pooled `PROT_NONE`-guarded `FiberStack` (`total_stacks`, `async_stack_size`,
    `async_stack_keep_resident` scrubbing) with x86-64 SysV & AArch64 AAPCS64
    `global_asm!` context switching, clamped small-fiber stack floors,
    `TypedFunc::call_async` (`!Send`, sync-callback suspension guard,
    pre-first-poll reference argument rooting, nesting-aware TLS
    `ActiveWasmFrame` detach/restore), `Linker::func_wrap_async`, and
    Store-wide cooperative `Store::fuel_async_yield_interval`.
- **In-place Mark-Sweep Old-gen GC + Direct-to-Old Large Objects (`gc/`)**:
  - Upgraded Major GC to bit-per-8B in-place Mark-Sweep with 32-bin segregated
    free-lists, adjacent coalescing, tail shrinking + `MADV_DONTNEED`
    reclamation on freed tail & `>= 64 KiB` interior holes, direct-to-Old
    allocation for `>= 32 KiB` objects, and wire-compatible
    `compact_for_snapshot`.
- **Hardware MPK/PKU, Store-wide fuel, fast calls, & observability (audited with GPT-6 Daybreak `xhigh`)**:
  - Added opt-in x86-64 Linux Intel/AMD MPK/PKU linear-memory isolation
    (`mpk.rs`, strict exclusive per-Store leases failing closed on exhaustion
    under `Enabled::Yes`, sound `wrpkru` memory/flags barriers, per-poll/drop
    host PKRU preservation, pkey-0 reset on warm pool reuse).
  - Wired Store-wide native backedge fuel (`StoreState::fuel`, shared 1:1
    across cross-instance calls), end-to-end `Config::wasm_custom_page_sizes`,
    `Config::debug_info` (`.eh_frame`/`.debug_line`), hardened Linux `jitdump`
    (`Config::profiler_jitdump`), resident `WtimeAotSession` in `Engine`, and
    fast steady-state `TypedFunc::call` (**26.0 ns/call**).

### Ahead-of-time compiler (`tools/wtime-aot`)
- **Observability, proposal parity, & native fuel (`x64` & `aarch64`)**:
  - Added pure-Rust opt-in `.eh_frame` unwind tables + DWARF v4 `.debug_line`
    (`x64/dwarf.rs`, `--debug-info`, `readelf`-verified, zero overhead when
    off), full `custom_page_sizes` (`pagesize 1` & `65536`) across `Cdylib`,
    `StoreCdylib`, and standalone targets, and opt-in Store-wide native
    backedge fuel + resumable `HELPER_STORE_FUEL_YIELD` (`x64-inc` v46,
    `a64-inc` v29).
- **Mid-end optimization push & resident session**:
  - Added multi-block WasmGC PEA/SRA + allocation sinking (`stage2.rs`),
    general integer SLP (`i32x4`/`i64x2` in `slp.rs` with strict alias and
    partial-write-before-trap preservation), latency-hiding single-block list
    scheduling (`loop_scalar.rs`), and thread-safe in-RAM `WtimeAotSession`
    (**`17.95 ms → 2.96 ms`**, `6.06×` 1-fn rebuild with 100% byte-identical
    ELF parity).

### Core runtime, docs, & release engineering (`crates/*`, `docs/`, `.github/`)
- Added zero-unsafe `TypedFunc<P, R>`, `TypedStore<T>`, and `TypedCaller<'a, T>`
  in `wtime-runtime` ([docs/embedding.md](docs/embedding.md)), marked
  `TrapCode`, `ErrorContext`, and `ExecutionPolicy` `#[non_exhaustive]`,
  removed an `Arc` clone per Wasm atomic in `Store::atomic` (**1.95×** 8-thread
  atomic throughput to `60.44 M ops/s`), and added freshly executed `v0.1.22`
  measurements to `docs/benchmarks.md` Section 3c.
- Added `wtime-wasi-host` and `wtime-component` lanes to `.github/workflows/ci.yml`
  and Windows `x86_64-pc-windows-msvc` `wtime-cli` zip archives to
  `.github/workflows/release.yml`.

## [0.1.22] - 2026-12-03

Major binary-size, compile-time, runtime-performance, WASI, and host-isolation
release: **−46.0%** stripped `wtime-cli` size (`2.41 → 1.30 MB`), **−74.6% to
−80.8%** AArch64 compiled `.so` size via compact ELF64 segments, **−25% to
−26%** faster x64 incremental `--cache` rebuilds with `x64-inc` WasmGC support
and flat CSR cache pools, **−9.1%** stripped `wtime-aot` size, live-range
splitting + alias-aware LICM + static `call_indirect` devirtualization,
lock-free `SharedMemory` and host-call-preserving `register-executor`,
`wtime-aot-host` next-gen GC / fast snapshots / `SA_ONSTACK` / cross-Store
pooling / epoch interruption / opt-in `StoreCdylib` Spectre v1 / Wasm
backtraces + `perf` maps, the new standalone `#![forbid(unsafe_code)]`
`tools/wtime-wasi` Preview 1 host crate, and Windows CI + `crates.io` publish
workflow. Core crates (`wtime-types`, `wtime-decode`, `wtime-validate`,
`wtime-runtime`) and `wtime-cli` remain `#![forbid(unsafe_code)]` with zero
external production dependencies.

### Core runtime & CLI (`crates/*`)
- **−46.0% stripped `wtime-cli` size (`2,409,536 → 1,300,824 B`)**:
  - Eliminated the `1.00 MiB` static `lowered::SLOW` `.rodata` array in
    `wtime-runtime`, added `[profile.release]` (`lto = "thin"`,
    `codegen-units = 1`), fixed `module_stale` clearing in the default outer
    dispatch loop, and skipped dead eager `FunctionPlans`/`PreparedModule`
    preparation when inactive.
- **Lock-free `#![forbid(unsafe_code)]` `SharedMemory`**:
  - Replaced the process-wide `SC` mutex and per-memory `Mutex<State>` with a
    two-level `OnceLock<Box<[AtomicU64]>>` page table and `SeqCst` length
    publication (`AtomicU64::try_update` for subword/cross-lane atomics,
    lost-wakeup-free `atomic.wait`/`notify`).
- **`register-executor` fast-tier maturity & Wasm stack backtraces**:
  - Kept fast-tier callers in `register-executor` across `HostCall` and
    `HostTailCall` (including host re-entry, GC roots, exceptions, and exact
    fuel), enabled dense `memory64` (`IndexType::I64`) backing with overflow-safe
    `u64` bounds checks, and added fast lowering for `br_on_null`,
    `br_on_non_null`, `call_ref`, and `return_call_ref`.
  - Added `BacktraceFrame`, `Error::backtrace()`, and lazy `"name"` custom
    section parsing (with export fallback) across all interpreter tiers.

### Ahead-of-time compiler (`tools/wtime-aot`)
- **AArch64 compact ELF64, regalloc, GC, SIMD, and parallel-link parity**:
  - Switched AArch64 ELF64 to `FILE_ALIGN = 0x1000` with `p_vaddr ≡ p_offset
    (mod 0x10000)` (`p_align = 0x10000`, strictly 64 KiB page-disjoint virtual
    ranges), cutting 256-fn `Cdylib` `--opt-size` `.so` from `131,736 B` to
    `25,240 B` (**−80.8%**) and `StoreCdylib` `--opt-size` to `29,336 B`
    (**−77.7%**), plus `--opt-size` 4 B alignment and trap-stub fallthrough
    (**−14.3% to −15.0%** `.text`).
  - Enabled lifetime-hole GP/FP scan, caller-saved GC roots across inline
    bump-allocs, `X25..X27` reclamation, `known_young` write-barrier elision,
    out-of-line GC collect/card-mark slow paths, NEON 16 B/iter
    `MemByteBlur3Div` + unrolled `F64AxpyLoop` / 64 B/iter `MemByteSum`, and
    parallel `own_effs` / `.text` merge / reloc patching (`a64-inc` v26).
- **x64 `x64-inc` WasmGC, CSR cache pools, compile-time, & binary shrink**:
  - Enabled `x64-inc` incremental caching for `StoreCdylib` + WasmGC (`x64-inc`
    v43) with 100% byte-identical ELF parity across `{Speed, Size} ×
    {Inline, Shared}`.
  - Flattened `.bin`/`.vidx` caches into CSR pools, eliminated double `.wasm`
    SHA-256 hashing, direct-emitted `.text` straight into the ELF buffer,
    fixed accidental release `verify = true` in CLI & `build_aarch64`, raised
    x64 `compile_threads` to 16, enabled join coalescing across all targets +
    `share_trap_branches` under `--opt-size`, cutting 1-edit incremental
    `--cache` wall time by **−25.1% to −26.4%**.
  - Shrank stripped `wtime-aot` release binary by **−681.8 KiB (−9.1%)** via
    `lto = "fat"`, CLI `panic = "abort"`, and monomorphic POD sort helpers
    (**−95.4%** `x64` `core::slice::sort` bloat).
- **Mid-end & loop optimizations (`x64` + `aarch64`)**:
  - Extended `split_live_ranges_for_regalloc` around inline GC bump-allocs and
    cold calls in loops, hoisted x64 `StoreCdylib` loop interrupt pointers into
    free callee-saved GPs across call/safepoint-bearing functions, added
    memory-alias-aware LICM for provably read-only loads, and added static
    single-target `call_indirect` devirtualization + inlining on immutable
    private tables.

### Embedded native host (`tools/wtime-aot/host`)
- **Compact ELF, snapshots, calls, & next-gen GC**:
  - Relaxed `decode_store_elf_layout` and `load_so_mmap_file`/`populate_segments`
    to standard ELF64 `p_vaddr ≡ p_offset (mod page_size)` across 4 KiB /
    16 KiB / 64 KiB pages, verified against live AArch64 `StoreCdylib` ELFs.
  - Added trusted in-memory `StoreSnapshot` fast restore (preserving full
    `SnapshotValidator` for all wire snapshots), `NT_GNU_BUILD_ID`
    `host_cache_salt()`, runtime AVX-512 detection, inline GC struct pointer
    bitmasks, 64-card OR-reduction + `u64` clear, dirty-table tracking, and
    EMA nursery survival headroom.
- **Hardening, pooling, preemption, & observability (audited with GPT-6 Daybreak `xhigh`)**:
  - Added `SA_ONSTACK` + per-thread 64 KiB RAII `sigaltstack`, 1-frame
    fault-PC-only `Trap::StackOverflow` recovery (preventing guard-page
    double-faults), and Store-pinned `ActiveWasmFrame` code-range backtraces
    (eliminating concurrent-unmap races during signal capture).
  - Implemented cross-Store `EnginePool` scrubbed linear-memory slot reuse
    (`total_memories`, `total_tables`, `total_core_instances`, `total_gc_heaps`,
    `max_unused_warm_slots`), opt-in `Config::spectre_mitigations(bool)` on x64
    and AArch64 `StoreCdylib` (with barriers on all 8 bulk memory/table helpers
    and cross-mode deserialization rejection), real `Engine::increment_epoch()`
    / `Store::set_epoch_deadline()` preemption with zero extra loop
    instructions, `Config::opt_level`, `Error::wasm_backtrace()`, hardened
    `/tmp/perf-<pid>.map` (`Config::profiler_perf_map`, `O_NOFOLLOW |
    O_NONBLOCK`, `0o600`, ownership/regular-file checks, symbol sanitization),
    and unconditional unwind-safe root scopes on all `Caller`/dynamic callbacks.

### WASI Preview 1 & CI / release engineering (`tools/wtime-wasi`, `.github/workflows`)
- Added standalone `tools/wtime-wasi` (`#![forbid(unsafe_code)]`,
  `#![warn(missing_docs)]`, zero external production dependencies) implementing
  all 46 `wasi_snapshot_preview1` imports with capability-sandboxed path &
  symlink confinement (`O_NOFOLLOW`, deferred post-verification `set_len(0)`,
  `(dev, ino)` identity checks, `path_filestat_set_times` nofollow rejection),
  OS-atomic `O_APPEND` `fd_write` + positional `fd_pwrite`, deterministic
  clock/RNG options, `MemoryPipe` stdio, and honest `PollStatus::Unsupported`
  for inherited stdin.
- Added `wtime-wasi` and `core-windows` (`windows-latest`) lanes to
  `.github/workflows/ci.yml` plus manual `dry_run`-default
  `.github/workflows/publish-crates.yml` for dependency-ordered `crates.io`
  publishing.

## [0.1.21] - 2026-12-02

Comprehensive safe-tenant security hardening across `wtime-aot` and
`wtime-aot-host`, AArch64 `StoreCdylib` compile-time, size, incremental-cache,
and WasmGC hot-loop parity, `wtime-aot` cdylib ABI 8 renaming to `wtime`-native
flags/symbols/types, `--backend rust` `WtimeMemory` hot-path lock elision,
standalone `register-executor`/`compact-executor` CI coverage, and macOS Apple
Silicon (`aarch64-apple-darwin`) Hardened Runtime CI & release tarballs. Core
crates (`wtime-types`, `wtime-decode`, `wtime-validate`, `wtime-runtime`) and
`wtime-cli` remain `#![forbid(unsafe_code)]` with zero external production
dependencies.

### Security hardening (`tools/wtime-aot` & `tools/wtime-aot/host`)
- **Safe-tenant AOT compiler hardening**:
  - Fail C backend compilation with `#error` when `WT_SPECTRE_MITIGATIONS` is
    requested on architectures without hardware speculation barriers instead of
    falling back to an empty barrier.
  - Track the guest-stack low-water mark (`OFF_GUEST_STACK_LOW_WATER = 248`)
    under `--spectre-mitigations` on x64 and AArch64 and scrub touched guest
    stack memory (clamped safely above the guard page) plus mapped x64 GC
    semispaces and element buffers before `munmap`.
  - Bind `spectre_mitigations` and `optimize_for_size` into `.vidx` shell
    hashes so incremental validation indexes stay isolated across security and
    size modes.
- **Embedded native host (`wtime-aot-host`) GC, value, snapshot, and admission
  hardening**:
  - Enforce aggregate `old_used + nursery` GC heap budgets and reserve full
    evacuation footprints up front so minor/major GC cannot fail mid-copy.
  - Validate host `Val` kind, nullability, canonical subtype, and Store/Engine
    ownership across `Table`, `Global`, GC struct/array writes, `Func::call`,
    and directional `Func::typed`, and use unaligned `v128` reads/writes over
    8-byte-aligned GC storage and globals.
  - Validate snapshot `Immediate` root words, 8-byte relocation alignment,
    object headers, and canonical reference graphs; expire pre-restore host
    roots/weak handles on warm restore, clear destination table tails, guard
    zero-length raw slices, and reject `SharedMemory` in safe snapshots.
  - Enforce `StoreLimits.{instances,tables,table_elements}`, make
    `Module::from_so_bytes` `unsafe`, enforce `Engine` feature flags and
    `PoolingAllocationConfig` limits (failing closed on explicit MPK /
    unsupported cross-Store pools), reject W^X or malformed ELF images without
    `dlopen` fallthrough, publish signal code ranges via capacity-checked
    per-slot seqlocks with `SIG_IGN`/`SIG_DFL` chaining, and document the
    `StoreCdylib` boundary in `docs/architecture/security-model.md`.

### Ahead-of-time compiler (`tools/wtime-aot`)
- **Breaking rename to `wtime`-native cdylib ABI 8 names**:
  - Renamed CLI flag `--blot-cdylib` to `--cdylib`, C ABI exports
    `blot_aot_*` to `wtime_aot_*`, Wasm ABI namespace `blot:*` to `wtime:*`,
    target enum `BlotCdylib` to `Cdylib`, and Rust types `BlotHandle` /
    `BlotMemory` to `WtimeHandle` / `WtimeMemory`.
- **AArch64 `StoreCdylib` compile-time, size, incremental cache, and GC/loop
  parity**:
  - Wired `optimize_for_size` into all four AArch64 Stage 2 optimization sites
    (−47.1% `.text` on the 256-fn loop benchmark), gated IR verification behind
    `A64CompileOptions::verify`, reused worker-local `A64RegAllocScratch`
    buffers with small-function work-queue batching, and enabled `a64-inc` v24
    per-function caching + `.vidx` + compact `.delta` sidecars for
    `StoreCdylib` and WasmGC (`wtime-aot-host` wired + `tests/a64_inc_cache.rs`).
  - Folded consecutive fixed GC allocations (`<= 1024 B`) into single
    bump-pointer checks/safepoints/commits (4→1 and 8→1, −464 B `.text` on the
    11-alloc nested GC fixture) and hoisted the Store interrupt pointer into a
    free callee-saved register (`X19..X23`) with a shared cold trap stub
    (loop polls 16 B → 8 B).
- **`--backend rust` `WtimeMemory` lock elision**:
  - Inlined `WtimeMemory` bounds checks, emitted compile-time
    `WTIME_MAY_HAVE_WORKERS`, and moved worker-lock acquisition to
    `#[cold] #[inline(never)]` slow paths, recovering 3.7×–14.0× on
    single-threaded kernels (`matmul_f64` 4,058 → 289 µs, `image_filter`
    123 → 13.1 µs).
- **Modularization & test stability**:
  - Modularized `x64/runtime`, `aarch64/standalone_rt`, and `x64/opt/{gvn,loop_versioning,loop_vector}`
    with byte-identical ELF parity, recorded post-`v0.1.20` `--opt-size` /
    `.delta` / AArch64 measurements in `docs/benchmarks.md`, and eliminated
    `BrokenPipe` and `ETXTBSY` races under parallel native `wtime-aot` tests.

### CI & release engineering
- Added standalone `--features register-executor` and `--features compact-executor`
  CI test lanes so the fast register tier is always tested independently of
  `--all-features`.
- Added live `macos-15` Hardened Runtime (`codesign --options runtime` with
  `com.apple.security.cs.allow-jit`) testing for `jit_arena` and `store_suite`,
  macOS ARM64 release binary validation in CI, and `aarch64-apple-darwin`
  tarballs (with post-`strip` ad-hoc re-signing and portable SHA-256 checksums)
  to `.github/workflows/release.yml`.

## [0.1.20] - 2026-12-02

Full four-backend Blot ABI 8 host-view parity (`c`, `rust`, `x64`, `aarch64`),
AArch64 `StoreCdylib` feature parity (callee-saved `[X19..X23]` GC root
tracking, checked `NativeOutlinePlan` outlining, startup splitting, spill-slot
coloring, and `StoreContextRestore`), macOS / Apple Silicon `wtime-aot-host`
support with a shared `MAP_JIT` hardened-runtime arena, real `OptLevel::SpeedAndSize`
(`--opt-size`) code-size optimization, x64 Stage 2 CFG/dominator caching, and
major codebase modularization across `wtime-aot`, `wtime-aot-host`, and
`wtime-runtime`. Core crates (`wtime-types`, `wtime-decode`, `wtime-validate`,
`wtime-runtime`) and `wtime-cli` remain `#![forbid(unsafe_code)]` with zero
external production dependencies.

### Ahead-of-time compiler (`tools/wtime-aot`)
- **Blot ABI 8 host-memory views (`c`, `rust`, `x64`, `aarch64`)**:
  - Added checked exclusive `squid:host_rw` / `squid:host_rw_*` views across
    C, x64, AArch64, and Rust backends (alongside `squid:host_ro` parity in
    the Rust backend), with `blot_aot_bind_rw_memory` / `blot_aot_unbind_rw_memory`,
    bidirectional overlap checks, pure-worker dispatch blocking while RW views
    are bound, checked scalar/SIMD loads & stores, `memory.fill`, and all six
    legal `memory.copy` directions.
  - Optimized `host_ro` extra-memory loads and short-circuit mismatch blocks on
    x64 and AArch64, and added affine host-read loop versioning and packed
    integer SIMD ops in C.
- **AArch64 `StoreCdylib` parity**:
  - Enabled `[X19..X23]` callee-saved GC root allocation and safepoint root
    encoding (`caller_ret_rsp - 16 - 8*pos`), matching `wtime-aot-host`'s stack
    walker.
  - Implemented checked `NativeOutlinePlan` instruction outlining (with exact
    digest, `LR`-safety, and group-identity verification), `NativeStartupPlan`
    hot/cold splitting, `StoreContextRestore`, spill-slot coloring, linear
    `active_len` FP interval scoring, and cold/non-loop GC bump allocator
    outlining.
- **x64 code-size & compile-time optimizations**:
  - Added real `optimize_for_size` (`--opt-size` / `OptLevel::SpeedAndSize`)
    for x64 and AArch64 (−37.7% to −39.4% `.text` and ~45% faster cold compile
    on multi-function GC fixtures).
  - Added spill-slot coloring, cold/non-loop Store GC bump outlining,
    `cmp [spill], imm` folding, linear `active_len` FP/XMM scoring, `Op::Trap`
    deduplication, and a shared Stage 2 CFG/dominator/loop cache cutting
    redundant Stage 2 CFG rebuilds and whole-graph loop discoveries with
    byte-identical ELF parity across all 166 tracked Wasm fixtures.
- **Modularization**:
  - Split `cgen.rs`, `codegen.rs`, `x64/opt.rs`, `x64/lower.rs`, `x64/ir.rs`,
    `x64/asm.rs`, `x64/mod.rs`, `x64/tests_unit.rs`, `x64/tests_oracle.rs`,
    `aarch64/lower.rs`, and `aarch64/tests_aarch64.rs` into cohesive submodules.

### Embedded native host (`tools/wtime-aot/host`)
- Added native macOS (`aarch64-apple-darwin` & `x86_64-apple-darwin`) support
  using the self-contained ELF `PT_LOAD` loader, a single process-wide shared
  `MAP_JIT` slab/free-list arena for Apple Silicon hardened runtime, Darwin
  signal/ucontext trap handling, OS-bound serialization versioning, and
  macOS-safe page reclamation, with a dedicated `macos-15` CI lane.
- Enabled AArch64 `[X19..X23]` callee-saved GC root stack walking, wired
  `OptLevel::SpeedAndSize` and AArch64 `StoreContextRestore` + `NativeOutlinePlan`,
  and modularized `host/src/gc.rs` into `host/src/gc/`.

### Core runtime (`crates/wtime-runtime`)
- Modularized the experimental `register-executor` fast-tier implementation
  (`execution/register/fast.rs` → `execution/register/fast/`).

## [0.1.19] - 2026-12-01

Edge-function (`StoreCdylib` / WasmGC) compiler and `wtime-aot-host` runtime
performance release: small `br_table` helper inlining, nested non-escaping
`ArrayNewFixed` + `StructNew` scalar replacement, single-store folded GC
bump-pointer allocation batches with live-anchor `lea` addressing, shared cold
GC allocation stubs, hoisted/elided loop cancellation polls with preserved
16-byte loop alignment, Old-only Minor GC root skipping, and lower-overhead
warm `StoreSnapshot` restoration. Core crates (`wtime-types`, `wtime-decode`,
`wtime-validate`, `wtime-runtime`) and `wtime-cli` remain
`#![forbid(unsafe_code)]` with zero external production dependencies, and
`tools/wtime-aot` remains `#![forbid(unsafe_code)]` with zero external
production dependencies.

### Ahead-of-time compiler (`tools/wtime-aot`)
- **Edge-worker WasmGC IR & inlining (`x64`)**:
  - Allowed small `br_table` helpers (`<= 2` switch tables, `<= 16` total
    targets) to inline into callers while keeping the 64-target `br_table`
    DoS cap intact (`1.90x` on switch-dispatch loops).
  - Added non-escaping `ArrayNewFixed` scalar replacement (`len <= 8`,
    constant in-bounds indices) paired with `StructNew` SRA and trivial copy
    propagation in a 2-round fixed point run both before and after GVN so
    nested temporary `ArrayNewFixed` + `StructNew` pairs collapse cleanly to
    SSA values (`5.38x` on nested array/struct churn).
- **Bump-pointer allocation folding, cold stub dedup, and loop codegen (`x64`)**:
  - Coalesced consecutive pure-separated fixed GC allocations (`<= 1024 B`)
    into a single limit check, single cold stub, and single `gc_alloc_ptr`
    commit, deriving subsequent batch object pointers via `lea [anchor + delta]`
    from live in-register batch objects (or zero-store `gc_alloc_ptr - tail`
    fallback), yielding `1.30x` on 3-object allocation bursts.
  - Deduplicated per-function `StoreCdylib` `ColdGcAllocStub`s sharing identical
    live root sets into one local shared helper with zero callee-saved GC spill
    overhead (`-8.9%` `.text` on 20-site allocation functions).
  - Hoisted `[R15 + OFF_STORE_INTERRUPT_WORD]` into an unused caller-saved
    register across call/helper/safepoint-free `StoreCdylib` loops (`1.30x` on
    GC array scans), elided cancellation polling on provably terminating
    bounded (`<= 256` total iterations) leaf loops including unrolled
    constant-increment chains, and skipped dead prologue interrupt loads when
    all loops are elided.
  - Reserved `align16` padding headroom during `Asm::finish_labels` branch
    relaxation so crossing branches near `+/-127 B` stay `rel32` instead of
    preventing 16-byte loop-header alignment.
  - Bumped incremental cache `FORMAT_VERSION` (`x64` to `32`, `aarch64` to
    `21`).

### Store runtime (`tools/wtime-aot/host`)
- **Generational Minor GC root skipping**:
  - Split defined instance GC globals into mutable vs. immutable offsets with a
    `const_roots_may_have_young` flag, and added conservative O(1) Young-dirty
    flags for host roots, weak refs, ephemerons, and exception objects so Minor
    GC skips Old-only root sets (`2.08x` under 2,000 Old-space roots).
- **Warm `StoreSnapshot` restoration**:
  - Cleared only the dirty prefix of `OLD_A` cards when `OLD_A` is active,
    guarded pointer rebasing on `delta != 0`, skipped empty patch allocations,
    and reused existing `Vec` capacities (`1.14x` on 500x warm restores).

## [0.1.18] - 2026-12-01

Major Store ABI 3, WasmGC compiler, and `wtime-aot-host` runtime performance
release: live callee-saved GC registers across calls, WasmGC bounds-check
elimination / LICM / subtype narrowing / per-field alias epochs / non-escaping
struct scalar replacement, Store tail-call transfers, compact safepoints and
shared runtime stubs, cancellable native loops, live memory views, and
accelerated snapshot restore and host dispatch. Core crates (`wtime-types`,
`wtime-decode`, `wtime-validate`, `wtime-runtime`) and `wtime-cli` remain
`#![forbid(unsafe_code)]` with zero external production dependencies, and
`tools/wtime-aot` remains `#![forbid(unsafe_code)]` with zero external
production dependencies.

### Ahead-of-time compiler (`tools/wtime-aot`)
- **Store ABI 3 & tail calls (`x64` & `aarch64`)**:
  - Added direct local `return_call_ref` tail-jumps on both `x64` and `aarch64`,
    cross-instance compatible tail transfers with suspended-caller restoration,
    and growing-arity transient overflow tail-call argument buffers
    (`docs/wtime-aot/x64-abi.md`).
  - Added descriptor capability bits for compact safepoint maps (bit 31),
    pre-shifted GC object header tables (`STORE_HEADER_TABLE_BIT`, bit 30), and
    x64 callee-saved GC register safepoints (`STORE_CALLEE_SAFEPOINT_BIT`,
    bit 29).
- **Callee-saved GC registers & Store register allocation (`x64`)**:
  - Kept traced GC and extern references live across calls in callee-saved GP
    registers (`Rbx, Rbp, R12, R13, R14`) using zero-bloat V2 compact/wide
    safepoint encodings and canonical `[Rbx, Rbp, R12, R13, R14]` saves in
    `HELPER_GC_COLLECT`.
  - Unlocked `R13`/`R14` across internal calls in memoryless `StoreCdylib`
    functions (plus leaf `R14` reuse on `x64` & `aarch64`), added a
    same-instance `call_ref` fast path (`callee_ctx == R15`), and preserved
    `Xmm16..31` in Store C-ABI helpers on AVX-512 hosts.
- **WasmGC & scalar/SIMD optimizer passes (`x64/opt.rs`, shared with `aarch64`)**:
  - Added `checked: bool` to `Op::ArrayGet`/`Op::ArraySet` with inductive and
    constant-length bounds-check elimination (BCE), `ArrayLen` and immutable
    `StructGet` LICM, subtype-aware `GcExactType` narrowing and branch
    refinement, per-`(root_canon, field)` `StructSet` alias epochs, non-escaping
    `StructNew`/`StructNewDefault` scalar replacement (SRA), small constant
    `ArrayNew`/`ArrayNewDefault` (`0..=8`) lowering to `ArrayNewFixed`, and
    `FuncRef`/`ReturnCall` inlining + `StoreCdylib` PGO `call_ref`
    devirtualization.
  - Added intra-block `known_young` and null/`i31ref` write-barrier elision on
    `x64`, Old→Old/null write-barrier filtering on `aarch64`, strict scalar F32
    packing, narrow checked vector reads, adjacent F32 load combining, `f64x2`
    root pairing, integer carry reuse, direct branches for small switches, and
    preserving parser arguments in registers through calls.
- **Code size, startup, & cancellation (`x64`, `aarch64`)**:
  - Added compact Store safepoint tables, shared direct-import trampolines,
    opt-in shared caller-context restoration, explicit native function layout,
    shared x64 Store GC card-marking slow path (`HELPER_MARK_CARD`), 7-bit byte
    `TEST` encodings, compile-time sorted export directories, and zero-sentinel
    Store loop cancellation polls (dropping the per-iteration null check).
  - Guarded serializing `ldmxcsr` in Store export/host trampolines and
    interleaved exit `stmxcsr` before `Xmm8..13` restores in
    `emit_store_host_trampoline`.
  - Retried `openat2` on `EAGAIN` in standalone sandboxed file helpers.

### Multi-module Store host runtime (`tools/wtime-aot/host`)
- **Host-call dispatch, guest stack & memory views**:
  - Added a stack `[MaybeUninit<ValRaw>; 16]` fast path in
    `make_unchecked_host_callback`, zero-`Arc::clone` dispatch on append-only
    `host_funcs`, lazy `ActiveCaller` resolution, and cached per-thread
    `stamp_stack_floors()`.
  - Added base-page (`MADV_NOHUGEPAGE`) native guest stacks, live private and
    shared memory views, aggregate linear-memory budget accounting, and sparse
    shared-backed page clearing on restore.
  - Fixed `store_exn_alloc_cb` to store `global_tag_id` in the exception record
    header so Wasm→Wasm `try_table (catch $tag)` dispatches accurately.
- **GC collector & snapshot restore**:
  - Added a packed 64-entry direct-mapped return-PC safepoint cache in stack
    walking, skipped empty WeakMap/ephemeron loops in Minor GC, and added
    L2-aware adaptive nursery growth (up to 4 MiB on `>= 32 MiB` old spaces).
  - Accelerated snapshot wire checksums and module identity with
    hardware-dispatched SHA-256, shared admitted module storage with lazy
    `OnceLock` fingerprints, enabled direct prepared-module chain restoration
    into fresh Stores, skipped redundant same-base relocation, validated
    snapshot invariants once at capture/deserialization, and replaced
    `HashMap` with flat `Vec<u32>` `cid_remap`.

## [0.1.17] - 2026-11-28

Portable binary `StoreSnapshot` serialization (`WTSN0001`), deterministic
module fingerprints, cross-`Engine` canonical type-ID remapping, and extensible
host `ExternRef` snapshot hooks in `wtime-aot-host` to enable full isolate I/O
hibernation ("sleep/wake") across processes and `Engine` instances. Core crates
(`wtime-types`, `wtime-decode`, `wtime-validate`, `wtime-runtime`) and
`wtime-cli` remain `#![forbid(unsafe_code)]` with zero external production
dependencies, and `tools/wtime-aot` remains `#![forbid(unsafe_code)]` with zero
external production dependencies.

### Multi-module Store host runtime (`tools/wtime-aot/host`)
- **Portable `StoreSnapshot` wire format (`WTSN0001`)**:
  - Added SHA-256-authenticated, bounds-checked `StoreSnapshot::to_bytes` and
    `StoreSnapshot::from_bytes` (`tools/wtime-aot/host/src/snapshot.rs`),
    encoding ABI/architecture tags, compacted GC heap bytes, relocation tables,
    sparse linear memories, tables, globals, WeakMap/WeakRef/Ephemeron arenas,
    and host `ExternRef` entries.
- **Cross-`Engine` restore & deterministic module fingerprints**:
  - Added deterministic SHA-256 `Module::fingerprint()` (`src/module.rs`)
    replacing process-local pointer identity, plus automatic canonical type-ID
    remapping (`cid_remap`) across GC struct/array headers and host function
    signatures when restoring into a separate `Engine` with shifted type IDs.
  - Added `Store::instance_count`, `Store::instance_module`,
    `Store::weak_ref_from_raw_parts`, `Store::ephemeron_from_raw_parts`, and
    `to_raw_parts` on `WeakAnyRef` / `GcEphemeron` (`src/store.rs`, `src/gc.rs`).
- **Host-extensible `ExternRef` snapshot hooks**:
  - Added `Store::capture_snapshot_with_externs`,
    `Store::restore_snapshot_with_externs`, and `SnapshotRestoreContext` so
    embedders can portably serialize and rebind host `ExternRef` payloads (such
    as JavaScript `WeakRef` and `FinalizationRegistry` cells) while preserving
    default rejection of opaque host payloads.

## [0.1.16] - 2026-11-28

Unified `main` release combining `v0.1.14` (per-function x64 `StoreCdylib`
incremental cache, x64 loop/SIMD/FP optimizations, and standalone Goose
OS/math/sandbox imports) and `v0.1.15` (GC-aware SSA optimization, live GC-ref
register allocation across bump-alloc safepoints, generational nursery + 512 B
card-table Minor GC, and binary `StoreSnapshot` heap snapshots), plus sandboxed
`env::gs_os_realpath` support across both `x64` and `aarch64`. Core crates
(`wtime-types`, `wtime-decode`, `wtime-validate`, `wtime-runtime`) and
`wtime-cli` remain `#![forbid(unsafe_code)]` with zero external production
dependencies, and `tools/wtime-aot` remains `#![forbid(unsafe_code)]` with zero
external production dependencies.

### Ahead-of-time compiler (`tools/wtime-aot`)
- **Sandboxed `env::gs_os_realpath` (`x64` & `aarch64`)**:
  - Added `env::gs_os_realpath` for standalone executables
    (`src/x64/{module,runtime,standalone_rt}.rs`,
    `src/aarch64/{mod,standalone_rt}.rs`, `docs/wtime-aot/x64-abi.md`),
    opening the target path with `O_PATH | O_CLOEXEC` beneath a `--allow-files`
    grant via `openat2(RESOLVE_BENEATH)` before resolving its canonical path
    through `/proc/self/fd/<fd>`.
- **Unified `v0.1.14` + `v0.1.15` compiler & cache contract**:
  - Merged `v0.1.15`'s GC-aware helper inlining, alias separation, read-only GC
    GVN/CSE, live-across-alloc GC-ref register allocation, and generational
    card-marking write barriers (`STORE_ABI_VERSION = 2`) onto `main`'s
    `v0.1.14` loop/SIMD/FP and per-function incremental x64 cache pipeline,
    bumping `inc_cache::FORMAT_VERSION` to `24`.

### Multi-module Store host runtime (`tools/wtime-aot/host`)
- **Unified generational GC, `StoreSnapshot`, and incremental x64 cache**:
  - Combined `v0.1.15`'s 16 GiB generational nursery + 512 B card-table Minor
    GC and `StoreSnapshot` (`capture_snapshot` / `restore_snapshot`) with
    `v0.1.14`'s `Config::cache` per-function x64 incremental compilation cache
    and raised memory64 host page cap, verified clean across `x86_64` and
    `aarch64` builds.

## [0.1.15] - 2026-11-28

`wtime-aot` GC-aware SSA optimization, live GC-ref register allocation across
bump-alloc safepoints, and `wtime-aot-host` generational copying GC +
`StoreSnapshot` binary heap snapshots (released from `feat/aarch64-store-ci`
prior to the unified `v0.1.16` `main` release). Core crates (`wtime-types`,
`wtime-decode`, `wtime-validate`, `wtime-runtime`) and `wtime-cli` remain
`#![forbid(unsafe_code)]` with zero external production dependencies, and
`tools/wtime-aot` remains `#![forbid(unsafe_code)]` with zero external
production dependencies.

### Ahead-of-time compiler (`tools/wtime-aot`)
- **GC-aware inlining, alias separation, and read-only GC GVN/CSE (`x64`)**:
  - Enabled inlining of Wasm-GC helpers (`StructGet`/`StructSet`/`StructNew`,
    `ArrayGet`/`ArraySet`/`ArrayLen`, `RefTest`/`RefCast`/`RefEq`/`I31*`).
  - Separated linear-memory and GC-heap alias classes so linear stores never
    clobber cached GC values and GC stores never clobber linear loads.
  - Added dominator-scoped GC GVN/CSE (`StructGet`/`ArrayLen`/immutable
    `ArrayGet`/`RefTest`/`RefEq`), `StructNew`/`StructSet` store-to-load
    forwarding, and redundant `RefCast`/`RefTest` elimination.
- **Register allocation of traced GC/Extern refs across bump-alloc safepoints (`x64` & `aarch64`)**:
  - Allowed traced GC/Extern refs live only across inline bump-allocation
    safepoints to live in callee-saved registers (`SafepointPlan::{gc_regs,
    ext_regs}`), spilling/reloading them exclusively in out-of-line cold GC
    stubs with zero fast-path overhead and clean OOM `rsp` restoration.
- **Generational card-marking write barriers (`x64` & `aarch64`, `STORE_ABI_VERSION = 2`)**:
  - Emitted inline Old-to-Young 512-byte card-marking write barriers on
    `StructSet`, `ArraySet`, `ArrayFill`, `ArrayCopy`, and `ArrayInitElem`
    against `StoreState::{gc_nursery_base, gc_arena_base, gc_card_table_base}`.

### Multi-module Store host runtime (`tools/wtime-aot/host`)
- **Generational Nursery + 512 B Card-Table Minor GC**:
  - Partitioned the 16 GiB virtual GC arena into `6.5 GiB` `OLD_A` + `6.5 GiB`
    `OLD_B` + `3 GiB` `NURSERY` + `26 MiB` `CARD_TABLE` (1 byte per 512 B Old
    card), supporting three concurrent 2 GiB arrays while preserving compact
    32-bit raw GC handles.
  - Added zero-syscall Young-Nursery Minor GC (`collect_minor_gc`) scanning
    only dirty Old cards via `old_card_first_obj` in 8-card `u64` chunks,
    preserving WeakMap/ephemeron/WeakRef semantics without copying Old Space
    or sweeping `extern_arena`, plus `Store::gc_minor_count()` /
    `Store::gc_major_count()`.
- **Binary `StoreSnapshot` (`capture_snapshot` / `restore_snapshot`)**:
  - Added shareable `StoreSnapshot` capturing compacted GC heap bytes,
    precomputed `gc_ref_offsets` and `func_ref_patches`, sparse non-zero 4 KiB
    linear/shared memory pages, instance `ctx_buf` tails, passive `elem_buf`s,
    dynamic tables, standalone globals, weak/ephemeron tables, and caller
    `OwnedRooted<EqRef>` roots, plus `Store::rebind_ephemeron` /
    `Store::rebind_weak_ref`.

## [0.1.14] - 2026-11-28

Unified `main` release merging `v0.1.13` (`wtime-aot` GC safepoint dedup /
non-null analysis and `wtime-aot-host` zero-copy `WTMS0002` mmap & warm
semi-spaces) with standalone Goose OS/math/sandbox imports, per-function x64
`StoreCdylib` incremental caching, and pure-Rust `x64` loop/SIMD/FP codegen
optimizations. Core crates (`wtime-types`, `wtime-decode`, `wtime-validate`,
`wtime-runtime`) and `wtime-cli` remain `#![forbid(unsafe_code)]` with zero
external production dependencies, and `tools/wtime-aot` remains
`#![forbid(unsafe_code)]` with zero external production dependencies.

### Ahead-of-time compiler (`tools/wtime-aot`)
- **Per-function x64 incremental cache for `StoreCdylib` (`--inc-cache`)**:
  - Extended content-addressed per-function x64 incremental caching
    (`src/x64/inc_cache.rs`) to `X64Target::StoreCdylib` with host binary salt
    keying so single-function edits across multi-thousand-function modules
    recompile only touched functions and relink unchanged functions directly
    into full O2 native x64 code.
- **x64 nested-loop layout, multi-exit rotation, `AddScaled` IV SR, and FP scheduling**:
  - Added nested-loop fallthrough block layout (`src/x64/regalloc.rs`),
    multi-exit counted-loop rotation (`rotate_counted_loops`), exact modular
    32-bit `AddScaled` induction-variable strength reduction, intra-block
    pure-FP/integer loop scheduling (`schedule_loop_fp_chains`), tautological
    comparison folding, and `i64` relational facts (`src/x64/ir.rs`,
    `src/x64/opt.rs`).
- **Schoolbook `MulHiU`, widening `u32` SIMD reductions, and spill-cache parity**:
  - Added schoolbook 64×64→128 `MulHiU` folding, widening `u32` SIMD
    reductions (`U32ZextSum`, `U32XorZextSum`) across x64 (SSE2/AVX2/AVX-512)
    and AArch64 NEON, and multi-instruction `SpillRegCache` forwarding while
    preserving `v0.1.13`'s `sgp2_val` GC scratch fast path.
- **Standalone Goose OS/math/sandbox imports (`x64` & `aarch64`)**:
  - Added standalone Goose OS, Ryū `f64` digit formatting, `stdin`, random,
    sleep, atomic write, and directory-listing imports with `openat2` sandbox
    enforcement (`src/x64/standalone_goose.rs`, `src/x64/standalone_rt.rs`,
    `src/aarch64/standalone_rt.rs`).
- **AArch64 CI parity**:
  - Fixed AArch64 `-D warnings` unused-variable/import lints in
    `src/x64/tests_unit.rs` and `host/tests/store_suite.rs`, and formatted
    `src/x64/lower.rs`.

### Multi-module Store host runtime (`tools/wtime-aot/host`)
- **Per-function incremental x64 cache & memory64 cap**:
  - Wired `Config::cache` into `StoreCdylib` `x86_64` per-function incremental
    caching (`host_cache_salt`) and raised the memory64 host page cap in
    `host/src/memory.rs`.

## [0.1.13] - 2026-11-28

`wtime-aot` GC codegen & image-size optimizations plus `wtime-aot-host`
throughput, zero-copy mmap, and Wasmtime-parity release. Core crates
(`wtime-types`, `wtime-decode`, `wtime-validate`, `wtime-runtime`) and
`wtime-cli` remain `#![forbid(unsafe_code)]` with zero external production
dependencies, and `tools/wtime-aot` remains `#![forbid(unsafe_code)]` with zero
external production dependencies.

### Ahead-of-time compiler (`tools/wtime-aot`)
- **GC safepoint table deduplication (`x64` & `aarch64`)**:
  - Prefix-sharing sorted safepoint slot pool deduplication
    (`build_deduped_safepoint_slot_pool`), shrinking `.rodata` safepoint tables
    on large Wasm-GC images with zero ABI change.
- **x64 Wasm-GC codegen & `.text` shrinking**:
  - Moved slow `HELPER_GC_COLLECT` retry paths out-of-line into cold
    function-tail stubs (`ColdGcAllocStub`) so hot bump-allocation checks stay
    predicted fallthroughs.
  - Added static + RPO cross-block non-null analysis (`compute_gc_nonnull_info`)
    covering non-nullable params, globals, struct fields, array elements, call
    results, `br_on_null`/`br_on_non_null`, `i64.eqz` branch refinements, and
    dominating dereferences, plus zero-gap `sgp2_val` caching and fused
    single-use `(I32Eqz | I64Eqz | RefEq) + BranchIf` compare-branches.
  - Added 32-bit/narrow GC ops to `val_upper32_zero`, coalesced `>= 4`
    contiguous zero globals in `emit_store_init_instance` into `rep stosq`,
    dropped redundant `or $0` on struct headers, and reused zeroed scratch
    registers in `struct.new`/`array.new_fixed`.

### Multi-module Store host runtime (`tools/wtime-aot/host`)
- **Lock-free GC/type hot paths, warm semi-spaces, zero-copy mmap, and bulk UTF-16**:
  - Added lock-free canonical type/GC access, warm semi-space reuse across
    minor collections, zero-copy `WTMS0002` `mmap` deserialization, and bulk
    UTF-16 `ArrayRef` reads/writes.
- **Wasmtime API parity & idle RSS reclamation**:
  - Decoupled `OptLevel` from `Engine::precompile_compatibility_hash()` so
    `OptLevel::Speed` / `enable_compiler(false)` engines deserialize
    `OptLevel::SpeedAndSize` precompiled modules.
  - Fixed `Module::image_range()` to report the actual mapped `SoMapping::Mmap`
    `base .. base + image_len` range.
  - Added `Store::reclaim_inactive_gc_space(&mut self)` (`madvise(MADV_DONTNEED)`
    on the inactive GC semi-space) so embedders can reclaim physical RSS pages
    from idle isolates without disturbing live objects.

## [0.1.12] - 2026-11-27

Full AArch64 `StoreCdylib`, Wasm GC, Wasm Threads, 8 GiB GC semi-space, and
cross-architecture `wtime-aot-host` CI release. Core crates (`wtime-types`,
`wtime-decode`, `wtime-validate`, `wtime-runtime`) and `wtime-cli` remain
`#![forbid(unsafe_code)]` with zero external production dependencies, and
`tools/wtime-aot` remains `#![forbid(unsafe_code)]` with zero external
production dependencies.

### Ahead-of-time compiler (`tools/wtime-aot`)
- **Full AArch64 `StoreCdylib` + Wasm GC + Wasm Threads (`--backend aarch64`)**:
  - Exported `compile_wasm_to_aarch64_so` supporting `X64Target::StoreCdylib`
    with `wt_store_get_desc` (96-byte `StoreModuleDesc`), `WTST0001` metadata,
    sorted `SafepointHeader`/`SafepointEntry` `.rodata` tables, and unified
    `(FP, LR)` GC stack walking matching `x86_64`.
  - Lowered all Wasm GC instructions (`struct.*`, `array.*`, `i31.*`,
    `ref.test`/`ref.cast`, `ref.eq`, `any.convert_extern`/`extern.convert_any`),
    all Wasm Threads atomics (`dmb ish`, `ldar*`, `stlr*`, `ldaxr*`/`stlxr*`
    RMW/cmpxchg, `atomic.wait`/`notify`), and multi-module imports, exports,
    tables, memories, globals, tags, and exceptions on AArch64.
  - Preserved callee-saved `X19..X28` and full 128-bit `Q8..Q15` across
    deduplicated Store host trampolines and bumped AArch64 incremental cache
    `FORMAT_VERSION` to `16`.
  - Added AArch64 `StoreCdylib` codegen, `llvm-objdump` disassembly, and
    `A64Vm` verification tests.

### Multi-module Store host runtime (`tools/wtime-aot/host`)
- **Native AArch64 support**:
  - Dispatched `Module` native compilation per `target_arch` (`x86_64` /
    `aarch64`), included `std::env::consts::ARCH` in compatibility/version
    digests, enlarged `SigJmpBuf` (`#[repr(C, align(16))]` 320 bytes), and
    wired AArch64 `uc_mcontext.pc` + `SIGTRAP` fault handling.
- **8 GiB GC semi-space reserve (`>2 GiB` `ArrayRef` support)**:
  - Expanded each Cheney semi-space reserve from `1 GiB` to `8 GiB` (`16 GiB`
    `MAP_NORESERVE` arena) using `(off >> 2)` 32-bit raw handles (bit 31 flips
    across Space A ↔ Space B), `MADV_DONTNEED` on semi-space flip, and
    lazy-zero allocation for large zero-initialized arrays.
  - Added `large_byte_array_2gib_plus_16_survives_gc` integration test.

### CI (`.github/workflows/ci.yml`)
- Added `tools/wtime-aot/host` `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`,
  and `cargo test --locked` to both `ubuntu-24.04` (`x86_64`) and
  `ubuntu-24.04-arm` (`aarch64`) CI runners, and fixed `tools/wtime-aot`
  formatting drift.

## [0.1.11] - 2026-11-27

Multi-module Wasm GC, Threads/atomics, and host runtime release for `wtime-aot`
(`--backend x64`) and the new standalone `wtime-aot-host` crate — enabling full
multi-module Wasm GC language runtimes (such as Scriptw) to compile ahead of
time and execute natively with zero LLVM, zero V8, and zero Cranelift. Core
crates (`wtime-types`, `wtime-decode`, `wtime-validate`, `wtime-runtime`) and
`wtime-cli` remain `#![forbid(unsafe_code)]` with zero external production
dependencies.

### Ahead-of-time compiler (`tools/wtime-aot`)
- **Wasm Threads & atomics on `--backend x64`**:
  - Added x64 lowering and native encoding for `atomic.fence`, atomic
    loads/stores, `rmw.add/sub/and/or/xor/xchg`, `cmpxchg`, and
    `memory.atomic.wait32/wait64/notify` via Store runtime callbacks.
- **Multi-module `StoreCdylib` ABI (`WTST0001`)**:
  - Added `X64Target::StoreCdylib` emitting shared `.so` images with a single
    `wt_store_get_desc` ELF descriptor, compact `WTST0001` binary metadata,
    cross-module `call`/`call_indirect`/`call_ref`, shared/private multi-memory,
    cross-module exception tags, and `wt_store_init_instance`.
  - Preserved callee-saved Wasm `Xmm8..Xmm13` and `MXCSR` across
    `emit_store_host_trampoline` on both normal and trap/exception return paths.
  - Raised `StoreCdylib`-only local/signature caps (`STORE_MAX_TOTAL_LOCALS`,
    `STORE_MAX_TOTAL_SIG_ARITY`) for large JS-to-WasmGC modules while keeping
    `BlotCdylib` and `StandaloneExec` validation limits unchanged.
- **Library API (`tools/wtime-aot/src/lib.rs`)**:
  - Exposed `wtime-aot` as a safe-Rust (`#![forbid(unsafe_code)]`) library
    crate alongside the `wtime-aot` CLI binary.

### Multi-module Store host runtime (`tools/wtime-aot/host`)
- Added standalone `wtime-aot-host` crate (excluded from the zero-dependency
  core workspace) implementing `Engine`, `Config`, `Module`, `Store`, `Linker`,
  `Instance`, `Memory`, `SharedMemory`, `Table`, `Global`, `Func`, `Tag`,
  `RootScope`, `Rooted`, `OwnedRooted`, and `InterruptHandle`.
- Implemented a precise Cheney semi-space copying garbage collector with Wasm
  safepoint stack walking across reentrant Host↔Wasm calls, `WeakAnyRef`,
  `GcEphemeron`, WeakMap reference tables, `ExternRef` finalization, and
  recoverable `GcHeapOutOfMemory` (`StoreLimits`).
- Added end-to-end native test suite (`tools/wtime-aot/host/tests/store_suite.rs`,
  9 tests covering multi-module linking, reentrant GC stack walking,
  weak/ephemeron chains, cross-module exceptions, shared memory atomics,
  recoverable GC OOM, preemptive `InterruptHandle`, and `Xmm8..Xmm13` C-ABI
  preservation).

## [0.1.10] - 2026-11-27

AOT vectorization, SIMD lowering, and binary-heap optimization release for
`wtime-aot` (`--backend x64` SSE2/AVX2/AVX-512 and `--backend aarch64` NEON):
pure nested-loop outer SIMD vectorization (`Op::SimdOuterLoop`), constant-immediate
SIMD lane shifts, `pmovzxbd`/`vpmovzxbd` zero-extension fusion with DOM-GVN
deduplication, wrap-safe variable-stride 4× counted-loop unrolling, and algebraic
binary-heap `sift_down` reassociation + hole-sift store sinking — sweeping all 12
benchmark kernels across both suites against Wasmtime `49.0.3`, Node V8 `v26.5.0`,
and Bun JSC `1.4.5` with 100% bit-exact output parity. Core crates remain
`#![forbid(unsafe_code)]` with zero external production dependencies.

### Ahead-of-time compiler (`tools/wtime-aot`)
- **Pure nested-loop outer SIMD vectorization (`Op::SimdOuterLoop`)**:
  - Added `vectorize_pure_outer_loops` (disabled under `--spectre-mitigations`)
    converting pure counted outer loops with early-exit `f32` inner loops into
    predicated multi-lane SIMD execution with exact partial-lane tail masking,
    horizontal `i32` wrapping accumulation, and dynamic-bound guard fallbacks.
  - Lowered `Op::SimdOuterLoop` natively across 16-wide AVX-512 (`zmm` + `k1`
    opmask), 8-wide AVX2 (`ymm`), 4-wide SSE2 (`xmm`), and 4-wide AArch64 NEON
    using NaN-exact quiet unordered FP comparisons (`vcmpnlt_uqps` / `vcmpnle_uqps`)
    and full `Xmm8..Xmm13` callee-save & `vzeroupper` accounting.
  - Remapped `Op::SimdOuterLoop` / `Op::SlpWideChain` `args: ValRange` across
    counted-loop BCE versioning passes, refreshed `def_op` across multi-loop
    rewrites, and tightened raw-`Val` escape checks.
- **Immediate SIMD shifts, `vpmovzxbd` fusion, & variable-stride 4× unrolling**:
  - Lowered constant-immediate SIMD shifts (`0xfd8b..=0xfd8d`, `0xfdab..=0xfdad`,
    `0xfdcb`, `0xfdcd`) to single immediate `psll*/psrl*/psra*` / `vpsll*/vpsrl*/vpsra*`
    instructions with exact modulo masking and shift-0 elision.
  - Added `V128_UN_I32X4_EXTEND_LOW_I8X16_U` (`pmovzxbd`/`vpmovzxbd` on x64,
    `2× uxtl` on AArch64), DOM-GVN `GvnKey::V128Un` deduplication, and 4-lane
    `i8x16.extract_lane_u` + `i32x4.splat/replace_lane` chain fusion.
  - Extended `unroll_counted_loops_4x` with wrap-safe 4-guard variable-stride
    `UnrollStep::VarInc(Val)` dynamic-stride unrolling.
- **Binary-heap `sift_down` reassociation & hole-sift store sinking**:
  - Added `optimize_sift_down_loops` rewriting BCE-versioned `i32`/`i64`
    max-heap and min-heap sift loops into a rotated 2-child hot loop (parallel
    `a[left]`/`a[left+1]` loads, speculative `2*left+1`/`2*left+3` indices,
    1 `cmp` + 3 `cmov`s, 1 store per level, cold 1-child leaf exit, and a
    0-swap-guarded sunk exit store with single-predecessor branch-fact checking).
- **Incremental cache & tests**:
  - Bumped incremental cache `FORMAT_VERSION` (`x64`: `19 -> 20`, `aarch64`:
    `14 -> 15`).
  - Added comprehensive IR, disassembly, native oracle, AArch64 NEON, and
    soundness-audit regression tests (`x64_final_stretch_p1_*`, `p2_*`, `p3_*`,
    `x64_final_stretch_audit_regressions`, and
    `aarch64_final_stretch_outer_simd_pmovzxbd_and_sift_down_parity`).

## [0.1.9] - 2026-11-27

Scalar codegen and loop-optimization release for `wtime-aot` (`--backend x64`,
with shared Stage 2 IR passes benefiting `aarch64`): inductive join/loop-header
`u32` bounds propagation, branchless 2-pointer merge-loop versioning &
paired-`Store` diamond if-conversion, x86-64 `ZF` flag reuse & pre-`cmp`
backedge move hoisting for macro-fusion, phi-edge peer coalescing, single-use
loop-constant rematerialization, and zero-gap spill-slot register forwarding.
Core crates remain `#![forbid(unsafe_code)]` with zero external production
dependencies.

### Ahead-of-time compiler (`tools/wtime-aot`)
- **Inductive join/loop-header BCE & branchless merge-loop if-conversion**:
  - Added `refine_join_param_bounds`, `unwrap_min_u_src` (requiring proven
    `<=u imm` fallback arms on `I32Imm` selects), and dominator-chain
    `extract_term_i32_cmp` inside DOM-GVN/BCE to prove non-circular `u32` upper
    bounds across multi-predecessor joins and loop headers.
  - Extended `if_convert_trivial_diamonds` to merge identical-address GP
    `Op::Store` diamonds into adjacent `CmpSelect`s + a single `Op::Store`
    sharing one `cmp` via `live_flags`.
  - Added `static_u32_upper_bound` and `if_convert_two_ptr_merge_loops` to
    version guarded 2-pointer merge loops (proving `k <= hi - 2` under a
    preheader `i_init <u mid && j_init <u hi` guard) into a branchless
    `cmp` + `cmov` + single `Op::Store` + macro-fused `jb` backedge fast loop
    while preserving the untouched slow loop as the exact fallback for
    adversarial/wrapping inputs.
- **x86-64 `ZF` flag reuse, pre-`cmp` macro-fusion, & zero-gap spill forwarding**:
  - Added `LiveFlags::IntZero` on flag-setting `add`/`sub`/`and`/`or`/`xor`
    instructions (never `imul` or `lea`), reused exclusively for `BranchIf` /
    `Eq 0` / `Ne 0` checks.
  - Added `will_reuse_int_flags` and `can_hoist_moves_before_cmp` to hoist
    non-aliasing backedge moves ahead of `cmp`/`test` for x86 `cmp/add/test +
    jcc` macro-fusion.
  - Added intra-block zero-gap spill-slot register forwarding (`just_spilled`,
    guarded by exact code-offset equality and `is64 || is_upper32_zero(v)`).
- **Register coalescing, constant rematerialization, & incremental cache**:
  - Added `add_phi_peer` phi-edge coalescing priority and single-use
    non-hoisted `ConstI32` rematerialization in `regalloc.rs`.
  - Bumped incremental cache `FORMAT_VERSION` (`x64`: `18 -> 19`, `aarch64`:
    `13 -> 14`) and added IR/oracle parity and soundness regression tests
    (`x64_scalar_gap_bce_merge_ifconv_and_flags_parity`,
    `x64_scalar_gap_audit_regressions`).

## [0.1.8] - 2026-11-27

SIMD, vectorization, loop optimization, and virtual-memory bounds-checking
performance release across both `wtime-aot` (native `x64` and `aarch64`) and
the safe-Rust `wtime-runtime` `register-executor`: EVEX/ZMM SLP widening,
`xmm16..xmm31` register expansion, hardware FMA, dynamic/relational/inclusive
software BCE, 4× counted loop unrolling, opt-in `--guard-pages` for
`--blot-cdylib` (`x64` and `aarch64`), and unboxed `[u64; 2]` v128 + Wasm 3.0
relaxed FMA execution in `register-executor`. Core crates remain
`#![forbid(unsafe_code)]` with zero external production dependencies.

### Ahead-of-time compiler (`tools/wtime-aot`)
- **AVX-512 (`x64-v4`) EVEX/ZMM SLP widening, `xmm16..xmm31`, hardware FMA, & fast SIMD lowering**:
  - Added `Op::SlpWideChain` (`slp_fuse_v128_wide`) widening adjacent 128-bit
    SIMD chains to 256-bit YMM (`x64-v3`) and 512-bit ZMM (`x64-v4`) with
    `k1` opmask NaN canonicalization, cold out-of-line 128-bit overlap
    fallbacks, hoisted `vzeroupper`, and exact-order NEON lowering on
    `aarch64`.
  - Unlocked `xmm16..xmm31` on `x64-v4` (AVX-512VL EVEX), lowered `v128` via
    3-address VEX/EVEX with memory-operand folding, broadcasts, single-insn
    `vcvtudq2ps`, and fast `i8x16.shuffle` paths, and emitted hardware FMA
    (`vfmadd231*`/`vfnmadd231*` on `x64`, `fmla`/`fmls` on `aarch64`) for
    Wasm 3.0 `relaxed_madd`/`relaxed_nmadd`.
- **Stage 2 pure-software BCE & 4× counted loop unrolling**:
  - Added `version_dynamic_counted_loops` dynamic loop-versioned software BCE
    (covering both strict `<`/`>` and inclusive `<=`/`>=` signed/unsigned bounds
    with wrap-safe preheader guards; disabled under `--spectre-mitigations`),
    dominating-guard relational `LtU`/`LeU` propagation and branch folding, and
    `Op::Select` `live_flags` reuse.
  - Added `Term::BranchIf` countdown loop rotation and 4× counted loop
    unrolling (`unroll_counted_loops_4x`) for exact constant multiples
    (`T >= 8 && T % 4 == 0`, inc/dec) and dynamic loops (`LtU`/`LtS` inc and
    `i -= 1 != 0` countdown) with single-step parallel escaping-value
    substitution.
- **Opt-in `--guard-pages` for `--blot-cdylib` (`--backend x64` and `--backend aarch64`)**:
  - Default `--blot-cdylib` builds remain signal-handler-free. Opt-in
    `--guard-pages` reserves `8 GiB + 64 KiB` `PROT_NONE` for `memory32`
    (including `(memory 0 0)`), emits `DT_FLAGS_1 = DF_1_NODELETE` and a
    64-byte writable `GuardState` tail in `PT_LOAD 2`, and installs a
    thread-safe one-time chained `SA_SIGINFO | SA_ONSTACK | SA_NODEFER`
    `SIGSEGV` handler scoped strictly to `[GuestCodeStart, GuestCodeEnd)`,
    per-invocation `Ctx` recovery slots, and `[mem_base, mem_base + 8 GiB + 64 KiB)`.
  - Preserves host callee-saved registers (`MXCSR`/`vzeroupper` on `x64`,
    `D8..D15` on `aarch64`) and pinned globals on trap unwind; saves/zeroes/restores
    guard slots across `HELPER_HOST_CALL` and nested `blot_aot_active_*`
    reentry; chains non-guest faults cleanly (including `si_code <= 0`
    software `SIGSEGV` under `SIG_IGN` and `SIG_DFL` via `tgkill`); fixes
    coalesced `Op::BoundsCheck` + DCE interaction (`bounds_check_covered_by_subsequent_mem_op`);
    rejects `--guard-pages` on `--backend c`/`rust` or combined with
    `--spectre-mitigations` (exit code `2`); and isolates build and incremental
    cache keys.

### Core libraries (`wtime-runtime`)
- **Unboxed `v128`, Wasm 3.0 relaxed FMA, dense `mem0` hoisting, & fused superinstructions (`register-executor`)**:
  - Unboxed hot `v128` SIMD operations and Wasm 3.0 relaxed FMA
    (`0xfa05..=0xfa08`) directly into `[u64; 2]` `RegOp` slots (plus fused
    two-rounding `F64x2MulAdd`, safe SWAR `i8x16`/`i16x8` arithmetic,
    `i64x2.mul`, `i32x4` cmp/shift, `bitmask`/`any_true`, and guarded
    `SimdExtract32`), preserving `#![forbid(unsafe_code)]`, zero external
    production dependencies, `size_of::<RegOp>() <= 12`, and exact fuel,
    cancellation, and NaN parity.
  - Hoisted dense `mem0` slice access inside `dispatch_inner` (with safe reload
    across grow/calls/instance switches), fixed sparse zero-length
    `memory.copy`/`memory.fill` OOB bounds checks at offset `65536`, added 10
    fused scalar superinstructions, and switched canonical Wasm 3.0 relaxed FMA
    to single-rounding `f32::mul_add` / `f64::mul_add`.

## [0.1.7] - 2026-11-26

Major execution-performance release across both `wtime-aot` (native `x64` and
`aarch64`) and the safe-Rust core runtime (`wtime-decode`, `wtime-validate`,
`wtime-runtime`): branchless Spectre SLH, value-range BCE, VEX memory folding,
dual global pinning, SSA loop live-range splitting & address rematerialization,
AVX-512 (`x86-64-v4`) EVEX encoding & general counted-loop auto-vectorization,
native `WTPGO1` profile-guided optimization (`--pgo-gen` / `--pgo-use`) with
speculative devirtualization & hot-first `.text` layout, cold module prep &
fast `register-executor` upgrades, and multi-pass soundness audit fixes. Core
crates remain `#![forbid(unsafe_code)]` with zero external production
dependencies.

### Ahead-of-time compiler (`tools/wtime-aot`)
- **Branchless Spectre v1 SLH, value-range BCE, VEX memory folding, dual global pinning, & AArch64 loop alignment**:
  - Upgraded `--spectre-mitigations` on `x64` (`cmov` mask), `aarch64`
    (`csel` mask), and `c` (branchless mask) to Speculative Load Hardening
    (SLH) on linear-memory bounds checks while preserving full barriers on
    control-flow/table dispatch and shared bulk helpers.
  - Added SSA value-range bounds-check elimination (BCE) for monotonic/bounded
    indices (`u32::from(u8/u16)` masks, shifts, proven bounds), x64 VEX/AVX2
    memory-operand folding for loads into FP/SIMD binary operations, dual hot
    Wasm global pinning (`R12` + `R13`) on `x64`, and 16-byte loop-header
    alignment on `aarch64`.
- **SSA loop live-range splitting & address rematerialization**:
  - Added SSA `Op::Copy` loop live-range splitting and `RematAddr` address
    rematerialization across both `--backend x64` and `--backend aarch64` to
    eliminate hot-loop register spills and redundant address reloads.
- **AVX-512 (`x86-64-v4`) EVEX backend & general counted-loop auto-vectorization**:
  - Added native EVEX (`512-bit` ZMM) instruction encoding and `--target-cpu`
    `x64-v4` / `native` AVX-512F+VL+BW+DQ dispatch on `x64` (with `vzeroupper`
    cleanup and compressed `disp8*64` addressing).
  - Added general counted-loop auto-vectorization lowering (`Op::VecElemLoop`
    for elementwise array/scalar kernels and `Op::VecReduceLoop` for sum and
    dot-product reductions) across `x64` (`v2`/`v3`/`v4`) and `aarch64` (NEON)
    with full trap-before-write & overlap/wrap guards.
- **Native `WTPGO1` profile-guided optimization (`--pgo-gen` / `--pgo-use`)**:
  - Added two-pass native PGO (`--pgo-gen <profile>` / `--pgo-use <profile>`)
    with binary `WTPGO1` profile emission and loading across `x64` and
    `aarch64`, bound into build and incremental cache keys.
  - Added per-callsite Boyer–Moore majority indirect-call target profiling,
    speculative `call_indirect` devirtualization + inlining of dominant direct
    targets (preserving signature checks and trap behavior), and hot-first
    `.text` function layout ordering.
- **AOT soundness & CI fixes**:
  - Hardened `VecElemLoop`/`VecReduceLoop` constant-fold, wrap-around, and
    aliasing checks; fixed `RematAddr` / `Copy` liveness & parallel-move
    coalescing edge cases; guarded `x64` EVEX GNU `objdump` disassembly unit
    check to `#[cfg(target_arch = "x86_64")]` for native ARM64 CI; and fixed
    PGO profile validation and indirect-call speculative guard emission.

### Core libraries (`wtime-decode`, `wtime-validate`, `wtime-runtime`)
- **Cold module decode, validation, & instantiation speedups**:
  - Reduced per-function allocation overhead in `wtime-decode` and
    `wtime-validate` with flat `local_runs` representation, lazy `ControlMap`
    construction, and a 64 MiB dense memory-initial-data cap (falling back
    cleanly without oversized eager allocations).
- **Experimental `register-executor` fast-tier upgrades** (opt-in, disabled by
  default):
  - Added pooled register banks to avoid per-call heap allocations, fused
    hot-loop superinstructions, `FastType::Ref` admission with full GC root
    scanning and survival across allocations/collections, and zero-frame
    `try_invoke_leaf` dispatch for leaf calls.
  - Hardened `register-executor` and validator bounds/resource checks,
    preserving exact Wasm semantics, fuel accounting, and cancellation
    contracts across all tiers.

## [0.1.6] - 2026-11-26

Multi-tenant & side-channel hardening sweep (all opt-in with zero overhead on
default local execution), full 236-opcode fixed-width Wasm SIMD128 support in
`wtime-aot --backend c`, and multi-round compiler/runtime soundness and
resource-cap hardening across `wtime-runtime`, `wtime-aot` (`x64`, `aarch64`,
`c`), and `wtime-aot-rt`. Core crates remain `#![forbid(unsafe_code)]` with
zero external production dependencies.

### Core libraries & CLI (`wtime-types`, `wtime-runtime`, `wtime-cli`)
- **Opt-in untrusted-worker profile**:
  - Added `FeatureSet::untrusted_worker()` (stable core with `threads: false`
    to disallow concurrent atomic counter-thread timers),
    `ResourceLimits::untrusted_worker()` (16 MiB module cap, 64 MiB memory,
    32 MiB GC, 16 MiB continuations, 65,536 tables/objects, 1,024 call depth,
    16,384 stack height, 10M default fuel, `compile_threads = 1`),
    `Config::untrusted_worker()`, and `wtime-cli --profile untrusted-worker`
    (preserving explicit `--fuel` overrides).
  - Documented explicit architectural-vs-OS isolation boundaries on `Config`
    and `Store` and added [`docs/architecture/security-model.md`](docs/architecture/security-model.md).
- **GC, continuation, and `register-executor` resource-cap hardening**:
  - Borrowed `&SubType` in `gc_type` instead of cloning `StructType::fields`
    per struct access; eliminated `max_gc_bytes` double-charging and temporary
    allocations in in-place `array.init_data`/`array.init_elem`, using fallible
    `try_reserve_exact` and validated zero-alloc `copy_fields` for `array.copy`.
  - Filtered continuation capture/bind/install root vectors to traceable
    reference values only, pre-checked GC object and byte budgets before
    allocating, and switched to fallible reservations.
  - Bounded `register-executor` fast-tier per-function `BlockMeta`,
    `stack_types`, `static_labels`, and `CompileLabel` prefix copies with
    fallible reservations (cleanly declining to `Decoded` on limit) and
    declined uncached multi-instruction bodies when zero fuel remains.

### Ahead-of-time compiler (`tools/wtime-aot`) & runtime (`tools/wtime-aot/rt`)
- **Full 236-opcode fixed-width Wasm SIMD128 in `--backend c`**:
  - Implemented all remaining 227 standard Wasm SIMD128 opcodes (including
    `f32x4.convert_i32x4_u` / `0xfdfb`) with packed vector helpers,
    rounding-mode isolation, and interpreter-oracle parity across all 236
    opcodes.
- **Opt-in clock policies (`--no-clock`, `--clock-coarsen-ns N`)**:
  - Added `--no-clock` and `--clock-coarsen-ns N` across standalone `x64`,
    standalone `aarch64`, and Goose (`wtime-aot-rt`, `ClockPolicy` /
    `Policy::clock`): returns WASI `EACCES` (`2`) / `0` when denied and
    truncates timestamps to multiples of `N` ns when coarsened.
  - Standalone `x64`/`aarch64` ELFs omit `clock_gettime` syscalls completely
    under `--no-clock` when `--timing-json` is absent, and Goose skips internal
    `Instant::now()` / `SystemTime::now()` calls when `--timing-json` and
    `--time-limit` are absent.
- **Opt-in Spectre v1 hardening (`--spectre-mitigations`)**:
  - Added `--spectre-mitigations` to `wtime-aot` and `wtime-aot build`, bound
    into all top-level build and incremental cache keys (`x64-inc` v12,
    `a64-inc` v7) and fail-closed on `--backend rust`.
  - Emits `lfence` (`x64`), `dsb nsh; isb` (`aarch64`), and `WT_SPEC_BARRIER()`
    (`c`) after linear memory, extra-memory, `memory64`, table, `call_indirect`,
    `call_ref`, `br_table`, and all 9 shared native bulk memory/table helper
    bounds checks (`memory.copy`/`fill`/`init`, extra-memory `copy`/`fill`,
    `table.init`/`copy`/`grow`/`fill`), disabling guard-page elision and Stage 2
    loop BCE/vectorization.
  - Scrubs committed linear memory, extra memories, active dynamic tables, used
    exception-slab bytes, and `Ctx` (followed by a barrier) before `munmap`/`free`
    in `blot_aot_drop` and failing `blot_aot_new` cleanup across `x64`,
    `aarch64`, and `c`.
  - Published exact Linux `seccomp-bpf` syscall tables and measured native
    `x86_64` Spectre overhead benchmarks in `docs/architecture/security-model.md`
    and `docs/wtime-aot/x64-abi.md`.
- **Multi-round AOT & Goose sandbox hardening**:
  - `x64`: handled `CallCatch`/`CallIndirectCatch` effects in LICM, GVN/BCE,
    and load forwarding; unified multi-memory growth tracking; fixed extra-memory
    `Op::StoreMem` spilled/rematerialized pointer double-basing by `R14`; fixed
    SIMD spill-aliasing (`prep_bin_swap`, `emit_ucmp`, `i8x16.lt_u`, `extmul`,
    `i64x2.mul`); guarded `memory64` page shifts, strict `u64` parsing, and
    `readlinkat` truncation.
  - `aarch64` & `c`: bounded AArch64 `regalloc` backward liveness memory/work
    with `CompileBudget` LIFO reservations; preserved store/table-set address
    scratch and `AddScaled` operands across large spills; fixed `v128.bitselect`,
    `pmin`/`pmax`, and shuffle spill-aliasing; rolled back all mappings on
    `blot_aot_new` failure; enforced `!in_call` in C Blot ABI 8; hardened cache
    reads and staged build cleanup.
  - `wtime-aot-rt` Goose host: charged `goose.write` output limits before
    reading guest memory with fallible reservations, bounded stdin reads with
    EINTR-safe `INPUT_LIMIT`, and hardened file opens via verified parent-dirfd
    paths (`O_NOFOLLOW|O_NONBLOCK|O_NOCTTY`) and post-open allowlist checks.

## [0.1.5] - 2026-11-25

Wasm 3.0 `table64` & `function-references` (`call_ref`, `return_call_ref`,
`ref.as_non_null`, `br_on_null`, `br_on_non_null`, explicit table initializers,
typed concrete function references) across BOTH `--backend x64` and
`--backend aarch64`, major branchy-loop & register-allocation codegen wins
(`heapsort_i32` **1.54×** faster at **`32.29 µs`**, now beating Wasmtime `49.0.3`
on all 6 of 6 benchmark kernels even with explicit software bounds checks),
full AArch64 regalloc/trace-layout/prologue parity, native ARM64 CI fixes, and
automated dual-arch Linux `x86_64` + `aarch64` GitHub Release publishing. Core
crate `#![forbid(unsafe_code)]`, zero external production dependencies, and
public APIs remain unchanged.

### Ahead-of-time compiler (`tools/wtime-aot`, standalone tool)
- **Wasm 3.0 `table64` and `function-references` on BOTH `--backend x64` and `--backend aarch64`**:
  - Enabled `function_references` in the shared AOT validation profile and
    admitted typed concrete function references `(ref $t)` / `(ref null $t)`,
    non-nullable `funcref`/`externref`/`exnref`, explicit table initializers
    (`0x40 0x00`), and 64-bit `table64` limits (`0x04`/`0x05`) across static
    and dynamic tables, active element segments (`i64.const` offsets), globals,
    locals, params, and block signatures.
  - Lowered `call_ref` (`0x14`), `return_call_ref` (`0x15`, O(1) tail-call
    frame reuse), `call_ref` inside `try_table` (preserving `catch`/`catch_all`
    unwind while trapping `TRAP_INDIRECT_CALL` on null without catching),
    `ref.as_non_null` (`0xd4`), `br_on_null` (`0xd5`), `br_on_non_null`
    (`0xd6`), and full 64-bit `table64` indexing/bounds checks (`call_indirect`,
    `return_call_indirect`, `table.get`/`set`/`size`/`grow`/`fill`/`init`/
    `copy` including 64↔32 mixed table copies) with zero new IR op variants.
  - Bumped incremental cache versions (`x64-inc` v10, `a64-inc` v4→v5) and
    added a 17-case differential oracle (`oracle_wasm3_table64_and_function_references`
    + `a64_wasm3_table64_funcref` + native ARM64 `ET_EXEC` check in
    `tests/aarch64_native.rs`) verifying high-32-bit `0x1_0000_0000` OOB traps,
    100,000-deep `return_call_ref` tail recursion, and `call_ref` + `try_table`.
- **Branchy-loop & Goose codegen sweep (`--backend x64` & shared SSA IR)**:
  - Extended `Op::AddScaled` with signed `disp: i32` (folding `(i << 1) + 1`
    into a single 1-cycle `lea` / AArch64 shifted `add`+`add`), raised inline
    `MemCopyConst`/`MemFillConst` cap from `64 -> 128` bytes with constant-zero
    AVX2/SSE2/NEON fast paths, upgraded `forward_loop_carried_scaled_loads` to
    split `Term::CmpBranch` preheaders, added late `thread_empty_branch_trampolines`
    + 1-hop `resolve_merge` diamond linearization, and added vote-counted peer
    coalescing with `fv`-first `CmpSelect` peer priority.
  - Added Goose slice-unpack/wrap folding, redundant no-op `GlobalSet` elision,
    narrow-store mask elision, nested mask folding, and `share_const_div_rem`.
  - Cut `heapsort_i32` from `49.0 µs` to **`32.29 µs`** (**`1.64×`** faster
    than Rust `-O3` at `52.92 µs`, **`1.69×`** faster than Clang `-O2` at
    `54.68 µs`, and beating Wasmtime `49.0.3` at `32.43 µs` — winning **6/6**
    kernels vs. Wasmtime at **`6.69×`** geomean, **`5.18×`** vs. V8,
    **`6.50×`** vs. Clang `-O2`, **`3.67×`** vs. Rust `-O3`) and swept all 8
    standalone Goose `suite2` workloads over Rust `-O3`.
  - On the `5.91 MiB / 4,523`-function `gdev` SIMD app: **`151.3 ms`** cold
    compile vs. Wasmtime `377.1 ms` (**`2.49×`**), **`23.2 ms`** 1-fn edit vs.
    `369.7 ms` (**`15.9×`**), **`0.034 ms`** warm `.so` load vs. `1.84 ms`
    (**`54×`**), **`8.31 ms`** warm CLI cache hit, and **`15.4%`** smaller
    (`8.03 MiB` vs. `9.49 MiB`).
- **AArch64 regalloc, layout, prologue, & full 18-export Blot ABI 8 parity (`tools/wtime-aot/src/aarch64`)**:
  - Added `A64Loc::Remat` GP constant rematerialization, 2-pass hot-fallthrough
    trace block layout with triangle-`if` diamond linearization and cold trap
    sinking, loop-depth-weighted spill eviction, ABI register hints +
    vote-counted coalescing peer hints, `Term::BranchIf` (`cbz`) and
    `Term::CmpBranch` (`b.cond` invert) fallthrough inversion, constant-zero
    NEON `movi` `MemFillConst` fast path, and zero-frame leaf prologue
    stack-check elision with prospective `frame_size` stack checking.
  - Aligned `--backend aarch64 --blot-cdylib` 1:1 with the Blot ABI 8 Library
    Protocol v1 contract (`blot_aot_abi_version() == 1`, `mem_limit_pages` in
    pages, full `HELPER_HOST_CALL` + import trampolines with `Q8..Q15`
    preservation and `ActiveCall*` callback reentry, plus all 18 exports
    including `import_name`, `call_allocate`/`reset`/`finish_invocation`,
    `mem_data`, `mem_grow`, `get_global`/`set_global`, and `active_*`).
- **CI & automated dual-arch GitHub Releases**:
  - Fixed ARM64 test compilation (`x64/tests_oracle.rs`, `x64/runtime.rs`,
    `cgen.rs`), ARM64 C backend `-mcpu=` CPU selection (avoiding Clang's
    `-march=native` rejection on AArch64), x64 `abi18` test driver pure-SysV
    assembly stubs (fixing red-zone corruption under Clang without default
    `-fstack-protector`), native ARM64 Blot ABI 8 integration harness, and
    `conformance` checkout `fetch-depth: 0` in `.github/workflows/ci.yml`
    (`fail-fast: false` on `wtime-aot` matrix).
  - Added `.github/workflows/release.yml` to build, strip, checksum
    (`SHA256SUMS.txt`), and publish both `x86_64-unknown-linux-gnu` and
    `aarch64-unknown-linux-gnu` tarballs for `wtime-aot` and `wtime-cli` on
    `v*` tags.

## [0.1.4] - 2026-11-25

Full passive & declarative bulk memory/table support (`memory.init`, `data.drop`,
`table.init`, `elem.drop`, `table.copy`, `table.grow`, `table.size`, `table.fill`,
`ref.func`, dynamic `funcref`/`externref` tables & dynamic `call_indirect`),
standalone Goose compiler OS/search sandbox imports (`env::gs_os_*`, `env::gs_find_*`,
`openat2` + `RESOLVE_BENEATH` + `O_NOFOLLOW`), Euclidean power-of-two remainder
folding & constant-trip loop unrolling, cold-compile pipeline speedups, native
ARM64 CI verification (`ubuntu-24.04-arm`), and hardened `register-executor`
admission & differential fuzzing. Core crate `#![forbid(unsafe_code)]`, zero
external production dependencies, public APIs, and `x86_64-unknown-linux-gnu`
release scope remain unchanged.

### Core interpreter (`crates/wtime-runtime`)
- **Opt-in lazy register tier (`--features register-executor`)**:
  - Raised per-function admission ceilings (`MAX_FN_INSNS = 262_144`,
    `MAX_FN_SLOTS = 32_768`) while preserving exact `u16` slot packing and
    runtime `max_total_locals` / `max_stack_height` limits, raising lazy
    admission on the 4,513-function SIMD app (`gdev`) to **99.98%**
    (`4,512 / 4,513` functions).
  - Added native fast-register lowering for `memory.init` (`0xfc08`),
    `data.drop` (`0xfc09`), `table.init` (`0xfc0c`), `elem.drop` (`0xfc0d`),
    `table.copy` (`0xfc0e`), and `table.size` (`0xfc10`) while keeping
    `size_of::<RegOp>() <= 12`.
  - Added a 60-seed deterministic differential fuzzer (`fast_register_hardened_features_differential_fuzzer`)
    covering `exception_handling` (`try_table`, `throw`, `catch`, `catch_all`),
    `multi-memory` + `memory64`, passive `memory.init`/`data.drop`, `tail_call`
    (`return_call`/`return_call_indirect`), bulk table ops (`table.size`/
    `table.init`/`elem.drop`/`table.copy`/`table.grow`/`table.fill`), and
    5,000-local functions across 5 fuel budgets verified bit-exact against `Decoded`.

### Ahead-of-time compiler (`tools/wtime-aot`, standalone tool)
- **Passive/declarative bulk memory & table ops on BOTH `--backend x64` and `--backend aarch64`**:
  - Full support for `memory.init` (`0xfc08`), `data.drop` (`0xfc09`),
    `table.init` (`0xfc0c`), `elem.drop` (`0xfc0d`), `table.copy` (`0xfc0e`),
    `table.grow` (`0xfc0f`), `table.size` (`0xfc10`), `table.fill` (`0xfc11`),
    `ref.func` (`0xd2`), `ref.null func` (`0xd0 0x70`), `funcref` block/value/global
    types, growable `funcref`/`externref` tables (`<= 131_072` slots/table,
    demand-paged `mmap` backing), and dynamic `call_indirect` /
    `return_call_indirect` / `call_indirect` inside `try_table` — with **zero
    overhead** on static modules (static `funcref` tables stay in `.rodata`
    `ci_tables`, fixed `externref` tables stay inline in `Ctx`, and unused bulk
    helpers emit 1-byte `ret` stubs).
- **Standalone self-hosting Goose compiler imports & sandbox on BOTH `--backend x64` and `--backend aarch64`**:
  - Added direct-syscall `env::gs_os_{arg_count,arg,getenv,file_exists,is_dir,
    read_file,write_file,append_file,resource_dir}` and `env::gs_find_{any,pair}`
    imports, `goose.reserve` host-to-guest allocation callbacks with re-entrancy
    guards, 256 GiB `MAP_NORESERVE` default cap for standalone `memory64`, and
    sandbox CLI flags (`--allow-files`, `--allow-env`, `--output-limit`,
    `--memory-limit-pages`, `--timing-json`, `--time-limit`, `--stack-limit-mib`,
    `--`) enforced via Linux `openat2` (`RESOLVE_BENEATH | O_NOFOLLOW`).
  - Compiles and executes the real 5.38 MiB `memory64` self-hosting Goose
    compiler (`compiler-64.wasm`) with byte-for-byte identical Wasm output on
    both `examples/sorting.goose` and self-compiling `selfhost/main.goose`
    (with `0` `<unknown>` AArch64 encodings under `llvm-objdump`).
- **Loop codegen & cold-compile pipeline**:
  - Added signed Euclidean power-of-two remainder folding (`r = v rem_s 2^k;
    (r < 0) ? r + 2^k : r` -> `v & (2^k - 1)`), zero-allocation epoch-stamped
    `bool01 & odd_mask` elision, immediate `Loc::Remat` folding in
    `emit_int_cmp_flags_reusing`, constant `Term::CmpBranch` folding, and
    bounded 2-round innermost constant-trip (`1..=4`) loop unrolling with
    escaping SSA value rewrite — cutting `suite2/life.wasm` by **>2×**
    (`6.59 ms` -> **`3.08 ms`** median / `2.47 ms` uncontended, beating Rust `-O3`)
    and raising the 6-kernel `--backend x64` geomean speedup over Wasmtime
    `49.0.3` to **`7.18×`** (**`5.36×`** vs. V8, **`6.15×`** vs. Clang `-O2`,
    **`3.70×`** vs. Rust `-O3`, beating Rust `-O3` on all 6 kernels).
  - Eliminated per-function heap allocations in `fold_euclidean_pow2_rem` and
    `unroll_small_constant_loops`, added instruction-weighted chunking for
    parallel admission, and tuned parallel validation threads — cutting cold
    compile on the 5.90 MiB / 4,513-function `gdev` app to **`123.5 ms`**
    uncontended (`263.7 ms` vs. Wasmtime `609.5 ms` = **`2.31×`** in paired
    5-round `bench.py`, **`34.2 ms`** vs. `556.4 ms` = **`16.3×`** on 1-fn edit,
    **`0.031 ms`** vs. `1.78 ms` = **`57×`** warm `.so` load, **`17.1%`** smaller).
- **Native ARM64 CI verification**:
  - Gated x86-64-only native `dlopen` oracle/fault tests on `target_arch = "x86_64"`,
    added `tools/wtime-aot/tests/aarch64_native.rs` covering native ARM64 Blot
    ABI 8 `dlopen` + standalone static `ET_EXEC` WASI/Goose/sandbox execution,
    and expanded `.github/workflows/ci.yml`'s `wtime-aot` job to the
    `[ubuntu-24.04, ubuntu-24.04-arm]` matrix with `WTIME_AOT_REQUIRE_NATIVE_TESTS=1`.

## [0.1.3] - 2026-11-25

Major Wasm 3.0 AOT feature-completeness (`wide-arithmetic`, `multi-memory`,
`exception_handling`), branchy/array & real-workload codegen (`Op::LoadScaled`,
`Op::AddScaled`, diamond load forwarding, post-inlining `const64` + constant-divisor
loop specialization), compile-pipeline acceleration, and native 256-opcode SIMD +
`relaxed_simd` + differential fuzzing in the opt-in safe-Rust register interpreter.
Core crate `#![forbid(unsafe_code)]`, zero external production dependencies, public
APIs, and `x86_64-unknown-linux-gnu` release scope remain unchanged.

### Core interpreter (`crates/wtime-runtime`)
- **Opt-in lazy register tier (`--features register-executor`)**:
  - Full native **`simd`** (all 236 fixed-width 128-bit opcodes `0xfd00..=0xfdff`)
    and **`relaxed_simd`** (all 20 opcodes `0xfd 0x100..=0xfd 0x113`) support using
    variable 1-or-2 `u64` register slots per value while preserving the 12-byte
    `RegOp` packing, exact logical `active_local_slots` and `max_stack_height`
    accounting, hot inline `v128` load/store/arith/splat/shuffle/select paths, and
    reusable zero-alloc-per-op scratch delegation for complete `256/256` parity.
  - Added full 256-opcode parity + fuel-prefix sweep tests and a deterministic
    differential fuzzer (80 random valid Wasm modules × 4 fuel budgets = 320 runs
    verified bit-exact against `Decoded`).
  - Raises lazy admission on the 4,454-function SIMD app to **99.8%** (`4,443 /
    4,454` functions in `27.9 ms`) and reaches **4.09–4.67×** over the decoded
    tier across the 4 benchmark kernels (`ecs_f64` `4.67×`, `parser_hash` `4.23×`,
    `image_filter` `4.14×`, `graph_bfs` `4.09×`).

### Ahead-of-time compiler (`tools/wtime-aot`, standalone tool)
- **Wasm 3.0 backend features on BOTH `--backend x64` and `--backend aarch64`**:
  - **`wide-arithmetic`** (`i64.add128`, `i64.sub128`, `i64.mul_wide_s`,
    `i64.mul_wide_u` — `0xfc13..=0xfc16`).
  - **`multi-memory`** (up to 64 extra memories with independent `memory32`/
    `memory64` descriptors, active data segments, `load`/`store`/`v128.load*_lane`/
    `store*_lane`, `memory.size`, `memory.grow`, `memory.fill`, and cross-memory
    `memory.copy`).
  - **`exception_handling`** (`TagSection`, `try_table` with `catch`/`catch_ref`/
    `catch_all`/`catch_all_ref`, `throw`, `throw_ref`, `exnref`) backed by a
    demand-paged 4 MiB RW exception slab with zero overhead for modules without
    tags/EH; guest-only `INTERNAL_EXN_SIGNAL (0xff)` maps to `TRAP_UNREACHABLE (1)`
    at Blot ABI 8 outer boundaries (`1..=22` unchanged) and `throw_ref(null)` traps
    with `TRAP_INDIRECT_CALL (4)` matching `TrapCode::NullReference`.
- **Branchy/array & real-workload x64 + AArch64 codegen**:
  - `Op::LoadScaled`/`Op::StoreScaled` SIB addressing, general `Op::AddScaled`
    (`lea dst, [base + idx * {2,4,8}]` on x64 and `add rd, rn, rm, lsl #k` on
    AArch64, folding `i32.wrap_i64` directly into 32-bit scaled address ops),
    diamond load forwarding, multi-exit/inductive counted-loop versioning,
    intra-block `LiveFlags`/`A64LiveFlags` reuse, and 32-byte AVX2 loop alignment.
  - Post-inlining `const64` + single-constant `Bin -> BinImm` / `Cmp -> CmpImm`
    strength reduction with LICM retry on reduced divisions, zero-clobber 5-cycle
    power-of-two signed `RemS` (`a - ((a + bias) & -(2^k))`), and bounded
    constant-divisor loop specialization inlining.
  - Cuts `heapsort_i32` from `55.76 µs` to **`43.11 µs`** — beating both
    `--backend rust (-O3)` (`52.69 µs`, **1.22×**) and `--backend c (-O2)`
    (`54.87 µs`, **1.27×**) — yields a **6.22×** 6-kernel geomean speedup over
    Wasmtime `49.0.3` (**4.83×** vs. V8, **3.55×** vs. Rust `-O3`), and speeds up
    real standalone Goose workloads (`sorting` **1.47×** to `43.89 ms`, beating
    Rust `-O3`'s `50.61 ms` by 15%; `life` **1.74×** to `6.59 ms`).
- **Compile & hot-reload pipeline (`wtime-decode`, `wtime-validate`, `tools/wtime-aot`)**:
  - Single-thread fast path `< 64 KiB` in decode/validate, work-stealing parallel
    SHA-256 Merkle chunking (64 KiB chunks in `WTX64INC-ROOT-2`), parallel non-code
    section hashing, zero-clone `pre_vidx`, lazy `compiled` / sparse overlays,
    early `DecodedModule` drop, and skipped stale sweeps on fresh caches.
  - On a **5.79 MiB, 4,480-function** SIMD application (16T): **151.2 ms** cold
    (**2.64×** faster than Wasmtime `49.0.3` at `399.8 ms`), **24.2 ms** on a
    1-function edit (**16.6×** faster than Wasmtime at `400.6 ms`), **9.97 ms**
    warm CLI cache hit, **0.031 ms** warm `.so` load (**59×** faster), and
    **17.1%** smaller artifact (`7.75 MiB` vs. `9.34 MiB`).

## [0.1.2] - 2026-11-25

Major pure-Rust AOT codegen, compile-pipeline, Wasm 3.0 backend, and opt-in
register-interpreter release across `wtime-runtime` and `tools/wtime-aot`. Core
crate `#![forbid(unsafe_code)]`, zero external production dependencies, public
APIs, and `x86_64-unknown-linux-gnu` release scope remain unchanged.

### Core interpreter (`crates/wtime-runtime`)
- **Opt-in lazy register tier (`--features register-executor`)**:
  - Contiguous dense-memory fast path for active memories `<= 16 MiB` (with
    fallible promotion and clean sparse demotion past `16 MiB`), bringing the 4
    kernel workloads to **3.92–4.61×** over the decoded tier and 8-page scatter/
    gather to **3.32×**, while lazily admitting `99.7%` of a multi-thousand-fn
    application.
  - Native O(1)-frame **`tail_call`** (`return_call`, `return_call_indirect`)
    reusing active frames in place with instruction-exact fuel parity,
    cooperative cancellation on infinite tail recursion, and clean host/fallback
    materialization, plus native **`wide-arithmetic`** (`i64.add128`,
    `i64.sub128`, `i64.mul_wide_s`, `i64.mul_wide_u`).

### Ahead-of-time compiler (`tools/wtime-aot`, standalone tool)
- **Wasm 3.0 backend features on BOTH `--backend x64` and `--backend aarch64`**:
  - Full **`relaxed_simd`** support (all 20 opcodes `0xfd 0x100..=0x113`,
    bit-exact with `wtime-runtime`).
  - Full **`tail_call`** support (`return_call`, `return_call_indirect`) with
    true O(1)-stack frame reuse (`jmp`/`b`/`br`) whenever `callee_arg_stack <=
    caller_param_stack`, overflow multi-value return-buffer forwarding, and
    clean growing-arity fallback.
- **Compile & incremental cache pipeline (`--backend x64`)**:
  - Compact `.delta` incremental sidecars (`WTX64DLT`, v1) avoiding full base
    `.bin` rewrites on small edits (`wait_inc` `4.46 ms -> 0.00 ms`, byte-exact
    `.so` output), O(1) epoch-stamped `def_stamp` in `optimize_ir`, filtered
    inlining strata, zero-alloc pair-lookup SCCs, and `Stage2Scratch` capacity
    capping after LPT giant functions.
  - On a **5.72 MiB, 4,449-function** SIMD application (16T): **134.0 ms** cold
    (**2.77×** faster than Wasmtime `49.0.3` at `371.6 ms`), **24.4 ms** on a
    1-function edit (**14.0×** faster than Wasmtime at `342.2 ms`), **8.39 ms**
    warm CLI cache hit, **0.030 ms** warm `.so` load (**61×** faster), and
    **16.2%** smaller artifact (`7.74 MiB` vs `9.23 MiB`).
- **Peak x64 & AArch64 codegen (strictly IEEE-754 bit-exact, zero FMA)**:
  - Sparse equality-filtered counted-loop narrowing, AVX2 3-tap blur + `f64x4`
    SLP, hoisted/deduplicated magic-constant loop division, bit-exact 2×-unrolled
    AVX2/SSE2/NEON `F64AxpyLoop` auto-vectorization (`matmul_f64` **40.62 µs**,
    **3.42×** faster than Wasmtime and **1.90×** faster than Rust `-O3`),
    backward cold-trap block sinking, and 1-branch wrap-proof `memory64` bounds
    checks.
  - `--backend aarch64` parity: multi-core builds, `a64-inc` incremental cache,
    standalone guard-page BCE + Ryū/WASI parity, `val_upper32_zero` redundant-
    `uxtw` elision, shifted-`ADD`/`SUB` small-constant multiply strength
    reduction, and cold-block sinking.
- **Expanded benchmarks**: added `matmul_f64` and `heapsort_i32` fixtures to
  the 5-engine suite (`tools/wtime-aot/bench.py`, **6.25×** 6-kernel geomean
  vs. Wasmtime `49.0.3`) and regenerated all SVG charts.

## [0.1.1] - 2026-11-24

Backwards-compatible performance and AOT-capability release across the safe-Rust
interpreter (`wtime-runtime`) and standalone AOT compiler (`tools/wtime-aot`).
Core crate public APIs, feature profiles, and the verified `x86_64-unknown-linux-gnu`
core target scope remain unchanged from `0.1.0`.

### Core interpreter (`crates/wtime-runtime`)
- **Opt-in lazy untyped-`u64` register tier (`--features register-executor`)**:
  remains disabled by default and preserves bit-exact Wasm semantics,
  deterministic source-level fuel, and cooperative cancellation while speeding
  up representative kernels by **1.82–4.07×** (`graph_bfs` `2.89×`,
  `parser_hash` `4.07×`, `image_filter` `1.82×`, `ecs_f64` `3.49×`) and lazily
  admitting `83.5%` of functions in a 5,030-fn application in `32 ms`.
- **Default `Decoded` tier fast paths**: fast `f32`/`f64`/16-bit memory paths
  and coalesced straight-line float execution while keeping stack frames compact
  under constrained `RLIMIT_AS` allocation-failure recovery tests.

### Ahead-of-time compiler (`tools/wtime-aot`, standalone tool)
- **`--backend x64` reach**: standalone static Linux x86-64 `ET_EXEC` output
  (zero `libc`/`DT_NEEDED`), `memory64`, and all 236 fixed-width 128-bit Wasm
  SIMD opcodes (`0xfd00..=0xfdff`).
- **`--backend x64` compilation & incremental cache**: dense tables, `FxHash`,
  parallel dependency-stratum inlining, and overlapped zero-copy `x64-inc-v7`
  incremental cache — bringing a 5,034-function (`3.90 MiB`) module to **152 ms**
  cold (**2.04×** faster than Wasmtime `49.0.3`), **61.5 ms** on a 1-function
  edit (**4.96×** faster), and **0.027 ms** warm `.so` load (**80×** faster),
  with tiny kernels compiling in **1.39–1.70 ms**.
- **`--backend x64` peak codegen (bit-exact IEEE-754)**: loop rotation, hot
  layout/align16, loop bounds-check elimination, `MemCopyConst` forwarding,
  boundary-clamp loop peeling, SSE2 `psadbw` byte-sum vectorization, `f64x2`
  SLP vectorization, and flag-preserving backedge moves — reaching a **2.35×**
  4-kernel geometric-mean speedup over Wasmtime `49.0.3` (edging out `--backend
  rust -O3` at **2.31×**).
- **`--backend aarch64`**: new pure-Rust (`#![forbid(unsafe_code)]`) ARMv8-A
  AOT backend emitting Linux AArch64 ELF64 Blot ABI 8 `.so` shared libraries
  and static `ET_EXEC` binaries with zero external compilers or cross-toolchains.

### Documentation & Benchmarks
- Redesigned [README.md](README.md) with architecture and mode trade-off
  visuals, refreshed [docs/benchmarks.md](docs/benchmarks.md), and regenerated
  all comparison charts under `tools/wtime-aot/charts/`.

## [0.1.0] - 2026-11-23

Initial `0.1.0` release of the safe-Rust WebAssembly core interpreter (`wtime-types`,
`wtime-decode`, `wtime-validate`, `wtime-runtime`, `wtime-cli`) and companion
ahead-of-time compiler tooling (`tools/wtime-aot`).

### Core interpreter (`crates/*`)
- **Zero-dependency safe Rust (`#![forbid(unsafe_code)]`)** across all four core
  libraries and `wtime-cli` (verified by `tools/checks/dependency_budget.py`).
- **Pinned WebAssembly Core 3.0 + Phase 3–5 scope**: explicit feature profiles
  (`mvp`, `stable-core`, `all-phase3-core`), non-moving mark/sweep GC, exception
  handling, threads/atomics with portable SC coordinator, stack-switching
  continuations, memory64, multi-memory, fixed-width and relaxed SIMD, wide
  arithmetic, custom page sizes, compact import sections, and specified custom
  descriptors.
- **Explicit resource safety**: bounded decoding/validation, fallible allocation
  checks for linear memories and guest-defined tables (verified under a 128 MiB
  `RLIMIT_AS` worker), explicit heap guest frames, source-level fuel metering,
  cancellation, and generation-checked handles.
- **Public API & CLI**: complete `rustdoc` coverage (`#![warn(missing_docs)]`)
  on all four core library crates, metadata-only `Module::exports`, `ExternalKind`
  re-export from `wtime-runtime`, and hardened `wtime-cli` with `--version`/`-V`,
  `-h`/`--help`, `--` separator, bounded file reads, and distinct documented exit
  codes (`0`–`5`).
- **Supported release target for `0.1.0`**: `x86_64-unknown-linux-gnu` (native
  AArch64 release verification is planned for a follow-up release).

### Ahead-of-time compiler (`tools/wtime-aot`, standalone tool)
- **`--backend rust`**: translates admitted Wasm modules into safe-Rust crates
  (`#![forbid(unsafe_code)]` for all generated Wasm code and `wtime-aot-rt`),
  supporting standalone Goose binaries and `--blot-cdylib` shared libraries with
  content-addressed caching, Rust 1.99.0 float-division NaN shielding, MXCSR
  isolation, and calling-thread stack checks.
- **`--backend c`**: sharded C99/Clang + `ld.lld` Blot ABI 8 `.so` compiler with
  per-shard SHA-256-verified caching (`c-obj/`), `-fcf-protection=return` CET
  shadow-stack hardening, calling-thread stack guards, MXCSR isolation, and exact
  byte-length import tables.
- **`--backend x64`**: self-contained pure-Rust (`#![forbid(unsafe_code)]`) Linux
  x86-64 SysV LP64 native Blot ABI 8 `.so` compiler with SSA optimization,
  register allocation, ELF64 emission, mandatory IR/regalloc verification by
  default, dedicated `mmap` guest stack with guard page, CPUID + `rdsspq` CET
  shadow-stack guard, and zero `libc`/`DT_NEEDED` dependencies.
