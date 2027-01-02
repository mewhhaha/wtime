# CLI, Source Layout, & Development (Goose)

Detailed reference for building, running, and testing the pure-Goose rewrite of `wtime`.

---

## Source Layout (`src/`)

All `wtime` libraries and tools are organized under `src/` with dotted Goose imports:

| Path | Namespace | Role |
| --- | --- | --- |
| `src/types/{error,features,types}.goose` | `wtype` | Value/heap/composite types, `FeatureSet`, `ResourceLimits`, fixed-size `Error` |
| `src/decode/{reader,module,decoder}.goose` | `wdec` | Bounded LEB128/UTF-8 decoder, flat-arena `Module`, branch-hint inspection |
| `src/validate/{subtype,validator,streaming}.goose` | `wval` | Recursive type group subtyping, constant expression checks, polymorphic body validator |
| `src/runtime/{numeric,v128,store,engine,canonical,host,gc,externals,rollback,exec,fast}.goose` | `wrt` | Exact IEEE-754 & wide arithmetic, 236+20 software SIMD, flat or sparse memory, GC, exceptions, continuations, stack and register interpreters |
| `src/aot/{elf,x64_asm,x64_codegen,x64_loops,x64_scalar,a64_codegen,c_codegen}.goose` | `waot` | Direct x86-64 & AArch64 ELF64 (`ET_EXEC` + `ET_DYN` ABI 8) compilers, plus a C99 source generator |
| `src/wasi/preview1.goose` | `wwasi` | WASI Preview 1 host functions |
| `src/goose_host/host.goose` | `wgoose` | Goose-to-Wasm host imports (`goose.*`, `env.gs_os_*`, timing JSON) |
| `src/conformance/{sexpr,wat,wast}.goose` | `wconf` | S-expression parser, WAT->Wasm encoder, `.wast` runner with `spectest` host |
| `src/component/{wit,binary}.goose` | `wcomp` | WIT parser, Component Model binary decoder (`0x0d`), Canonical ABI layout helpers |
| `src/bindgen/` | `wbind` | WIT-to-Goose code generator |
| `src/wtime_*.goose` | (entrypoints) | `wtime-cli`, `wtime-aot`, `wtime-wasi`, `wtime-wasi-run`, `wtime-goose`, `wtime-conformance`, `wtime-probe`, `wtime-run`, `wtime-bindgen`, `wtime-c-api` |

---

## Build & Verification

CI uses `goosew` v2026.6-31 and the [v0.18.56 x86-64 Linux compiler](https://github.com/mewhhaha/wtime/releases/tag/v0.18.56). The [workflow](../.github/workflows/ci.yml) pins both archive checksums. Set `GOOSEW` and `WTIME_AOT_BIN` to the respective executables or put both on `PATH`.

```sh
# 1. Type-check all Goose entrypoints
python3 -B scripts/build.py --check-only

# 2. Build all native binaries via goosew + previous wtime-aot
python3 -B scripts/build.py

# 3. Run the full test suite
python3 -B scripts/test.py
```

Raw sandboxed ELF64 binaries live at `build/<tool>.elf` (invoked with `--allow-files DIR -- ...`). Convenience launchers live at `build/<tool>`. On Linux x64, `--target wtime-run` also builds Goose `wtime-aot` using the previous compiler. The [build script](../scripts/build.py) retains the bootstrap executable at `build/wtime-run.elf` and uses the new compiler for `build/wtime-run.host.elf`. The latter runs through the normal `build/wtime-run` launcher. This additional compilation supplies the standard stream imports missing from the previous compiler. It adds a second Wasm and native artifact and requires a Linux x64 build host. Other platforms use the bootstrap executable.

The direct bootstrap has no socket or shutdown signal imports. Its [serve entrypoint](../src/wasi/serve_command.goose) reports the existing signal setup failure without linking the unreachable server. The [Linux host](../src/wasi/linux/serve_command.goose) and [desktop hosts](../src/wasi/tool/serve_command.goose) install shutdown handlers before starting their listeners. Both use the requested optimization level. On the stream changes, `goosew` v2026.6-2 produced 1,001,838 parameter and result slots across functions and direct calls with the previous layout at `-O1`. The previous x64 compiler limits this to 1,000,000. The separate entrypoints and signature diagnostics brought the direct module to 928,401 slots at `-O2`. Sharing the polling helper in the async harness reduced its direct build from 1,025,075 to 921,996 slots at the same optimization level.

### Windows and Mac command-line tools

On Linux x64, run `python3 -B scripts/build.py --windows` to cross-compile
`wtime-cli.exe`, `wtime-probe.exe`, `wtime-wasi.exe`, `wtime-conformance.exe`,
`wtime-bindgen.exe`, `wtime-aot.exe`, `wtime-run.exe`, `wtime-wasi-run.exe` and
`wtime-component.exe`. Select one with `--target wtime-cli`, for example.
The [private linker](../src/tool_link.goose) is built by goosew and the
previous x64 wtime-aot. It links the [Windows host](../src/aot/windows.goose)
and the tool's Wasm into a PE32+ console executable. Only Windows system
DLLs are imported. Keep the matching `wtime-conformance.exe.json` next to
the executable for source revision and hash reporting.

Cross-compile on Linux x64 and link on a Mac at the same source revision.
Each full build produces ten tool objects and one C library object (`*.macos.o`). Copy them to the Mac's
`build/` directory before running the link command.

| Mac | Linux build command | Mac link command |
| --- | --- | --- |
| Intel | `python3 -B scripts/build.py --macos-objects` | `python3 -B scripts/link_macos.py build` |
| Apple Silicon | `python3 -B scripts/build.py --macos-objects --backend aarch64` | `python3 -B scripts/link_macos.py build --arch arm64` |

Both [Intel](../src/aot/macos.goose) and [ARM64](../src/aot/macos_arm.goose)
tools use the [Mach-O object writer](../src/aot/mach_object.goose).
The system linker resolves calls to libSystem. On Linux, supply
`--sdk` to the link command to use ld64.lld for cross-linking.

The additional Mac tool, `wtime-goose`, runs trusted Goose programs with the
caller's environment and file access. The private Mac linker also supplies
the environment to the compiler driver for toolchain lookup. This does
not grant guest programs access to the caller's environment. Windows builds omit the direct host.

Desktop `wtime-bindgen` accepts a WIT file or package tree. The AOT driver can generate C library sources and build them using the host C compiler. Run `python3 -B scripts/check_desktop_aot.py --aot PATH` to test library growth and readback.

The desktop WASI socket hosts translate the common IPv4 and IPv6 records
at the system call boundary. Windows uses Winsock and converts WSAPoll
events back to the same poll records used on Mac and Linux. Mac sockets
are nonblocking, close on exec and suppress SIGPIPE on individual sockets.
The Preview 2 and Preview 3 components run with explicit loopback access
and also exercise denied calls. To repeat these checks, add
`--target wtime-network-2 --target wtime-network-3` to a separate desktop
build. Link the objects on Mac and run
`python3 -B scripts/check_desktop_network.py <output-directory>`.
The Windows comparison under Wine accepts `--wine`.

After checking the network grant, the desktop resolver starts a Winsock
`GetAddrInfoExW` request with an event on Windows or a
`DNSServiceGetAddrInfo` request with a pollable socket on Mac. Each
outstanding lookup owns its result storage. Cancellation retires that
lookup and leaves other requests active. The network check exercises
the system resolver with a local name, keeps one lookup alive across
four cancellations, and uses a separate local DNS server for delayed
and concurrent replies. It needs no public DNS service.

The optional desktop HTTPS host uses the [same certificate policy](#optional-system-tls-on-linux)
as Linux. The build flag applies only to the trusted runner and its explicit
test programs. On Windows the target machine needs OpenSSL 3 in
`C:\Program Files\OpenSSL-Win64\bin` or the absolute local directory
specified at build time with `--windows-openssl`. The loader resolves a
fixed list of functions from `libcrypto-3-x64.dll` and `libssl-3-x64.dll`.
If the first library cannot load, it tries `libcrypto-3.dll` and
`libssl-3.dll` together in that same directory. The Windows CI job tests this default path and installs the second pair
from Python 3.12 if the provider directory is absent.
It limits [dependency searches](https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-loadlibraryexw)
to that directory and System32. The Mac link step takes an installation
prefix containing `lib/libssl.3.dylib` and `lib/libcrypto.3.dylib`.

```sh
python3 -B scripts/build.py --target wtime-run --system-tls --windows --out-dir build/win-tls
python3 -B scripts/build.py --target wtime-run --system-tls --macos-objects --out-dir build/mac-tls
# On an Intel Mac. For Apple Silicon build with --backend aarch64 and link with --arch arm64.
python3 -B scripts/link_macos.py build/mac-tls --system-tls "$(brew --prefix openssl@3)"
```

Include `LICENSE.roots` when distributing the HTTPS host. To repeat the
desktop comparisons, add `--target wtime-tls-policy --target wtime-tls-p2
--target wtime-tls-p3` to the build. Link all Mac objects, then run
`python -B scripts/check_tls.py --desktop-clients --desktop-server --runner GOOSE_RUN` on the target with
the OpenSSL 3 command on PATH. This checks SNI, IP certificates, ALPN,
error diagnostics, permitted names on a test trust anchor, deadlines,
connection reuse and HTTP/1.1 and HTTP/2 from both component previews.
The server cases hold a handshake open, check access logs, multiplex 16
streams, checksum a 256 KiB upload, check trailers and aborted transfers,
and exercise shutdown and shared admission with two listeners.

Both desktop builds also include `wtime-wasi-run` and `wtime-run`.
Their private host maps native Store ABI 5 code and provides the import
callbacks, memory growth, guest stack switching, exception handling,
fuel and timer operations used by commands. Windows reserves inaccessible
address space and commits guest memory on growth. The tool's own
Wasm64 heap has large gaps between allocation regions. The Windows
launcher commits 64 KiB on first read or write inside the grown extent
of that heap. The exception handler ignores execution faults and
addresses outside that extent, including every guest mapping.
On Apple Silicon the linker
flushes the instruction cache before entering newly mapped code.
Commands read precompiled input only with `--allow-precompiled`. Component
bundles must match the target, profile and a recognized compiler identity.

The command cache uses the OS and architecture of the local Store,
the compiler sources, profile and input bytes. On macOS the host
publishes read-only files under an owner-only directory. On Windows
the host opens each directory component relative to the parent handle,
rejects reparse points, and checks the owner and protected access list.
A shared directory owned by the caller gets a separate private
subdirectory. Existing files in the shared parent are never adopted.
Run `scripts/check_store_cache.py --commands-only GOOSE_RUN`
to compare cold and warm runs, repair and file diagnostics. The
Linux x64 protection key policy does not apply to desktop hosts.

#### Desktop HTTP workers

`wtime-run serve` supports plain HTTP in the default build. TLS needs
`--system-tls` at build time and a certificate and key at startup.
The listener owns the TLS connection. The [worker protocol](../src/wasi/http_job.goose)
passes parsed requests and framing state over private channels. A worker
restarts the same executable with the original options and verifies
the component digest before dispatch. Keep the executable, component,
mounts, keys and other inputs stable for the lifetime of the server.
Restarting a process and preparing the component for each request adds
latency. Each handler has its own Store and private guest standard streams.

[macOS](../src/wasi/darwin/http_platform.goose) uses `posix_spawn`,
socket pairs and a kqueue for SIGINT and SIGTERM. The listener saves and
restores the previous signal dispositions, including on installation failure.
[Windows](../src/wasi/windows/http_platform.goose) uses a child process
in a job object, an explicit handle list and Winsock socket duplication.
When several listener processes share one socket, only one at a time
can recheck readiness and call `accept`. Each listener receives a private
handle to the same semaphore and releases it before handling the client.
Other workers continue processing control messages and existing connections.
Ctrl+C and Ctrl+Break signal a manual-reset event. Console close and system
shutdown also wait up to four seconds for active handlers to drain. The two
event handles live until process exit so a pending callback can finish.

A coordinator
accounts for instance and memory reservations across listeners and
HTTP/2 connections and reclaims outstanding reservations on disconnect.
These workers run with the host's OS privileges. Use separate OS isolation
for mutually untrusted tenants.

On both platforms `wtime-wasi` interprets Preview 1 commands. Pass
`--dir HOST[::GUEST]` or `--ro-dir HOST[::GUEST]` for writable or read-only
directory mounts. The [path walker](../src/wasi/tool/command_platform.goose)
retains ancestor handles during traversal. Relative links can name an
ancestor inside the mount. Each host opens one path component at a time
relative to the current directory handle. Windows uses
[NtCreateFile](https://learn.microsoft.com/en-us/windows/win32/api/winternl/nf-winternl-ntcreatefile)
and [NtQueryDirectoryFile](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/nf-ntifs-ntquerydirectoryfile).
The [Mac adapter](../src/wasi/darwin/file_platform.goose) uses libSystem
and the Darwin [directory entry layout](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/dirent.h).
Those imports belong to the private tool linker.

The comparison checks guest results and the resulting files for positional
I/O, timestamps, Unicode names, read-only grants, directory listing,
renames, relative symlinks, loops, hard links and parent traversal.
The flags guest checks that rejected changes preserve the prior flags.
Windows and Mac reject RSYNC before creating a file. Windows also rejects
clearing SYNC and DSYNC together on a handle opened with write-through.
The comparison also checks clocks, random bytes, Unicode arguments, binary pipes, EOF
and exit status. Prepare the guests with WABT and run on the target OS.

```sh
for guest in clock random io files links flags; do
    wat2wasm "tests/fixtures/native-wasi/$guest.wat" -o "build/wasi-$guest.wasm"
done

python3 -B scripts/check_native_wasi.py build/wtime-wasi build
```

## Locked conformance suites

The suite runner verifies the input hashes against [the corpus lock](architecture/corpus-lock.json). Each WAST file runs in a separate process with its own deadline. CI also executes each full suite in a single process to verify report generation, metadata, command selection and aggregate results.

```sh
for suite in mvp core3 phase3 interactions; do
  python3 -B scripts/conformance.py --suite "$suite" --fetch --timeout 120 --jobs 3
done
python3 -B scripts/check_corpus_counts.py
python3 -B scripts/check_reports.py --locked --jobs 3
```

The [per-file baseline](../tests/fixtures/conformance/counts.json) pins both assertion counts and compatibility counts. MVP has 18,480 assertions, Core 3 has 62,968, Phase 3 has 64,297 and interactions has 15. The files shared by Core 3 and Phase 3 still run in both profiles.

The script runner interleaves worker invocations in 2,048-instruction slices. Each worker has its own names, registrations, operand stack and fuel. Workers share memory through explicitly exported shared memories. A matching atomic wait parks the invocation until notification or timeout. Each worker has a 30-second watchdog. Cancellation runs at scheduler boundaries, including while a worker is parked. This tests a deterministic schedule. Native parallel execution, cancellation during a module start function and races under other schedules need separate coverage. The script runner uses the descriptor fixture’s empty `collect` function. The separate embedding test binds the same module to the Goose collector and forces collection while the guest is suspended.

### Conformance reports

`scripts/check_reports.py` replays 128 focused cases and 25 original WAST inputs. It compares process status, both output streams and portable report fields. The binary hash and source manifest come from the current build. On macOS and Windows, `scripts/check_native_tools.py` checks the native probe, encoder, component inspector, 25 reports and the locked suites.

### Probe and feature profiles

`python3 -B scripts/check_probe.py` verifies the canonical response hashes. Run `python3 -B tools/checks/differential.py --target build/wtime-probe --output build/differential` for generated execution vectors.

## Regression fixtures

The [fixture guide](../tests/fixtures/README.md) describes the recorded inputs and expectations. Run the three independent runtime groups on Linux x64 with the bootstrap tools on `PATH`.

```sh
python3 -B scripts/check_runtime.py execution
python3 -B scripts/check_runtime.py memory
python3 -B scripts/check_runtime.py tiers
```

The public CLI tests compare 268 command results. The direct host tests cover a further 39 commands and 140 import cases. The WAT tests compare 436 encodings and rejections. `scripts/check_aot_matrix.py` verifies native execution against 62 sequences with 1,508 calls. CI runs native compiler checks on both x64 and ARM64.

### Installing the Linux tools

After a Linux x64 build, create an archive or install the compiler alone with

```sh
python3 -B scripts/package_aot.py dist/wtime-aot-linux-x64.tar.gz
python3 -B scripts/package_aot.py --compiler build/wtime-aot.host.elf dist/bin/wtime-aot
python3 -B scripts/package_aot.py --tool build/wtime-run.host.elf dist/bin/wtime-run
```

The [Goose release linker](../src/linux_release.goose) runs on Linux x64 and
accepts x64 and ARM64 images from the Goose compiler. It preserves the tool's
existing mappings and adds a read-only executable segment for the entry code.
Use it only for the trusted host tools built here. The runner receives the
same host arguments as the build-tree launcher. The Linux x64 CLI already has
its own entry code and can be copied directly.

On Linux x64 the installed compiler handles direct compilation in process.
It checks a regular file's size before allocating, caps reads on the same
descriptor, and publishes completed native images by renaming a temporary
file in the destination directory. CPU selection for `--target-cpu native`
uses CPUID and OS vector state. These operations are private to the host.

The Linux x64 compiler reserves **1 TiB of virtual address space** at startup
(16,777,216 Wasm pages of 64 KiB, both initial and maximum). This is the
compiler's own memory, independent of the output backend and guest stack size.
Its instruction budget is 40 million. The CLI and other compiler packages
retain the 10 million default. The bootstrap uses a 64 GiB maximum.

The sparse mapping consumes physical memory as pages are touched. A process
needs room for a contiguous mapping plus guards, code, stacks and other
mappings. A [virtual memory limit](https://man7.org/linux/man-pages/man2/getrlimit.2.html)
of exactly 1 TiB is already too small. Linux [strict overcommit](https://docs.kernel.org/mm/overcommit-accounting.html)
ignores `MAP_NORESERVE` and can refuse the writable mapping even with no
address-space limit. Either failure can surface as `Trap: out of bounds`
before the compiler reads the input. Check `ulimit -v` and
`cat /proc/sys/vm/overcommit_memory` on the build host. Reducing `--jobs`
does not reduce the initial reservation.

To compare startup with and without a 512 GiB address-space cap on Linux,
run the following after building. The second command should fail before
reading the same small input. The cap applies only to that child process.

```sh
input=tests/fixtures/aot/heapsort_i32.wasm
build/wtime-aot "$input" --backend x64 --cdylib -o build/heap.so
prlimit --as=549755813888 -- build/wtime-aot "$input" --backend x64 --cdylib -o build/heap-limited.so
```

### AOT options and entry points

`wtime-aot MODULE -o FILE` emits an executable for the selected Linux build architecture, or for macOS when it runs on Apple silicon. Supply a start section or an exported `_start`. Use `--backend x64`, `--backend aarch64` or `--backend aarch64-macos` for an explicit target. Add `--cdylib` for [ABI 8](wtime-aot/x64-abi.md) library output. `--backend c` requires `--cdylib` and writes a source directory. Use `build` and `--cache` to compile and reuse the library.

#### Executables for Apple silicon

This target is experimental. `--backend aarch64-macos` runs on every platform that ships `wtime-aot` and
produces the same file on each. The [Mach-O writer](../src/aot/macho.goose)
adds the ad-hoc signature that Apple silicon requires, so neither Xcode nor
`codesign` is needed. The program needs macOS 12 or later. macOS quarantines
downloaded files, so notarize a program before distributing it through a browser.

```sh
build/wtime-aot build/hello.wasm --backend aarch64-macos -o build/hello
```

Code generation is shared with Linux ARM64. A [host layer](../src/aot/macos_program.goose)
turns each Linux system call into a libSystem call. Programs accept the same
imports and options, including `--allow-files DIR` and `--allow-env NAME`.
macOS lacks an equivalent of `RESOLVE_BENEATH` on its older releases. The
[file helper](../src/aot/support/darwin_grants.goose) expands symbolic links
itself and opens the result with `O_NOFOLLOW_ANY`, so links can't lead out of
a granted directory. `--cdylib`, `--compress` and `--debug-info` are not
available for this target. Use `--backend c --cdylib` for libraries.

The [host service check](../scripts/check_standalone_host.py) runs one program
and a set of traps natively on a Mac. It also accepts
`--backend aarch64 --qemu qemu-aarch64` on Linux and expects the same output.
QEMU must support `openat2`, as version 10 does.

For numeric host imports such as Goosew memory64 buffers, use [typed x64 callbacks](wtime-aot/x64-abi.md#typed-host-callbacks-on-linux-x64) with `--backend x64 --cdylib --typed-callbacks`.

On x64 with AVX2, the [byte loop optimizer](../src/aot/x64_byte_loops.goose)
can sum bytes or count matches for a constant byte in groups of 32.
It recognizes loops that test the limit after each byte and Clang's
four-byte unrolling. The four loads must cover adjacent bytes exactly once,
and the loop must reach its limit in steps of four. The compiler leaves
the final iteration to the original loop so the exit test still runs on
exact vector multiples. The [loop tests](../scripts/check_x64_loops.py)
compare native and generic builds at vector boundaries and on traps.

The [range pass](../src/aot/x64_range.goose) copies an innermost loop that
counts up to a fixed bound and moves its index checks in front of the copy.
The original loop follows it and runs when those checks fail, so a trap
still comes after the same writes. Memory accesses keep their own checks.
Modules over 256 KB get this pass and the [folding pass](../src/aot/x64_fold.goose)
only in functions of up to 1,500 instructions and in those that go through the
optimizing generator, to keep compile times low.
The [range tests](../scripts/check_x64_range_loops.py) run random loops
with bounds at their edges against a build without the pass.

The [lane pass](../src/aot/x64_lanes.goose) turns 64-bit loads into half a
vector, and stores of single 32- and 64-bit lanes, into lane loads and stores. The
[vector tests](../scripts/check_x64_vectors.py) compare random vector programs,
including those that trap, with the C backend at each CPU level.

In standalone x64 executables, in x64 libraries with `--guard-pages` and in those from modules of 64 KiB and
more, with one memory that is not imported, a function first becomes a
[graph of blocks and values](../src/aot/x64_ssa.goose) where each value is computed once. To keep compile
times low, executables use this generator only for functions with a loop and for long ones without calls. With
`--whole-program` it also takes the functions that a loop calls, and with `--optimize`
all of them. Equal computations, repeated loads and
decided branches disappear while it is built. So do memory checks and branches that
the [bounds of values](../src/aot/x64_ssa_bounds.goose) decide, among them those of loop counters.
Copies of up to 64 bytes (128 with AVX) and fills with zero of up to 128 bytes happen in place.
They only use XMM12 to XMM15, because programs that erase secrets rely on that.
Loads [move to the branch](../src/aot/x64_ssa_sink.goose) that needs them, where another access shows that they cannot trap,
and loads of the same fields from two places become loads from one address. The parts of [long sums](../src/aot/x64_ssa_sums.goose)
are added in the order in which they are known, which shortens the chains that hash functions wait for. Goose
passes the start and the length of an array in one vector. The [views pass](../src/aot/x64_ssa_views.goose) keeps
the two as numbers, also through loops, and the [signature tests](../scripts/check_x64_signatures.py) compare random
functions with many such parameters and results. A choice between two numbers by a mask of only zeros or only ones
becomes a conditional move, never a branch, and a borrow between two parts of a long number goes through the carry flag. A [linear scan](../src/aot/x64_ssa_alloc.goose)
then gives the values registers. It splits a value's lifetime around calls,
and reloads it only where that is needed. A value that a loop rarely reads leaves
its register before the loop. The [last part](../src/aot/x64_ssa_emit.goose)
writes the instructions, with the blocks in an order that needs few jumps on
the frequent ways. The frequencies are estimates, or [counts of a run](../src/aot/x64_counts.goose),
which instructions carry with them while functions are inlined and rewritten. If a function can return without a call, it saves
registers only on the paths that need them. Both generators share one register convention, so
each can call functions of the other. In libraries from modules of 64 KiB and more, `x64_pick_called` estimates from
the calls in the module how often each function runs. The busiest for their size go through this generator,
until `CALLED_SHARE` percent of the code or `CALLED_BYTES` are used up, and then those with the busiest loops.
Without `--guard-pages` each access first compares its end with the length of memory. One comparison serves
several accesses of the same address, if nothing happens between them that could be seen from outside.
Functions whose loops the other generator turns into vector code with R13 and R14 (`x64_replaces_more`) stay with it
and get both registers at their entry (`x64_hold_registers`).
In executables from modules of more than 256 KiB, `x64_pick_busy` picks the functions whose loops have the
most code for each call in them, until `BUSY_BLOCKS` is used up, so that the time this takes does not grow with
the module. Calls that end in `unreachable`, as after a failed check, do not count. The other generator also keeps the functions
with a loop that it replaces by vector code or skips. The [random tests](../scripts/check_x64_optimize.py)
compare its programs, including those that trap, with `--opt-size` builds, and its libraries
with the C backend. The [operation tests](../scripts/check_x64_operations.py) run every scalar
and vector operation on many operands, at each CPU level.
The [table tests](../scripts/check_x64_table_changes.py) call through tables that instructions,
segments and the host change, and compare with a model of the table.

To rerun one random optimizer failure, use the family and seed in the diagnostic.
For example, `python3 -B scripts/check_x64_optimize.py --replay module --first 3`
runs that module with its size reference, optimized variants and count profiles.
Use `program` for a checked program or `library` for a C comparison. Preserve
`--functions` if you changed it. Add `--keep failure.wat` to save a mismatch.
Replay skips unrelated families and fixed library cases. Run the script without
arguments for the full qualification used by CI.

The x64 compiler emits repeated stores for long runs of identical eight-byte
words in active data segments and repeated references in element segments.
It checks each segment before writing and preserves initialization order,
including zero runs that overwrite earlier data. Large `br_table` switches
use direct comparisons when at most 16 exceptions or ranges suffice.

For overlapping copies that shift data to higher addresses, the x64
backend loads each 16-byte block before writing it and works from the end
toward the start. The same loop handles memory, table and array copies.
Any remaining bytes at the start stay within the checked range.

For a smaller standalone Linux x64 executable, add `--compress` to a direct
compile. For example, run `build/wtime-aot build/hello.wasm --backend x64 --compress -o build/hello`.
The compiler packs native code and read-only data with LZMA. Each launch
unpacks them in memory before entering the program, so compilation and
startup take longer and peak memory can rise. Keep compression off for tools
that run frequently, including the compiler itself.

`--opt-size` selects smaller instructions and can be used alone or with
`--compress`. The compiler tries compression for at least 8 KiB of code or
1.5–64 KiB of combined code and constants. It keeps the ordinary executable
if that file is as small or smaller, including page padding and constants
packed in the header. Cached builds, shared libraries, debug info, profile generation
and profile use do not support compression.

#### Options for large trusted programs

These options apply to a direct compile of a standalone Linux x64 executable.

- `--whole-program` compiles the module as one unit instead of splitting it
  between compiler jobs. Calls between any two functions can then be inlined
  or use the private register convention. Compilation uses one core.
- `--unsafe-no-memory-checks` omits the bounds checks of memory64 loads,
  stores and small copies. The compiler may also drop unused loads. An access
  outside the module's memory then crashes, or silently reads or writes other
  data. Use it only for a module you built and tested yourself, such as
  one from `goosew`. It rejects libraries and `--spectre-mitigations`.
- `--optimize` compiles every function it can with the optimizing code generator, and
  requires the two options above. It handles functions whose parameters and
  results are numbers, and leaves the others to the usual one. Compilation
  takes up to twice as long. It also inlines functions of up to 70
  instructions wherever they are called.
- `--count-blocks PATH` and `--block-counts PATH` let `--optimize` learn from a
  run. A program built with the first adds to the counters in the file at PATH
  whenever it enters a block of code. The compiler makes that file, and several
  runs and their child processes add up. Both x64 generators count blocks
  when the compiler can build the control-flow graph for a function. Functions
  without such a graph have no counts. The stack generator skips loop
  replacement and branch folding while counting, so use a separate executable
  to measure time. A build of the same module
  with the second then inlines larger functions at the calls that run often,
  keeps their values in registers, and gives a way through several branches a
  copy of them when it decides them. Code that hardly ran goes behind all
  functions, and only the part of the code that ran gets huge pages. So count
  a run that looks like the real work. A translated TypeScript compiler needs 20% fewer instructions with the
  counts of a run on another project. Its build takes twice as long. Instead of
  `--optimize` and what it requires, a library made with `--cdylib` can have
  `--guard-pages` and `--whole-program`. It keeps its checks. The library maps
  the file with the counters at a fixed address, 0x60000000.

  ```sh
  OPTIONS="--backend x64 --whole-program --unsafe-no-memory-checks --optimize"
  build/wtime-aot app.wasm $OPTIONS --count-blocks $PWD/app.counts -o app-counting
  ./app-counting
  build/wtime-aot app.wasm $OPTIONS --block-counts app.counts -o app
  ```
- `--huge-pages` asks Linux for 2 MiB pages for linear memory and for the
  program's own code. It helps programs that touch hundreds of megabytes or
  run several megabytes of code. Resident memory grows, by about 10–35% for
  one large translated program.
- `--function-map` writes `FILE.map` with one line per Wasm function: its
  address in hexadecimal and its function index. In a library made with
  `--cdylib`, the addresses count from where it is loaded. Look up the index in the
  module's name section (`goosew --wasm-names`) when reading a sampling
  profile.

```sh
build/wtime-conformance encode tests/fixtures/cli/add.wat -o build/add.wasm
build/wtime-aot build/add.wasm --backend c --cdylib -o build/add-source
build/wtime-aot build build/add.wasm --backend c --cdylib --cache build/cache
```

### C linking and embedding

The C API uses the same [public header](../include/wtime.h) for shared and
static linking. Add `--target wtime-c-api` to build just the embedding outputs.
Start from Linux x64 with goosew and the previous x64 wtime-aot.

| Build flags | Target | Libraries |
| --- | --- | --- |
| Default or `--backend aarch64` | Linux x64 or ARM64 | `libwtime_c_api.so`, `libwtime_c_api.a` |
| `--windows` | Windows x64 | `wtime_c_api.dll`, `wtime_c_api.dll.lib` (import), `wtime_c_api.lib` (static) |
| `--macos-objects`, optionally `--backend aarch64` | Intel Mac or Apple Silicon | `libwtime_c_api.dylib`, `libwtime_c_api.a` after [linking on the Mac](#windows-and-mac-command-line-tools) |

The [Goose linker](../src/aot/embedding_object.goose) reuses the linked
instruction stream, emitting assembler relocations for the writable context
and platform calls. Linux x64 uses GNU as and ar. Cross builds need LLVM
(`llvm-mc`, `llvm-ar` and, on Windows targets, `llvm-dlltool` and `lld-link`).
Windows static clients link kernel32, bcrypt, ntdll and ws2_32. The Windows adapter
preserves the nonvolatile SIMD registers and translates register and stack
arguments on calls in both directions. The desktop pool uses system
semaphores. Epoch interrupts can still enter from a second thread.

Run `python3 -B scripts/check_c_embedding.py build clients` after compiling `core.wat`, `command.wat` and `callback.wat` from `tests/fixtures/c-api` into `clients` with `wat2wasm`. Each client runs against both shared and static libraries. CI checks the public symbols, lifecycle, reentrancy, stale handles and command behavior.

## Component binary format

[Decoding](../src/component/binary.goose) and [static validation](../src/component/validation.goose) are separate operations. Use `wcomp::decode_and_validate` before using component declarations. The decoder owns the binary, records byte spans and stores nested components and type declarations in preorder. Follow `next` to skip a subtree. The validator keeps separate index spaces per scope and carries type information through imports, instances, aliases and re-exports. It checks aggregate types, resource origins, transitive borrows, core signatures, canonical options, memory widths and async payloads. The [encoder](../src/component/encode.goose) writes the decoded declarations and preserves custom data and embedded core module bytes.

| Component result | Matching calls |
| --- | ---: |
| Decode errors including category, message and offset | 13/13 |
| Static validation errors including message | 19/19 |
| Successful validation and outer section count | 52/52 |
| Byte-for-byte encodings after successful decode | 71/71 |

Before static validation, all 19 invalid cases passed the Goose checker. The end-to-end suite checks `wtime-component check` and `wtime-component inspect` on WIT, core modules and components with multiple declarations per section. These results cover the binary format and exclude linking, component execution, composition and WASI Preview 2 or 3 behavior.

## Component resources

The [resource table](../src/component/resource.goose) assigns nominal type IDs and tracks owners, borrows and outstanding loans. A transfer changes the handle while preserving the representation and payload. The caller can roll back a transfer on a failed operation. Use `with_borrow_scope` and `scoped_borrow` to release both direct loans and table entries on return, including error returns.

The embedding owns host payload storage and supplies a type tag and 64-bit key. After `drop_handle` removes an entry, pass its pending destructor to `invoke_dtor`. A host callback can then allocate or drop another handle. A guest destructor receives the representation as an i32 in the same Store. The [resource tests](../src/test_resources.goose) cover these paths in isolation, including execution of a [Wasm destructor](../tests/fixtures/component/destructor.wat).

## Component execution

The [linker](../src/component/linker.goose) stores host definitions and typed function signatures. Register top-level functions and resources in group zero. Use `linker_instance` for named interfaces. Each [instantiation](../src/component/instance.goose) needs a fresh `ComponentInstance` with its own empty `ComponentLinker` for bindings and `ResourceTable`. Instantiation copies the definitions, validates the bytes and resolves declarations in order. Only explicitly passed arguments are visible to nested instances. The top-level linker and exported interface lookups prefer exact names and then the highest compatible version of the requested kind.

For repeated instantiation, create a `ComponentPre` with a dedicated empty `Component` and `ComponentLinker` as backing storage. Call `prepare_component` once with an initialized Engine and the host definitions. This compiles every embedded core module and checks component imports without running guest code. The plan retains a copy of the linker. The same operations are available separately as `compile_component` and `prelink_component` if you need to inspect exports between them. Keep both backing objects alive and unchanged. Call `instantiate_prepared` with the same Engine, a Store and a fresh instance. Core addresses, canonical adapters and start functions are resolved at instantiation. The plan does not pool live instances.

Use `call_interface` with an empty interface name for top-level functions. The caller supplies a callback for both instantiation and invocation. It receives the registered callback ID, any pending destructor, the arguments and an output slot. The [canonical adapters](../src/component/canonical.goose) cross core Store boundaries using reentrant guest calls, support scalar and resource arguments, and restore temporary loans on return. They also invoke guest or host destructors after removing the handle. The separate table helper `invoke_dtor` uses a core call without imports.

The [shared context API](../src/component/context.goose) links components compiled separately. Call `begin_context` on a fresh instance, then `instantiate_with_context` for each member. Use `define_instance_from` between members to import an earlier export by zero-based provider number. Each member starts with its own copy of the root host imports. The context keeps one resource table, so loans and guest destructor calls refer to the original provider. The most recent member supplies the default exports. A live context cannot be copied into a reusable plan or instantiated in another Store.

For trusted Linux x64 bundles, first build a `ContextImages` reservation. Use Store ID zero on a scratch instance and replay the same links with `plan_context_member`. Call `reserve_context` on the live instance before instantiating the first member. This keeps native frame addresses stable through guest starts. Interpreter contexts need no reservation. Use one execution mode throughout a context. Discard the context after a partially executed start fails.

`wtime-run file.wasm` accepts Preview 1 core modules and Preview 2 commands. The [Preview 2 adapter](../src/wasi/preview2.goose) invokes `wasi:cli/run`, shares the output stream resource across stdout, stderr and the streams interface, and unwinds on explicit exit. The [indirect adapter](../src/component/indirect.goose) checks guest pointers and alignment. The host can read a lifted byte list with `byte_contents` during the callback. That storage belongs to the instance and expires on return. The same call-scoped storage holds nested result fields. Indirect results support scalar payloads, lists, records, tuples, tagged cases and strings. The adapter calls the guest's `cabi_realloc` for nonempty buffers, checks the resulting alignment and bounds, and writes the pointer and length. The [list adapter](../src/component/canonical.goose) uses the element's aligned memory layout to lift nested records, tuples, lists, tagged payloads, strings and handles. The outgoing UDP packet list exercises a byte list and an optional socket address inside each record.

### Synchronous canonical calls

Use `get_typed_func` to check a parameter list and result type against an export before calling `invoke_component`. Supply the instance's type IDs for structured values. An export that needs more than 16 flat arguments receives a pointer to an aligned tuple in guest memory. A guest calling an imported function uses the same layout for its spilled arguments. For results wider than one core value, a lifted guest returns a pointer and a lowered import receives a trailing output pointer. The adapter copies the result before calling the guest's post-return function. Both post-return and allocation prevent calls back into host imports.

The same clients forward a `future<u32>` and a `stream<u32>` through a host callback. Each instance has its own sequence of async handles. [Channel creation and lookup](../src/component/channels.goose) default to `HOST_CONTEXT_SCOPE` for host callers. Pass an explicit component scope to work with guest handles. The host starts with reader 1 and writer 2. The callback receives reader 3 and the caller receives reader 4. Each move invalidates the previous reader and preserves the writer, including when both available handle slots are in use.

The [future and stream payload tests](../scripts/canonical_inputs.py) send a pair of integers, a string, a byte list and an optional string. Each guest overwrites the source memory after writing. Half the guests read immediately. The others start the read before the write, then poll a waitable set. Only the original read supplies a guest allocator. Each guest runs twice and checks the original value. The Goose client also checks that the queues and temporary storage are empty after each call.

[Queued futures](../src/component/future_values.goose) keep scalars inline. They copy nested values and byte ranges into storage that survives a return from the writer. Moving a queued value between futures preserves its offsets. The host checks cancel the first of two strings, forward the second and recover it after reusing the original buffer. Guest calls use the allocator and string encoding from the read, including when delivery finishes during a poll. [Low-level Store reads](../src/component/waitables.goose) without a guest allocator support fixed layouts. Guest-to-guest streams also retain aggregate values in these arenas. A failed lift rolls back the full batch. A delayed read uses its original allocator for just the prefix announced in its event. The [aggregate client](../src/test_aggregate.goose) checks cancellation, interleaved streams, a future that survives compaction and an invalid second string. The client also checks nested owned resources, readable endpoints and cloned error contexts. A failed transfer unwinds earlier fields. A blocked write retains its moves until acceptance or cancellation. Closing a reader releases unread values, including values held by a nested future. Borrowed handles cannot be queued.

On Linux x64 the [command runner](../src/wtime_run.goose) validates raw components and compiles their core modules into a single in-memory native plan. This needs no disk cache or temporary bundle. The direct bootstrap executable still uses the interpreter. This change applies to component commands, leaving HTTP serving and raw Preview 1 commands unchanged. External native images still require explicit trust.

The runner selects the execution path before linking, running any start function or producing output. A valid module that exceeds the compiler’s current capabilities, such as a function type with 65 arguments, makes the whole component use the interpreter. The runner continues checking later modules for hard errors, including the native limit of 65 memories. A link error or trap never restarts execution. Explicit requests for native images, a cache or Spectre mitigations still require successful native compilation.

Run the [component command tests](../scripts/check_component_commands.py) to compare raw and precompiled commands with the recorded outputs.


The [stream tests](../src/test_preview2.goose) check that writes consume permits, excess requests trap and a 70,000-byte blocking zero-fill reaches stdout intact. The [file-backed checks](../src/test_preview2_files.goose) also verify the full 70,000-byte file and the request limit. On Linux x64, the [host imports](../src/wasi/linux/stdio.goose) support standard stream readiness, terminal detection and reads of up to 64 KiB. Polling combines timers and standard streams and preserves duplicate indices. The host checks output readiness before granting a 64 KiB permit. A write can still block if less capacity is available. The [bootstrap variant](../src/wasi/stdio.goose) reports inherited stdin readiness as unavailable. Both hosts support buffered input.

The [random interfaces](../src/wasi/random.goose) use the Store's WASI random source. The insecure byte and word calls share a separate sequence, and repeated `insecure-seed` calls return one cached pair per Store. The [embedding tests](../src/test_preview2_random.goose) run two binaries captured by the TLS host tests at `2fe6f48`. The inputs in [tests/fixtures/wasi](../tests/fixtures/wasi) are the original bytes from the following two tests.

### Preview 2 files on Linux x64

The [filesystem adapter](../src/wasi/filesystem.goose) serves `wasi:filesystem/types` and `wasi:filesystem/preopens` for component commands. Supply `--dir HOST::GUEST` or `--ro-dir HOST::GUEST` before the module. Omitting `::GUEST` preserves the host path as the mount name. No directories are preopened by default. The [build script](../scripts/build.py) links [private descriptor operations](../src/aot/support/runner.goose) into the Linux x64 runner with a temporary Goose compiler. The public compiler omits that library. The direct bootstrap artifact has no directory handles.

Each mount pins a directory. Relative opens use Linux `openat2` with `RESOLVE_BENEATH` and `RESOLVE_NO_MAGICLINKS`. Path mutations resolve the parent before operating on its final entry, including both sides of rename. Timestamp changes use `utimensat` with `AT_EMPTY_PATH` (Linux 5.8 or newer) on a pinned descriptor. File and directory streams retain independent descriptors.

### Preview 2 sockets on Linux x64

The [socket adapter](../src/wasi/sockets.goose) denies network access by default. Use `build/wtime-run --allow-loopback app.wasm` for loopback traffic. The broader `--allow-net` grant allows arbitrary IP destinations and binds. Name lookup handles numeric addresses and `localhost` directly. The [Goose resolver](../src/wasi/resolver.goose) checks the network grant before reading `/etc/hosts` or querying the nameservers in `/etc/resolv.conf`. An HTTP host grant permits lookup for that name. Sending still requires the configured port. The default socket quota is 64 per context. Streams and socket pollables retain their socket until the last handle drops.

The [Linux host](../src/aot/support/runner.goose) uses nonblocking sockets. The [stream adapter](../src/wasi/socket_io.goose) buffers up to 64 KiB of pending TCP output per socket. Socket readiness, timers and standard streams share the Preview 2 poll list. Blocking TCP reads and writes have a 30-second limit. The bootstrap executable lacks the native socket imports.

Run `python3 -B scripts/test.py` for the [resolver fixture](../src/test_resolver.goose).
Preview 2 streams and pollables, Preview 3 socket lookups and outgoing HTTP
sends can all wait for DNS without blocking unrelated requests. Each lookup
keeps its own socket, question, deadline and partial response. A Store allows
up to 64 concurrent lookups, subject to its socket limit. The last owner
closes the socket and frees its slot. Reading local files can still block.

[Preview 2](../src/test_preview2_network.goose) starts two lookups, drops
a stream with a live pollable and checks progress on the other stream.
[Preview 3](../scripts/check_wasip3.py) cancels while waiting for UDP and
after the first byte of a TCP length prefix, then resolves another name in
the same slot and completes an HTTP request.

On Linux the [name service](../src/wasi/name_service.goose) follows the
[`hosts` entry in nsswitch.conf](https://www.man7.org/linux/man-pages/man5/nsswitch.conf.5.html).
It supports `files`, `resolve` and `dns` with status-specific return and
continue actions. For [nss-resolve](https://www.freedesktop.org/software/systemd/man/latest/nss-resolve.html)
the host sends a Varlink request to the fixed systemd-resolved socket,
following [the systemd client](https://github.com/systemd/systemd/blob/main/src/nss-resolve/nss-resolve.c).
Other providers are treated as unavailable. No native NSS plugins are loaded.

DNS uses connected UDP and retries a matching truncated response over TCP to the same server. Both address families and their retries share one second per nameserver, with at most three nameservers and 32 addresses. The loopback test checks the TCP query, split and incomplete responses, a stalled length prefix, and a mismatched UDP question. The last `search` or `domain` directive in `/etc/resolv.conf` supplies up to 32 suffixes. The resolver tries the bare name first when it contains at least `ndots` dots (default 1, capped at 15). A trailing dot always suppresses expansion. Negative answers advance to the next candidate. The entire lookup shares a three-second cap and any earlier caller deadline. The loopback fixture checks the order of ten candidates, including the fallback after two negative suffixes.

### Interpreter bulk operations

Reads from private sparse memory look up each page once. Missing pages
supply zeros without allocating storage. Flat memory reads use aligned
words between the first and last partial words. Shared and mapped memory
keep their existing access paths.

The interpreter checks both ranges before copying table entries, including
overlapping entries reached through different imports. The last table in
storage grows in place. When a table must move, the runtime reserves up to
twice its old length so tables that grow in turn can reuse storage. Only
live slots count toward the guest limit or keep objects alive. Each grow
uses its own initializer, including when it occupies reserved slots.
Rollback preserves the growth and reservations of imported tables.

### Runner fuel and deadlines

The meter tracks one small helper that returns an i32 and distinguishes the cost of a possible effect from the cost of computing a result. A comparison can fuse with a branch. A discarded load still executes and can only lose its charge when it is a constant in-bounds access to unshared, locally defined memory. In small modules the metered x64 compiler can call a leaf directly when the slot is fixed, the table is private and untouched, and the declared type matches. The interpreter checks the actual slot and target before skipping the leaf’s entry charge. Dynamic calls still pay for dispatch and for the selected function. In an incremental build, adding a table write in the start function forces the indirect caller to recompile. When the resolved call was the last direct call to the original target, the target also needs a different return address layout and only the other leaf can be reused. Keeping a direct call in the initializer preserves both leaf layouts. The comparison checks one and two reused bodies respectively, identical bytes to a clean build and the updated result on both hosts.

### Optional system TLS on Linux

```sh
python3 -B scripts/build.py --system-tls --target wtime-run --out-dir build/tls
build/tls/wtime-run --allow-loopback --tls-ca-cert ca.pem fetch.wasm
build/tls/wtime-run serve --addr 127.0.0.1:8443 --tls-cert chain.pem --tls-key key.pem server.wasm
```

The [private host linker](../src/aot/support/tls.goose) binds a fixed list
of functions from `libssl.so.3` and `libcrypto.so.3` in the runner. Guest
imports cannot select an arbitrary symbol, call the provider or access an
SSL handle. The public compiler, core runtime, C ABI and generated modules
keep their existing linkage. Keep the system libraries, provider settings,
server credentials and host environment under operator control.

TLS 1.2 and 1.3 use [DNS or IP identity checks](https://docs.openssl.org/3.5/man3/SSL_set1_host/)
and [ALPN](https://docs.openssl.org/3.0/man3/SSL_CTX_set_alpn_select_cb/) for
HTTP/2 or HTTP/1.1. Only DNS names are sent as SNI. The listener owns the
encrypted connection. It relays bounded records to request workers over
a socket pair, retaining the TLS session across keep-alive requests. If
a guest aborts a committed, close-delimited response, the host skips
`close_notify` so clients can detect the truncation.

Outgoing requests can reuse an HTTP/2 session in one Preview 2 or Preview 3
context. Cancelling one stream queues a reset and immediately tries to
send it. The [connection pool](../src/wasi/https_pool.goose) keeps incomplete
frames, compression tables and [pending write lengths](https://docs.openssl.org/3.5/man3/SSL_write/)
across polls. Each context holds at most 64 origins. The client buffers a
message within the configured HTTP limits. It does not share sessions
between tenants or automatically replay requests after GOAWAY.

### Preview 2 HTTP on Linux x64

The [HTTP linker](../src/wasi/http_types.goose) registers the 52 functions of `wasi:http/types` and `wasi:http/outgoing-handler` at 0.2.0. The [client](../src/wasi/http_client.goose) defaults to denied access. It supports the socket grants above, plus exact host and optional port grants from `wwasi::allow_http_host`. The default limits per context are 64 active requests, 256 fields per header section, 64 KiB of headers and 16 MiB per body.

The client drives nonblocking transfers when the guest gets a future or polls it. Each Preview 2 context keeps up to eight idle HTTP connections per origin, 64 total, for up to 30 seconds. A connection with unread bytes, a closed peer, an EOF-delimited response or a CONNECT tunnel cannot return to the pool. After a reused connection fails before the first response byte, the client can retry once on a fresh connection for GET, HEAD, OPTIONS, PUT, DELETE and TRACE. Method names are case-sensitive. Request options can shorten the host's connect and I/O deadlines.

Run a handler with `build/wtime-run serve --addr 127.0.0.1:8080 --no-http2 tests/fixtures/wasi/http-incoming.wasm`. The [listener](../src/wasi/http_server.goose) polls up to 64 clients by default and creates a fresh Store for each request. It can read a second request from bytes already buffered on a connection. HTTP/1.1 connections stay open for up to 100 requests with a two-second idle timeout. HTTP/1.0 connections close after one response. Embedders can pass `HttpServerConfig` to `serve_http_with_options` to change those limits. The [embedding API](../src/wasi/http_handler.goose) also accepts an in-memory request. Use `wwasi::each_header` to iterate the response fields and trailers.

| Original guest | Verified behavior |
| --- | --- |
| `http-missing.wasm` | The embedding rejects a missing interface even with a zero request cap. The CLI reports a missing handler export. A modified `http-limits.wasm` still exports its handler and both CLIs reject the missing clock interface before accepting a request. |
| `http-incoming.wasm` | Embedded POST returned 201, `x-handled: aot` and `/echo?v=4\|payload-123`. The CLI served GET and POST and rejected conflicting length and transfer coding. |
| `http-outgoing.wasm` | The [Goose test](../src/test_preview2_http.goose) exercised header validation, default deny, loopback and exact port grants, fixed and chunked responses, trailers and protocol error 35. |
| `http-command.wasm` | Both CLIs ran the timer and HTTP command and printed `async-ok-0`. The [single-threaded embedding](#cooperative-preview-2-component-calls) also ran four Stores concurrently and checked their outputs and live resources. |
| `http-server.wasm` | Both CLIs handled HEAD and status 204 without body bytes, exchanged request and response trailers and rejected missing or duplicate Host headers. The embedding test accepted 270 custom headers with a 300-header quota. The embedding ran all six requests with exactly four context creations. Both Host errors were rejected before the context factory ran. |
| `http-keep.wasm` | Four sequential exchanges on a persistent connection, a partial POST alongside a second client, pipelined requests, interim 100 responses and unsupported expectations. The embedding test interleaves four clients under a two-request cap, drains eight responses, and rejects an oversized POST before sending 100 Continue. |
| `http-old.wasm`, `http-info.wasm` | HTTP/1.0 suppresses chunking and trailers. A lone 103 from the handler returns 500 and closes the connection. |
| `http-client.wasm` | Six requests on one outbound connection, reconnect after EOF, one retry for GET, no retry after partial response or lowercase get, and a CONNECT tunnel excluded from reuse. |
| `http-options.wasm` | Early hints, outgoing trailers, write and read timeouts, an aborted body and a one-request quota released before the future is dropped. Both outbound fixtures check for leaked handles and payloads. |
| `http-sse.wasm` | HTTP/1.1 delivers two events separately, returns a trailer and reuses the connection. HTTP/1.0 sends two unframed events and closes. Both paths check the original 120 ms minimum gap for a 240 ms guest wait. |
| `http-framing.wasm` | The CLI checks eight responses byte for byte, including aborted bodies, trailers and HEAD errors. The embedding test sets a 16-byte limit and checks the guest’s diagnostics for write permits, flush, finish and blocking splice. After six bytes have been written, the splice transfers ten bytes and leaves six readable. |
| `http-framing.wasm` pooling | Withhold the POST body after the first response chunk. A concurrent GET needs two more core instances. Both CLIs return 500 at limits 2 and 3, 200 at 4 and 200 after releasing the first request. Also check a single request with a limit of 1 and with the default pool. |
| `http-framing.wasm` context errors | The first request splices ten bytes under a 16-byte body limit. Context creation fails on the next HEAD and GET. Both return 500 with matching error metrics. Only GET has a body. The next request splices all 16 bytes with the original limit restored. |
| `http-framing.wasm` uploads | The guest discards 128 KiB to read trailers and reuses the connection. In a separate request it responds after the first 8 KiB. A second client completes before the upload resumes. The embedding test checks that the first handler then sees all 90,112 bytes and a late trailer. A trickle upload tests the cumulative 250 ms read deadline. |
| `http-hash.wasm` | With 128 KiB of guest memory, hash 256 KiB delivered in 32 chunks. Compare the length, FNV-1a digest and trailer flag within the original ten-second socket timeout and repeat on the same connection using a fixed-length body. A 4 KiB quota rejects a single oversized chunk and a pair of individually smaller chunks. Two additional cases with a 30,000-byte chunk check that unread data does not turn a 413 into a TCP reset. |
| `http-multi.wasm` | 64 clients each send a GET and a POST on one connection. Four workers serve 128 requests under a shared cap. The test checks one callback per request and the same worker ID for both requests on a connection. The workers called the context factory 128 times. |
| `http-metrics.wasm` | Eight concurrent requests on two workers return metrics for each exchange. With `http-limits.wasm` the tests also cover fuel and deadline errors, an 8,192-byte target and a global three-request cap across two workers. |
| `http-limits.wasm` | Both runners require 17 fuel units for a fast request and 100,017 for a 100,000-iteration loop. At 5,000 units the loop fails and the next request succeeds. An 80 ms deadline interrupts an infinite loop. The same deadline interrupts a poll in the 220 ms fixture. The tests compare the responses and access logs, excluding elapsed time. |
| `http-drain.wasm`, `http-cancel.wasm` | With one idle connection and one active request, SIGTERM closes the idle connection. A 220 ms delay completes within the five-second grace period. A 120 ms deadline stops the 1.5-second handler. |

Enable pooling with `--pooling` (limit 1,000) or `--pooling-max-instances N` (positive 32-bit integer). In an embedding, set `HttpServerConfig.pooling_max_instances` to a nonzero limit. Each request reserves one Store and the core instances, memories and tables counted during prelinking. All workers share the [pool](../src/wasi/pool.goose). A request that cannot obtain capacity returns 500 and the listener returns capacity after reaping each handler.

Import `wasi.http_server` and `wasi.http_workers` to call `serve_http_with_metrics` on an existing listener or `http_listen_with_metrics` to bind one. Both accept the same arguments as their counterparts plus an `HttpRequestMetrics` callback. The calling process delivers callbacks serially. Copy borrowed text fields before returning if you need to keep them. Durations use nanoseconds and an empty error field indicates no diagnostic.

Use `serve_wasi_http_fallible` or `http_listen_fallible` to supply a context factory followed by the metrics callback. The factory receives fresh request settings as `Preview2&` and an argument and environment buffer as `wrt::Store&`. It can change HTTP and socket limits, configure network access, add directory mounts and call `wasi_add_arg` or `wasi_add_env`. The server copies these settings into the request process. A `ComponentError` from the factory closes the connection with status 500 without starting the guest. The listener releases its copies of directory descriptors on both success and failure. Each worker process has its own copy of any state captured by the factory. Use the coordinator’s metrics callback to maintain shared totals.

The [upload decoder](../src/wasi/http_upload.goose) reads at most 8 KiB at a time and reuses the decoded buffer after consumption. Byte limits include bytes the handler has already read or discarded.

### Cooperative Preview 2 component calls

The [scheduler](../src/component/tasks.goose) can run synchronous lifts alongside asynchronous calls in the interpreter and Linux x64 native Store. Use `wcomp::poll_sync_interface` for one outstanding call per Store. A nonnegative return time means the host is still waiting. Poll again at that deadline with the same Store and instance. The host can set `result.pending` and return a token in `result.bits`. The next callback receives the token and the original arguments. The guest sees the completed value only after the callback succeeds.

The [four-Store example](../src/test_preview2_concurrent.goose) prepares one component and uses `wwasi::copy_preview2_types` to share its linker's type identities. Each Store gets separate grants, streams, limits and live resources. `wcomp::run_concurrent` polls all four on one thread. Preview 2 checks descriptors every millisecond while waiting and sleeps up to ten milliseconds for timers, subject to the epoch deadline. For a native lift, [the Store](../src/wasi/store_machine.goose) keeps the guest stack and active continuation chain in that instance while a host import is pending. The poller returns to the host before writing any guest result. On completion it validates the results, copies pending memory changes and resumes the same stack. On cancellation it unwinds the stack through the host error path. Poll through completion or cancel and poll once more before releasing the instance. Arbitrary blocking host calls and nested lifts cannot yield through this API.

### Preview 2 HTTP response flushes

On Linux x64 an attached HTTP/1.x response can have one partially sent frame. The [sender](../src/wasi/http_send.goose) remembers the next wire byte and the original write deadline. Subsequent flushes coalesce. A poll, a permit check or a blocking upload read advances the send. The next write permit stays at zero until the socket accepts the entire frame. Framed bytes count toward the guest’s quota even during a partial send. A handler that immediately finishes can still send one fixed-length response.

- With a full socket and a 16-byte quota, a 10-byte write withholds readiness through 32 flushes and then grants six bytes. A separate 64 KiB write forces a partial send. The reader checks both chunks byte for byte. Previously the host returned a six-byte permit before draining the first chunk.
- A client withholds its last two upload bytes until it receives the first 64 KiB response chunk. Previously the read timed out after five seconds with no response bytes. Both directions now complete.
- When the client never reads, a 500 ms deadline wakes the writer with a stream error. The test allows three seconds for the process to exit.

## WASI Preview 3 and asynchronous component calls

The command runner selects Preview 3 when a component exports a compatible `wasi:cli/run@0.3.0` instance or imports a Preview 3 WASI interface without exporting a Preview 2 command. It looks up the interface's `run` first and then a top-level `run`. It shares environment, terminal and exit handling with Preview 2. The random interfaces have separate rules for seed handling and request limits.

[Polling](../src/component/tasks.goose) keeps each invocation's interpreter frames or native stack in its Store and resumes after the timer import. Top-level asynchronous lifts and re-exported async host functions can use this scheduler. Direct calls wait inline. The CLI embedding test supplies buffered stdin. Inherited Preview 3 stdin still needs a direct guest test.

### Component Model async 0.3

The host can return a pending result from a cooperative lowered call. The adapter retains the lifted arguments and transfers until completion. The scheduler supports timers and explicit polling. The [waitable sets](../src/component/events.goose) queue read, write and subtask events in delivery order. Use `schedule_subtask` and `poll_subtasks` for independent host children. Each turn polls eligible children once. Retained tuple and string results survive arena compaction until taken or dropped. The guest can cancel or drop a subtask handle in its own scope. Generated async lowers still run to completion or park their caller. They do not independently schedule a child. A polled callback can return YIELD or WAIT and release its guest stack until the next poll. Polls without an event do not count against the 65,536 callback step limit. The [chain client](../src/test_chains.goose) parks nested canonical calls at a pending host import. The synchronous chain returns 35 after three pending host calls. The callback chain returns 127 after two pending calls and a callback yield. Each case checks cancellation and failure followed by a successful retry on the same Store. These cases cover separate core instances. Reentry into the same busy native module and independent network progress are outside this comparison.

The host and guest channel checks run in the same client. They exercise overlapping capacity-three and capacity-six byte streams, a zero-capacity handoff, cancellation before and after read delivery, writer wakeups, reader drop, a reserved future under full buffer pressure, rendezvous cancellation, and subtask state and result transitions. They require zero live handles, buffered items, retained bytes and queued events at the end. Guest reads and writes validate the requested range before blocking, staging a partial write or returning a dropped status. A unit future can block and deliver its event without a memory option. Guest writes stage one item on a full stream. Host byte writes can stage a slice and the completion event reports how much was accepted. Preview 3 streams reserve one slot for completion when space is available.

Host code can call `pull_items` on a buffered scalar stream after writing bytes. For a stream of owned resources, register a nonzero host callback ID with `stream_set_on_readable_drop` before using `push_owned`. Pass the same dispatcher to `close_stream`. It receives the undelivered values after the reader closes, including staged items. Registration after closure calls the dispatcher immediately with an empty slice while the writer exists. An accepted owner moves to a fresh table ID. A failed transfer restores the previous IDs and cancelling a blocked single-item write restores the staged ID. The API covers flat owned handles in local channels. Nested resource values and arbitrary host-produced records still need separate transfer handling.

On Linux x64 with memory views, `register_buffer_waker` retains a reactor waker until the next release of capacity. Use the returned token to cancel with `unregister_buffer_waker`. Zero means registration failed. `release_native` releases outstanding registrations. Interpreter-only users should call `release_buffer_wakers` before dropping an instance with pending registrations. The reactor test cancels one registration, closes both caller references and checks that only the second reactor receives one wakeup across two reads.

Preview 3 file streams use the Linux descriptor operations from Preview 2. Reads and writes progress on demand. A blocking system call can still delay other tasks. Unexercised file methods and exact error payloads remain unverified.

Polling accepts on reads and socket creation accounts for queued connections without a separate thread. A waiting socket can still delay other tasks. Independent progress under pressure, per-port allowlists, resolver behavior beyond the controlled cases and exact system error details remain open.

### Preview 3 HTTP client on Linux x64

The [HTTP client](../src/wasi/p3_http.goose) shares HTTP/1.x framing, pooling and deadlines with Preview 2. When constructing a request or response, the producer retains its writer. A local consumer can read the original stream and trailers independently. Its status future forwards a value or closure to the producer. Dropping an unconsumed message completes the producer and releases the readers.

### Preview 3 HTTP serving on Linux x64

The [listener](../src/wasi/http_server.goose) selects the Preview 3 linker for a compatible `wasi:http/handler@0.3.x` export. The [handler](../src/wasi/p3_http.goose) takes ownership of the response at `task.return`. A guest can keep running to write body chunks and trailers, then await the completion future. The transport omits the final chunk if an epoch deadline interrupts a committed response. An embedding can call [run_http_handler](../src/wasi/http_dispatch.goose) directly with request fields and trailers. The [direct checks](../src/test_p3_handler.goose) run five calls and verify channel cleanup and any retained guest handles.

At the drain deadline the listener half-closes the control channel. The interpreter checks for this event every 4,096 interpreter steps (including inside register loops) in request workers. It can unwind a CPU loop and send an HTTP 500 before the listener reaps the worker. After 100 ms the listener forcibly cancels any remaining handler, including one blocked in a host call. This extra interval can extend shutdown. General cooperative cancellation of host waits remains open.

### HTTP/2 protocol checks

### HTTP/2 client and Preview 3 embedding on Linux x64

The [client](../src/http2/client.goose) multiplexes requests on one connection.
An embedder supplies a nonblocking, connected socket for an origin that
explicitly uses HTTP/2 prior knowledge. The [socket driver](../src/wasi/h2_client.goose)
borrows the descriptor. The embedder closes it after draining writes.
A caller can send a short prefix of a body, retry when credit changes,
cancel a single request or finish with trailers. Consume fields and DATA
before the next poll. Return stream credit with `client_release` after
consuming DATA. Connection credit is independent of each reader.

For a Preview 3 guest, use [the two-Store example](../src/test_p3_h2_client.goose).
Keep one [P3H2Connection](../src/wasi/p3_h2_client.goose) per origin and
trust domain with a fresh, separate response arena. Use `preview3_h2c_call`
with `poll_interface`. Call `p3_h2_drive` for each participating Store
after polling its guest, including after cancellation. Call `p3_h2_poll`
on transport readiness, then drive the Stores to deliver their replies.
Use `h2_client_interest` and `client_deadline` to arm socket and timer
wakeups. Call `p3_h2_release` before dropping a Store with outstanding
sends. The guest needs the usual network grant. Requests for another
authority are rejected. The adapter buffers each guest message within
its host limits and supports cooperative sends only. The CLI continues
to use HTTP/1.x for plain HTTP. The [TLS host](#optional-system-tls-on-linux) also
negotiates HTTP/2 and pools HTTPS connections by origin.

### Plaintext HTTP/2 serving on Linux x64

By default, `wtime-run serve` accepts HTTP/1.x and the HTTP/2 prior-knowledge preface on the same port. Use `--no-http2` or set `HttpServerConfig.enable_http2` to false for an HTTP/1.x listener. An HTTP/2 [connection process](../src/wasi/h2_session.goose) owns the socket, HPACK tables and flow-control windows. Each admitted stream runs in a separate handler process. A [private channel](../src/wasi/h2_transport.goose) carries body requests, response chunks and trailers. The connection returns stream credit as the handler consumes data. The listener still owns overall admission and metrics.

Embedded servers can set `HttpServerConfig.http2` to configure the
maximum concurrent streams, receive windows, frame size and header list
size. [H2Config](../src/http2/config.goose) normalizes these limits before
the server advertises them. The Preview 2 header budget also applies.
Peer settings still govern outgoing frames. The embedded host test
sends an extension frame at the advertised limit, exceeds one stream's
window, checks that a connection ping succeeds, and then exceeds the
frame limit. The ALPN helper returns protocol names only.

The handler factory runs in each stream process. State mutated there does not propagate back to the listener. The same payload can use a separate empty final DATA frame and the timing of WINDOW_UPDATE can differ. Further work includes per-stream timeout behavior, shared embedding state, more protocol error cases and automatic request recovery after GOAWAY. The [native bundle checks](#running-trusted-native-core-modules-on-linux-x64) cover a separate Preview 3 server.

### Precompiled artifact metadata on Linux x64 and ARM64

The embedding selects the expected Store target independently of the input. ARM64 hashes the architecture name and uses `a64-neon-v1` for component fingerprints. The Linux x64 execution paths keep their existing x64 version and ISA requirements. The metadata reader never maps executable pages.

The x64 [Store compiler](../src/aot/store_compile.goose) accepts a final
`target` argument on `store_precompile` and `store_precompile_session`.
The default is `StoreTarget.LinuxX64`. Intel macOS and Windows use the same
SysV Store callbacks and position-independent ELF image. Each gets its
own engine version. The x64 compiler refuses ARM64 targets.

The [ARM64 Store compiler](../src/aot/a64_store.goose) emits a core
module image for Linux ARM64 or Apple Silicon. It shares the metadata and
ELF writer with x64. The virtual mappings are separated for hosts with
4, 16 or 64 KiB pages. Linux ARM64 executables and shared objects
also use 64 KiB segment alignment, with compact file offsets. The
[page layout check](../scripts/check_store_targets.py) verifies congruent
file and virtual addresses and separate virtual pages for each mapping
at all three page sizes. When installing serialized text, the
[Store loader](../src/wasi/store_machine.goose) aligns the start of the
executable range down to 16 KiB on Apple Silicon and 64 KiB on Linux ARM64.
Only zero padding may precede text in that range. The entry point and
read-only data keep their original addresses. The execution tests use the
runner's kernel page size.

Integers and function references use the general register bank.
Typed function references use the same stable Store descriptors as
plain funcref values, including in global initializers. Integers and floating-point or vector values use
independent banks of eight registers. Extra arguments go on the caller's
stack and extra results use the Store's temporary buffer. Inside the
module each frame holds its own operand stack. Definition entries precede their bodies so the reference host can
identify the function at a faulting PC. Code polls the Store interrupt word
on entry, at loop headers and at tail transfers. It checks the Store stack floor and touches
intervening stack pages for large frames.

A larger module exercises a tail call beyond function index 8,192, a
4,096-field struct and a conditional branch over more than 1 MiB of
generated code. If a forward branch exceeds its range the compiler emits
the module again, including its stack maps and debug ranges, using the
inverse condition followed by a full-range branch. Non-final continuation
types and casts targeting an indexed continuation remain outside this
comparison.

#### Linux ARM64 command-line tools

#### ARM64 Preview 1 commands

Cross-compile the Goose host on Linux x64 with
`python3 -B scripts/build.py --backend aarch64 --target wtime-wasi-run`.
Copy `build/wtime-wasi-run` and `build/wtime-wasi-run.host.elf` together
to Linux ARM64. This runner accepts raw Wasm and compiles it in process.
It uses the same ARM64 Store compiler with page-aligned file offsets for
direct mapping. Only the private linker used for the trusted host has
access to the native Store and directory handles. The host switches to the
guest stack for each call and resumes it after a WASI callback or memory
growth. A command with an epoch deadline has a separate timer thread.

The Linux ARM64 `wtime-run` host accepts raw commands and trusted
`.cwasm` files. Build it on Linux x64 and copy both `wtime-run` and
`wtime-run.host.elf` to the target. The previous compiler builds the
private linker. Only that linker supplies the host's atomic file writes.

```sh
python3 -B scripts/build.py --backend aarch64 --target wtime-run
build/wtime-run compile tests/fixtures/precompiled/p2.wasm -o build/p2.cwasm
build/wtime-run --allow-precompiled build/p2.cwasm
```

The Linux ARM64 runner shares the x64 listener, request worker and
disk cache implementation. Each cache key includes the target and
compiler build, and the loader checks the ELF machine before reuse.
The ARM64 Store compiler generates exception handlers and uses linked
tag IDs in the Store. The host retains exception records across calls in
64 KiB slabs. A catch marks the record that it ends with (`store_caught`), and
the next one takes its place, unless the guest or the host has a reference.
`check_exceptions.py` keeps, rethrows and drops records in random order.
`check_arm_runner.py` exchanges three exception commands
between both compilers and hosts. The third command holds
a managed object in a saved exception while allocating 64 MiB of arrays.
It checks both the saved payload and the last array after rethrowing.

The [ARM64 collector interface](../src/aot/a64_store_gc.goose) emits
typed struct and array operations, packed fields and the write barrier
for old objects that acquire young references. Return sites describe
live locals and operands to the Store. The bridge records the caller's
return PC before a direct import or an indirect call can re-enter the
Store. The collector walks the same stack maps as on x64, with a saved frame pointer
between the return address and the first saved register on ARM64. The
runner comparison checks eight linked GC components from both producers
with no fuel limit, at their exact budgets and one unit below. Native PC
offsets must agree for the same image on both hosts. Across different
compiler layouts only the offsets can differ. The host also loads trusted
continuation images. The callback saves both payload arguments across
a switch. Each suspended stack keeps its current Store pointer in the
last word below the stack top, including after a later invocation resumes it.
The [ARM64 continuation emitter](../src/aot/a64_store_cont.goose) and x64
share the same argument and result layout, including both halves of a vector.
The bridge passes the payload to the Store callback and reloads the
Store context on return.

On Linux ARM64 add `--continuations images/continuations --poll images/poll.elf`
to the command comparison. It checks 21 commands, including 11 full trap
backtraces and one uncaught exception with a process-specific address.
The metered guest checks cancellation during a nested import, collection
while suspended, stack limits and reuse by another Store. The test runs
directly and with signal recovery enabled. Recovery needs a native kernel
or full system emulation.

The ARM64 producer requests a refill through the Store callback when
a metered block costs more than the remaining slice. It retries the debit
after a successful refill and propagates the host status on cancellation
or exhaustion. The loop probe checks both producers at an exact budget
of 101 units, at 100 units and after cancellation. A 40-unit interval
pauses twice and a one-unit interval pauses 100 times.

On ARM64 the kernel stores epoll event data at offset 8. The private
runner converts each event to the 12-byte record used by the shared
reactor. The guard probe checks two ready descriptors and their 64-bit IDs.

On Linux ARM64 an embedder can enable `Store.native_signal_recovery`.
The private runner executes each native segment in a joined child with
its own signal handlers and alternate stack. The owner classifies faults
only inside a registered image. Sliced polling works with this mode.
ARM64 rejects protection keys. The child shares memory with the owner
and provides no tenant isolation.

#### Linux ARM64 C embedding

On Linux x64, cross-build the public C99 library and the separate scalar
library with the same bootstrap used for the runner.

The [private ARM64 linker](../src/c_api_arm_link.goose) exposes the 77
functions from [wtime.h](../include/wtime.h). A call saves the native ABI
registers and executes in the library's Goose context. Host callbacks can
reenter on the same thread. An epoch tick can interrupt active execution
from another thread. Each HTTP listener owns its own stacks and memories.
The public compiler cannot resolve these private pointer and thread imports.

The first command exchanges modules and snapshots between the two libraries.
Both the snapshot architecture tag and the module fingerprint incorporate
the target architecture. The second runs the original linked clients, live
HTTP, ownership, private configuration, scalar calls and command comparisons.
Only the private configuration test loads the library under `config/`.
Use an ARM64 kernel for the HTTP worker tests. QEMU user mode rejected
the worker clone call after starting both listeners.

#### Store metadata

The [Store metadata reader](../src/aot/serialized.goose) recognizes three generations of core module envelopes and version 1 component bundles. The Store ABI version is 5. The public cdylib interface has its own ABI version 8. The reader checks the engine version, config fingerprint, SHA-256 digest, lengths and entry boundaries. The [component check](../src/component/precompiled.goose) decodes and validates the component and compares each embedded Wasm module with its entry in depth-first order, including nested components.

The metadata checks never load native code. Matching metadata does not establish that an image is trusted or that the machine can execute its instructions.

### Running trusted native core modules on Linux x64

`wtime-run` detects native artifacts by content and refuses them by default. **Use `--allow-precompiled` only with artifacts produced by a trusted compiler.** The artifact runs native instructions with the privileges of the runner. WASI permission flags do not confine that code.

The [ELF reader](../src/aot/store_elf.goose) accepts the Store emitter's position-independent x64 layout. The [private runner](../src/aot/support/runner.goose) checks the CPU and operating system feature mask, maps the code read-only and executable, and calls `wt_store_get_desc`. The [ABI 5 reader](../src/aot/store_metadata.goose) reconstructs types, import declaration order and export signatures. The [Store host](../src/wasi/store_host.goose) links Preview 1 imports by name and type. Each [native callback](../src/aot/x64_store_host.goose) pauses the guest stack, calls the existing Goose WASI implementation and resumes the native trampoline. The public compiler does not link the private loader into guest programs.

### Restoring a prepared native instance

The [Goose snapshot API](../src/component/native_snapshot.goose) supports one trusted Linux x64 core image with host function imports, private memories, numeric globals and data segments. After a successful `bind_native`, call `capture_native_snapshot` on the idle instance and its Store with an empty `NativeSnapshot`. The snapshot owns copies of the memory contents and the context payload following the 256-byte ABI header. Keep it unchanged. You can release the source instance before restoring.

Use a fresh Store with the new host callbacks, map the same image with `native_modules`, then call `instantiate_native_prepared` in place of `bind_native`. It checks the SHA-256 of the native image, resolves imports again and allocates the saved extents under the destination Store’s limits. It skips the initializer and publishes the usual export handles. Release the instance and discard its Store after use or on a failed link. These local snapshots exclude imported resources other than functions, tables, managed heaps, tags, shared memory, continuations and dependent modules. The [C snapshot API](#c-linking-and-embedding) has separate wire support.

### Running trusted native component bundles

This compatibility check cannot authenticate a file. Use the same trust precautions as for native core modules. The [native component linker](../src/component/native.goose) maps each core image and gives each instance its own context and stack. Calls from native code to component imports pass through the existing canonical ABI. HTTP workers create fresh instances per request and release their mappings on completion.

The same comparison checks 25 Preview 2 command results, including the default, fuel and Spectre profiles, and serves the original Preview 3 handler with HTTP/2 disabled and enabled. A Node client runs three concurrent streams on a pooled server with two workers. The checks include HTTP/1.1, request echo, streamed output, a trailer, access logs and graceful shutdown.

The loader supports up to 65 memories with one-byte or 64 KiB pages per core instance. Each definition owns a descriptor at a stable Store address. Imports and re-exports share it, so growth respects the owner's maximum regardless of the caller's index. The loader mirrors up to 256 MiB per memory into the Goose Store at host boundaries. Copying all the memories can be expensive. A longer-term option is to let host adapters read the native mapping directly, which requires handling growth and re-entry in each adapter. Host callbacks park the active stack, including when a guest allocator runs inside an import. A core start function can call another instance and grow memory or a table before a later instance imports it.

The [native linker](../src/component/native.goose) interns recursion groups for every core image in the same engine before instantiation. It checks imports in declaration order against canonical types and current sizes. Functions can accept a subtype, mutable globals and table elements require matching types, and immutable globals can expose a wider type. Direct calls between core instances use ABI 5 function records. Managed references stay on the guest stack and can pass through shared global cells and tables.

The linker records the order of native instantiations and reserves each module's own context, tables and argument area. Cross-module calls and continuation switches use the published frame offsets. Guest stacks are 4 MiB each and shared across successive invocations. A call into a different instance while the caller waits occupies another stack. Re-entry into the same instance uses the parked stack. The linker bounds the number of stacks by potential host callbacks and the remaining component budget. If every stack is occupied a nested call can fail with `call stack exhausted`.

The [command comparison](../scripts/check_component_commands.py) appends modules to the Preview 2 output fixture. It covers an unused declaration with 24 tables, 90 empty instances, 60 instances each with a table and 60 each exporting a function. Earlier builds charged every instance the size of the largest declared module and reserved a separate stack for each. The tests execute the command after all modules have been instantiated and check its exact output and status for raw Wasm and trusted bundles from both compilers.

Each native component that uses GC gets one growable compacting heap. Its modules share the allocation cursor, current limit and type descriptors. Frames, descriptors and the usable heap share a 256 MiB budget. The separate virtual reservation includes unused alignment space for compressed references. The loader releases the heap at teardown. Exact function imports, async continuations and threads remain open.

For a compiler-free embedding, use [`deserialize_trusted_bundle`](../src/wasi/store_component.goose) with an initialized Engine and a fresh `PrecompiledBundle` backed by its own `waot::ComponentBundle` arena. The handle owns a copy of the input. Pass the same Engine, the handle, a fresh `ComponentPre`, a diagnostic buffer and optional `ComponentLimits` to `from_precompiled_bundle`. Then prelink the plan and instantiate it with fresh Stores. `serialize_precompiled_component` regenerates module envelopes and the body digest while retaining the validated producer identity. Treat the handle and plan as immutable after construction.

### Compiling Store images on Linux x64

```sh
build/wtime-run compile --fuel tests/fixtures/precompiled/p1.wasm -o build/hello.cwasm
build/wtime-run --allow-precompiled --fuel 14 build/hello.cwasm
# Expect hello-cwasm-p1 and exit status 7.
build/wtime-run compile tests/fixtures/precompiled/p2.wasm --output=build/command.cwasm
build/wtime-run --allow-precompiled build/command.cwasm
```

The [Store call adapters](../src/aot/store_calls.goose) translate between Store ABI 5 and the internal operand stack. They pass raw scalar and vector bits in registers and a spill area, dispatch host imports, and return trap status to the embedding. The compiler shares the interpreter’s block fuel estimates. The compiler checks separate limits of 16 million entries for the type section and for the combined signatures of imported and defined functions. Large call adapters check the stack before writing spills. A linked instance reserves enough space for a tail call by the widest peer in the instantiation plan. Calls from the component host through a flat buffer can use up to 64 KiB for arguments and results together. Native peers pass values directly and can exceed this buffer size.

The native initializer evaluates up to 4,096 instructions per constant expression. It handles wrapping i32 and i64 addition, subtraction and multiplication in globals, nested constructors and active segment offsets. Data segments check for overflow when adding the length. Table segments check the starting offset first, then compare the item count with the remaining space. [The comparison](../scripts/check_precompiled.py) runs seven examples and two overflow traps with both producers on both hosts.

The [native table emitter](../src/aot/store_tables.goose) supports active segments with constant offsets, passive function segments, `call_indirect`, get, set, size, growth, fill, copy, initialization and element drop. A passive segment stores function indices in the image. Each Store resolves them to its own ABI 5 function references and keeps a separate drop flag per segment. Copy checks both ranges before writing and handles overlapping spans even when imports alias. The scalar subset also supports `externref` tables containing nulls. Each frame reserves capacity in advance, up to 131,072 slots per growing table or its larger initial size. A table that is not exported and that no `table.grow` names keeps its initial size. The host limits total reserved capacity to ten million slots per frame. For [native array modules](#native-scalar-instructions-on-linux-x64), passive elements live in a per-instance buffer initialized once. The C interface supports [snapshotting tables of function and continuation references](#c-linking-and-embedding). Host payloads for non-null external references remain open.

Compile with `--epoch` or `--epoch-ms [N]` and run with `--allow-precompiled --epoch-ms N`. The optional compile-time value selects the profile. The run-time value sets the deadline. The comparison builds Preview 2 bundles with four flag forms on both compilers, checks that the Goose runner rejects the wrong profile, and tests both native core producers on both hosts. A nonterminating loop reports the same interruption and entry frame on both. The deadline watcher runs in the command process and signals a word shared by all native Store frames. Guest code checks it on function entry and loop iteration. Blocking host calls can delay interruption.

For native Linux x64 core commands, an epoch deadline does not notify a parked atomic wait. Supply a finite Wasm timeout or arrange for another worker to notify the address. An indefinite wait can block beyond `--epoch-ms`. The Store's explicit interrupt still wakes parked workers.

Previously, a 200 ms wait with `--epoch-ms 90` returned 0 at the epoch deadline with no notification. The [command host](../src/wasi/store_host.goose) now keeps the wait callback's interrupt pointer separate from the epoch timer. The wait returned 2 on both hosts for an imported memory in a child, an imported memory in the parent and a defined memory. The [thread comparison](../scripts/check_wasi_threads.py) repeats these checks with 300 ms waits and a 150 ms deadline. It also checks a real notification after the deadline and interruption of a busy child.

With `--spectre`, the x64 Store compiler emits `lfence` after memory bounds checks on the supported loads, stores, copies, fills and active data segments. On raw Wasm the runner compiles an image in memory, then executes it. Existing images still require `--allow-precompiled`. The tests check profile compatibility, fence emission and execution on a small fixture. They make no claim of complete mitigation coverage.

### Native Store cache on Linux x64

Use a dedicated directory that you control. The cache contains executable code and the host sets the directory permissions to `0700`. Keep it separate from guest preopens. Only use cache contents from a trusted source. Content digests detect corruption but do not authenticate the producer.

### Component composition

Use `--plug [IMPORT=]PATH` repeatedly with `wtime-run`, `serve`, `compose` or `compile`. Supply each consumer before its dependencies. The [composer](../src/component/compose.goose) matches the import sort and name, preferring exact names and then compatible interface versions. It embeds the original components in dependency order, shares unresolved imports, [remaps their types](../src/component/compose_types.goose) and re-exports the socket’s exports. It validates the wrapper before publishing it. The CLI currently limits the aggregate inputs to 64 MiB. The Goose library supports named graphs through `add_named_component`, `set_root`, `wire`, `plug` and `chain_interface`. Call `compose_plan` for the ordered component names and wrapper, or `compose_bytes` for just the wrapper. Dependency ties follow registration order. Validation checks even disconnected cycles before pruning unreachable nodes. The composition client also exercises renamed ports, missing exports, duplicate names, an unknown root, self-links and recovery after an invalid edge.

#### Staging release archives

Build the default tools and a separate host with `--system-tls` first. Use
the version reported by the built tools for the staging tag. Linux x64
requires `qemu-x86_64` with `openat2` support (CI uses 10.0.13).
The archive checker starts the
packaged compiler under Nehalem (x86-64-v2), compiles a minimal module
and runs its output there. This baseline applies to the compiler itself.
Guest compilation still defaults to the current host CPU. For Linux x64 run

```sh
python3 -B scripts/build.py --target wtime-run --system-tls --out-dir build/tls
python3 -B scripts/package_release.py --target x86_64-unknown-linux-gnu --tag v0.18.65 --tls-dir build/tls
python3 -B scripts/check_release_archives.py --target x86_64-unknown-linux-gnu --tag v0.18.65
```

The packager stages four tools, the C SDK and a SHA-256 manifest under
`dist/`. Only the runner uses the optional host TLS provider. Linux x64
includes the optional tier library with the compiler. Run the checker on
the target OS and architecture. It verifies checksums, extracts each
archive separately, loads the shared library and invokes each executable.
The Linux compiler includes its shell driver and still uses `/bin/sh` and
the system utilities described above. Neither command publishes a release.

The [release workflow](../.github/workflows/release.yml) runs the full CI
workflow for version tags. It checks that the tag matches the package
version and gathers five archives each for Linux x64 and ARM64, Intel
and ARM64 macOS and Windows x64. PR builds stage the same 25 files,
combined checksums and Homebrew formula without publishing. Only a
release run can publish the GitHub release and the two Linux images.
Start one by pushing the tag, or by running the workflow on `main` with
the new tag as its input. The second way creates the tag on the tested
commit, and fails if the tag exists or differs from the version in
`ci.yml`.
The formula requires OpenSSL 3 for the host. Windows consumers must
install a provider in the directory described above.

The [Dockerfile](../Dockerfile) builds the Linux runner from source
with the same pinned bootstrap pair. Build on Linux x64 with
`docker build -t wtime-run .` or `podman build --build-arg TARGETARCH=amd64 -t wtime-run .`.
Release builds supply the verified runner and license as a named build
context. [The container check](../scripts/check_container.sh) compares
the installed runner's hash to its archive, then runs the WASI I/O fixture
as UID 65532 with a read-only root filesystem and networking disabled.

#### Native Scriptw commands on Linux x64

Omit `--corpus` for two self-contained JavaScript cases covering arrays and live stdin.
The full comparison adds 41 Porffor and 17 batch inputs from Scriptw. It rebuilds each
WASI command from JavaScript and passes identical bytes to both x64 compilers. It runs
each standalone ELF before and after a cache lookup and runs the native Store image
with `wtime-run --allow-precompiled`. Both default and Spectre builds must match the
expected full stdout with no stderr and a successful exit. Live workloads allow the
recorded seed and result pairs. This checks WASI commands. The separate Store comparison
covers loading a linked Scriptw runtime and program into one Engine.

To compare native builds of the newer Goose Scriptw compiler, supply the
same compiler Wasm to both AOT tools. Set `--build` to a directory containing
the installed wtime-aot and wtime-run executables.

The check prints the compiler Wasm digest and compares CLI output and the
bytes generated for each program. The two native builds of Scriptw
0.2.0-preview.2 both reject the legacy `stdin` module import with exit 3.
The test records this as a matched diagnostic. It counts only the array
example and the 58 corpus programs as executed. Scriptw uses packed
memory32 slices for console output. The [process comparison](../scripts/check_aot_process.py)
also checks separate arguments, optional integer status results and a live
operand across calls. The [cache comparison](../scripts/check_aot_cache.py)
uses an inherited anonymous regular file at EOF as the input, as in
`scriptw precompile`. The launcher reopens the descriptor for each invocation
and caps the read at the checked module size.

#### Runner command line

The runner reserves only `serve`, `compile` and `compose` as subcommands. To run a module, pass its path directly. The Goose inspection commands moved to [wtime-component](../src/wtime_component.goose). All 18 initial comparisons for files named `run`, `check` or `inspect` differed on the previous runner. All 24 now match, including missing files, literal `--` and `--version` in guest arguments.

The same script compares 598 option combinations across the four commands. Before the mount changes, 92 differed because Goose opened directories while reading the options. One more differed on a missing `--addr` value. All 598 now match on status, stdout and the complete stderr. Another 38 checks cover error order, flags after the server input, invalid UTF-8, and directory mounts. The command checks its input format and trust before opening mounts. The server opens mounts before checking the component. On Linux a host path can contain arbitrary non-NUL bytes when the guest name after `::` is valid UTF-8.

The same comparison runs 42 additional input cases on Linux. Before sharing the CLI reader, 31 of the first 36 differed, including missing files, non-directory parents, symlink loops, long names and invalid composition inputs. The six other cases check regular files, symlinks, pipes, parent components and empty input. All 42 match status and both output streams. The private x64 runner takes explicit filesystem grants from the launcher. Only the standalone CLI takes bare guest arguments.

The Linux check also invokes `wtime-run.host.elf` directly with a grant limited to one directory. The path resolver and input reader share one page of host memory. With a 16 KiB read buffer the host failed while opening a file inside the grant. With 4 KiB reads, a command with a 16 KiB custom section runs and compiles. The test verifies mounts and output in the granted directory and rejection in its parent. The smaller buffer may increase the number of reads for large files.

### Desktop shutdown signals

A standalone Goose host on Windows or macOS can import `wasi.shutdown`
and `wasi.desktop_shutdown`. Keep one `ShutdownLoop` per process on its
owning thread. Call `shutdown_loop_open(owner)`, then register listeners
with `shutdown_install(owner.hub, token)`. Use the same flag, listener and
callback-error functions as on Linux. Call `shutdown_request(signal, notify)`
for synchronous delivery to one listener. During OS event dispatch use
`shutdown_loop_poll(owner, timeout_ms, notify)`. It returns 1 for a
notification, 0 for timeout and a negative code on error. Use -1 to wait
indefinitely. Each callback receives the hub and token and returns an
`i64` status. Later callbacks run even after a nonzero return.

The desktop owner drives dispatch. Unlike the Linux worker, it cannot
recover from a callback assertion. Use status returns for recoverable
errors. Drop listeners and finish using the hub before calling
`shutdown_loop_close(owner)`. A retained flag may outlive its listener.
Mac uses a kqueue for SIGINT and SIGTERM. Windows uses a console handler
with notification and drain events. Those handles stay valid through
process exit for in-flight callbacks. Windows DLLs cannot own the
process console handler.

Build the desktop test with `--target wtime-shutdown`. Run
`python3 -B scripts/check_shutdown.py --desktop images`
on the target, substituting the linked directory on Mac.
The [test program](../src/test_desktop_shutdown.goose) exercises
programmatic delivery, callbacks that install and remove listeners,
an error followed by a successful callback, flag ownership and a
second notification. The Mac check sends both signals. On Windows,
where CI can lack a console, it sets the handler's event directly.

### Linux shutdown signals

The [shutdown API](../src/wasi/shutdown.goose) uses a Linux x64 host built with memory views. Call `dispatch_shutdown_worker(notify)` at the start of the program and return when it handles a worker. Open a single `ShutdownHub` with `shutdown_open`. A second concurrent open returns -16. The owner installs SIGINT and SIGTERM handlers without changing its signal mask. The dispatcher unblocks the two signals on its own thread.

The private host linker adds 96 bytes of zero-initialized writable process state to the ELF when the embedding imports shutdown control and supports workers. Code and constants retain their separate permissions. The [signal handler](../src/aot/x64_process.goose) writes to a nonblocking eventfd. It can run on any unblocked thread without accessing a Store. The dispatcher drains that descriptor and calls Goose code. Multiple pending notifications can coalesce. The standalone server still uses its own signalfd.

`shutdown_install` accepts a callback token and an optional shared flag. A zero token selects flag-only notification. `shutdown_flag` returns an owned reference that can outlive the listener. Release each such reference with `shutdown_drop_flag`. `shutdown_trigger` targets one listener synchronously. A process signal sets every flag before calling the pending callbacks in registration order. Each callback runs once outside the registry lock and may install or drop listeners. Both signal delivery and `shutdown_trigger(signal)` use the callback supplied to `dispatch_shutdown_worker`. Keep callback data in shared storage until in-flight callbacks finish.

Drop each listener with `shutdown_drop`. Stop other users of the hub before calling `shutdown_close` on the opening thread. It joins the worker and restores each saved disposition only if the corresponding handler is still installed. Teardown unpublishes the eventfd and waits for in-flight writes before closing it. Coordinate other handler changes with installation and teardown because checking and replacing a Linux disposition takes two system calls.

### Linux socket reactor

The [reactor](../src/wasi/reactor.goose) supports Linux x64 hosts linked with memory views. Import `wasi.reactor` and call `wwasi::reactor_new()`. Check the returned status before using the handle. Pass a descriptor, a 64-bit token and an interest mask to `reactor_register`. TCP streams, listeners, UDP sockets and other pollable descriptors use the same API. All ones is reserved for wakeups. Change the mask or token with `reactor_reregister`. Empty interest disarms a watch while keeping the registration. Use `reactor_deregister` before closing a descriptor or `reactor_deregister_token` to remove every watch with a given token, even after the original descriptor closed.

`reactor_poll` clears the event list and returns its new length or a negative Linux error number. Timeouts use nanoseconds. Zero checks immediately and a negative timeout waits indefinitely. A waker obtained with `reactor_waker` can interrupt that wait from another worker. Repeated wakes coalesce. Each owner must retain its handle until its calls return. Use `reactor_clone` or `waker_clone` for independent ownership and pair each owned handle with `reactor_close` or `waker_close`. Wakers become inert when the last reactor closes.

### Desktop socket reactor

The [desktop backend](../src/wasi/tool/reactor_io.goose) uses the same
registration table and 64-bit tokens as Linux. It takes a snapshot of the
armed sockets, duplicates each socket for the duration of a poll, and
discards events for generations that have since been replaced. A private
socket pair interrupts `poll` on Mac and `WSAPoll` on Windows. Registry
changes rebuild the snapshot. An explicit wake returns control to the caller.
The duplicate handles add per-poll work and count against OS limits.

### WASI threads in core commands

The [ID allocator](../src/wasi/thread_ids.goose) wraps at 536870911 and skips IDs still in use. The embedding and cooperative scheduler check existing worker slots. The native command keeps an array of live IDs shared by parent and child Stores. It grows with concurrent spawns and releases IDs after a failed start or worker completion.

On Linux x64, `wtime-run` detects `wasi.thread-spawn` and checks the signature of `wasi_thread_start`. Use `--max-threads N` to change the default limit of 64 live children. Spawns beyond the limit return -1. Raw, cached and explicitly trusted precompiled commands use the same [native worker implementation](../src/wasi/command_threads.goose). Each child starts a separate Store with its own globals and fuel. Children share the imported memory mappings, atomic wait queue and Preview 1 descriptor table. A child can close or move a descriptor opened by its parent and vice versa.

A spawn waits for the child's start section to finish. A failed initialization returns -1 to the caller. A normal return joins descendants. A running worker's trap or `proc_exit` terminates the CLI process, including any blocked siblings. The [cooperative scheduler](../src/wasi/threads.goose) remains available for source commands without native worker support. It uses [parked stacks](../src/runtime/workers.goose) in one Store, so blocking host calls can delay all workers. The cooperative path retains completed instances and cannot spawn workers in start sections.

The [command comparison](../scripts/check_wasi_threads.py) runs 34 raw commands and their precompiled equivalents. It also checks two executions with the same cache directory. For source and each image producer, the parent blocks reading a pipe while the test checks for at least three tasks in `/proc`, supplies one byte and verifies successful completion. The cases include growth in both directions, separate shared imports, nested spawns, failed child initialization, slot reuse, exit, traps and timeouts. All four close and renumber comparisons initially failed with a copied descriptor table and pass with shared updates.

The [Goose embedding test](../src/test_wasi_joins.goose) ran 18 cases with unchanged guest code from all 13 tests. This includes both invalid entrypoints, an initializer rejecting the first spawn, two rejected starts, recovery under the child limit, isolated memory bindings and a child reading and closing a descriptor opened by the parent. The workers each invoked join through a child handle and the owner handle. Both returned before the parent released the workers, while two independent host joiners waited for both workers to finish. Each of the simultaneous join, trap, exit 0, exit 42 and low fuel scenarios passed 20 consecutive local runs.

Native addresses in parent backtraces vary by compiler. The current implementation copies the image at startup and serializes the descriptor table on file operations. A shared native table could avoid that work but would require a new lifetime and locking protocol across Stores.

#### Joining shared-memory workers from a Goose host

The Linux x64 [thread group](../src/wasi/thread_group.goose) uses the [memory view API](../src/runtime/memory_views.goose) with one or two shared memories. Build with the native memory view imports. Inside a view Store, call `with_wasi_threads` with the shared memory and a `WasiThreadsConfig`. The library defaults to 16 live children. Set `second` for another shared memory, or `has_child_fuel` and `child_fuel` for an independent budget per Store. The callback receives a borrowed `WasiThreadsCtx`. Keep all uses of it in this scope and join any additional host observers before returning. Scope exit joins outstanding children before releasing the registry. The registry reserves 400 bytes plus 32 bytes per slot, up to 4 GiB of virtual address space.

Call `dispatch_wasi_thread` before ordinary memory worker dispatch at process entry. Its callback receives the child context, thread ID and argument. Use `init_thread_store`, import the shared memory slots and link the guest. The [host adapter](../src/wasi/thread_host.goose) checks the selected module’s entrypoint in `register_wasi_threads` and routes spawn and Preview 1 calls through `dispatch_thread_host`. Call `thread_ready` after successful instantiation and before invoking `wasi_thread_start`. Returning before that acknowledgement rejects the spawn. The library counts successful spawns separately from live or starting children.

For a shared Preview 1 table, use `with_thread_files` with the owner’s `Preview1Files`. Install preopens before entering the scope and keep the owner and its names stable. Each dispatcher can use its own scratch table. Only close the owner's descriptors after scope exit. See the [embedding example](../src/test_wasi_joins.goose).

The first terminating event sets a shared word that the interpreter checks at execution boundaries and during atomic waits. An owner calling `join_all_threads` waits for all workers and receives the recorded error count. A worker calling it returns the current count immediately. `recorded_error(ctx,0)` returns the initiating failure, including up to 256 bytes of message. `take_termination` reports the reason once. A clean exit records no error. A Store can acknowledge cancellation with `store_reset_cancellation` and re-enter the guest, while the terminated group continues to reject new spawns.

## Binding generator

Run `build/wtime-bindgen tests/fixtures/wit/calc.wit -o build/calc.goose`. A WIT directory also works. The generator sorts package inputs and emits Goose declarations. The default destination is stdout. `--lang goose` selects the same output explicitly.

Goose programs can import [bindgen.api](../src/bindgen/api.goose). Use `generate_bindings` for source text, `generate_bindings_from_doc` for a parsed document or `generate_bindings_from_path` for a file or directory.

## Direct Goose interpreter host

On Linux x64, `wtime-goose` can compile a single-use guest with loops to a private native Store image after validation and import binding. It requires a zero-argument, void `_start`, one bounded unshared memory with 64 KiB pages and supported `goose` or `env` imports. The host can reserve up to 64 GiB of virtual address space for memory64 and commits pages on demand. Callbacks use bounds-checked memory access. File, environment and argument imports can reenter `goose.reserve` on the suspended guest stack. The host checks the returned pointer after any memory growth.

On a native trap, the interpreter can reconstruct the Wasm backtrace. It reuses recorded file, environment and clock results and suppresses writes already sent to stdout. After 65,536 recorded calls or 16 MiB of recorded data, the next external operation transfers execution back to the interpreter. Shared memories, relaxed SIMD and unsupported imports stay on the ordinary runtime. There is no new user-selectable execution mode.

[The import comparison](../scripts/check_goose_imports.py) checks file contents as well as output and exit status. Its memory32 and memory64 cases append to a file, read it back through a callback that grows memory, append again, then return, trap or exit. The memory64 callback writes above 4 GiB.

## WASI Preview 1

On Linux x64 the [command runner](../src/wtime_run.goose) validates a raw core module once and compiles supported commands into a native image in memory. It uses the same [Store host](../src/wasi/store_host.goose) as a trusted precompiled module. External images still require `--allow-precompiled`. The default source path uses the interpreter for imported entry functions and non-function imports other than shared memories. The interpreter also handles valid commands that the native compiler declines before execution. Selection happens before instantiation. An error in a start function cannot cause a retry. The cache and Spectre paths continue to require compilation.

After instantiation, `wwasi::wasi_attach_instance` binds the exported `memory` in the Store. An embedder can supply `wasi_add_env`, `wasi_stdin_bytes`, `wasi_deterministic_clock` and `wasi_deterministic_random`. The current Store holds one WASI context. Inherited stdin polling returns an event with `ENOSYS`. Captured input reports its remaining length or hangup. The system clock wait uses millisecond sleep slices.

### Native Preview 1 command runner

On Linux x64, [`wtime-wasi-run`](../src/wtime_wasi_run.goose) accepts a core Wasm command. It compiles the source in memory and calls `_start` with the native Store and the Preview 1 imports. The module path becomes the first guest argument. Use `--` before a path starting with a dash. The first `--` immediately after the path separates the module from guest arguments. Supply environment entries explicitly with `--env K=V`. The runner supports `--spectre`, `--fuel N` and `--epoch-ms N`. Components, threads and precompiled artifacts use `wtime-run`.

### Incremental directory reads

The [Linux directory reader](../src/wasi/directory.goose) reads up to 4 KiB at a time and skips the two dot entries. Preview 1 returns the original filename bytes. The embedding cursor and Preview 2 and 3 components replace invalid UTF-8 subsequences with U+FFFD. In the previous implementation a filename containing byte `ff` caused a Preview 2 error and a failed Preview 3 stream. Both now return the expected string.

Use `open_dir_cursor(files, id, cursor)` in [preview1_files.goose](../src/wasi/preview1_files.goose) to open an independent stream with the guest descriptor's read-directory rights. Pass the cursor by mutable reference to `read_batch(cursor, max_entries, max_bytes, entries, names)`. Each entry indexes the output name buffer with `start..end`. The two limits apply to the number of records and to the cumulative cost of 24 bytes plus the raw name length per record. The call stops after reaching either limit and returns EOF and a WASI errno. It closes the stream at EOF. Use `close_dir_cursor` to stop early. Each cursor has one owner. Concurrent users need separate cursors or external synchronization.

### Preview 1 files on Linux x64

On Linux x64, `wtime-wasi`, `wtime-wasi-run` and `wtime-run` accept `--dir HOST`. The two native command runners also support `--dir HOST::GUEST` and `--ro-dir HOST::GUEST`. They share the private file operations used by Preview 2. Guest file numbers are separate from host descriptors. A file opened for append keeps a separate OS append handle so positional writes can still overwrite existing data. The Preview 1 standalone tests expect `ENOTSUP` for timestamp changes on a symlink with following disabled. The native Preview 1 and Preview 2 hosts update the symlink itself in that case. The lifecycle test now verifies that its target keeps the original timestamp.

Embedders with the native imports can create a [`Preview1Files`](../src/wasi/preview1_files.goose) per Store. Call `p1_mount` for each host path and guest name, pass the table to `wasi_dispatch_files` for all callbacks, then call `p1_close_all` on teardown. The direct bootstrap host has only path operations, restricts directory mutations to direct children and returns `ENOSYS` for operations requiring file handles.

## Guest heap and explicit collection

Call `wrt::store_collect` to trace the Store. Live guest objects keep their slot and generation while the collector compacts their payloads. Reachable descriptor links, exception payloads, active frames, host callback arguments, saved continuations, element segments, tables and globals participate. A failed mark leaves the heap intact. The collector reuses retired slots with a new generation.

## Continuations at the host boundary

For callbacks that forward another invocation, use `invoke_func_with_outcome`. Return a `RunOutcome` whose result or payload range refers to the same Store's `last_results`. Use `stack_result` for callbacks that already consume arguments and put the results on the operand stack. A direct host call can forward a ready continuation with a matching tag, payload and resume signature. A guest call through a host import cannot capture the native callback frame. Exceptions can propagate to a guest handler. A nested invocation returns uncaught exceptions to its own caller.

The harness exercises repeated capture, rooting, cancellation, reset and collection over 64 cycles. `store_cancel` is cooperative. It takes effect on entry or between source instructions. The standalone bootstrap does not provide an asynchronous interrupt for a running register loop.

### Continuation budgets and unwinding

Call `wrt::continuation_bytes(store)` for the retained byte charge across live handles. A successful bind transfers the suspended body to the new handle. The old handle still owns its signature until collection. A failed bind preserves the ready handle. Resume checks the frame limit before taking the body. After that transfer, failure to restore local slots or labels consumes the handle. Throwing into a fresh continuation before its first instruction leaves the bound argument capacity charged until collection.

The p065 provider and consumer share a tag whose result is a struct reference. The harness checks a local of 13 and an operand of 99 on both sides of suspension. A wrong type, a foreign Store, cancellation and repeated frame limit failures leave the continuation available. The capture fails at a 595-byte limit. Separate cases check exception payloads, vector and reference locals, and collection with one live object while a host callback creates 17 more instances and calls a second guest.

The p120 switch preserves a local across a worker call. The function returns 9 with 18 or 19 fuel units and exhausts every smaller budget. A depth limit of two rejects the transfer. Capping retained bytes at 1,048 rejects the switch because the temporary charge exceeds the final charge. With only nine fuel units, fuel exhaustion takes precedence. The second fixture checks the entire 64 KiB memory of both Stores after cancellation, foreign resume and successful resume. A consumed handle traps until collection, after which the same reference produces a Host error.

The p024 fixtures also check overlapping branch results, loop parameters, branch table targets and catch order. In each of the six new capture cases a second resume traps. After releasing the root and collecting, both the continuation charge and the live GC payload fall to zero.

## Failed instantiation

Rollback charges one unit for each root, including scalar globals and direct host arguments, and one per pending reference before deduplication. Repeated references count each time, but the walk expands an object only once. Scalar fields and frame headers cost no additional work. Ordinary collection keeps its separate budgets for providers, registrations and marking.

Private allocations made before any possible escape can be discarded without scanning existing roots. Once an element has been written to an imported table or a start function has run, the runtime traces preexisting and host-visible roots before reclaiming the new instance. This preserves a function, continuation or tag reachable from the caller. A failed trace, a changed link or new host allocations during the callback can conservatively retain the instance. Imported memory and table writes and growth survive. Failed start backtraces retain function metadata independently of the reclaimed slots. Raw numeric function addresses are still local indices. Store-bound function references check ownership and generation.

A start function and a subsequent export each receive the configured fuel allowance. Reentrant guest invocations restore the caller's remaining fuel. A resumed worker continues with the remaining fuel from its previous slice.

## Automatic optimization

All Store callers use the same execution policy. The engine records loops, direct and indirect calls, bulk copies and branch tables while mapping control flow. On first invocation of a candidate it tries to lower the reachable guest functions to register bytecode and caches the result by function body. Numeric global reads and writes resolve the module's global index in the current instance on every access. This keeps shared imports and instance-local state distinct when reusing compiled code.

Register bytecode stores each `br_table` as a selector and inline destinations with the default last. The unsigned index selects one destination and copies results to the label registers. A loop branch jumps to the header. Forward branches share a list of fixups resolved at the matching end. Both execution loops treat the table as one operation, so a poll cannot resume inside its data.

Numeric results occupy consecutive registers in declaration order. Calls can write a whole result span directly into locals when the following assignments consume it in reverse order and no live operand aliases those locals. Other callers use temporary registers. All parameters, locals, results and temporaries must fit the 256-register frame. Reference results, vectors and typed multi-result blocks use the general interpreter.

Scalar producers can write directly into the next `local.set` or `local.tee` destination if no older operand aliases it. In loop-free functions, a nonparameter local read only to copy it to another local can share the destination register. The compiler scans back at most 256 instructions to the first definition. It stops at calls and conflicting accesses. Across a branch join it requires a fresh zero-initialized destination and checks that every intervening branch lands before the copy. A skipped definition then leaves the same zero in either slot. Inline loop regions keep their original local layout.

Register `call_indirect` reads the current table slot on every call. It checks bounds and null before entering a same-instance guest target with the expected type index. First use can compile the target without retaining a table binding. Host calls, other instances, nonidentical type indices and unsupported bodies return to the dispatcher at the pending instruction with its arguments and selector intact. The dispatcher applies normal type and subtype checks. Register lowering requires an empty operand stack below the arguments at every call that can take this exit.

An unsupported caller runs in the general interpreter. At an ordinary guest call it can enter register bytecode for an eligible callee and its direct callees, then resume the caller. Indirect calls and reference calls retain their normal target and type checks. A guest trap preserves prior writes and reports the register and interpreted frames in order. The dispatcher never retries an executed call.

This transition requires sufficient remaining stack, local, label and call-depth budgets. Fuel, execution budgets, active scheduling, counters and cursor stops keep nested calls on the general path. Unpolled nested calls enter the register loop directly, avoiding a host callback allocation per call.

Register calls account for local slots using the active frames. The register offset includes temporaries and gives a cheap upper bound. Near the limit the runtime walks saved return PCs to count the exact parameters and locals. The operand and label budgets still reserve space per possible frame.

A call-free loop with no parameters or results can use a local register region even when its function stays in the general interpreter. A bare loop may branch back to its own header. A loop inside a matching empty block can also exit to that block. Other destinations stay in the general interpreter.

A counted loop can pay its exact instruction fuel up front. The interpreter recognizes a countdown to zero and nonwrapping i32 increments toward a constant or an unchanged local. A signed comparison must stay in the nonnegative signed range. A loop that tests for inequality must reach its bound exactly, including when the compiler places the bound first. Unrolled loops can advance a separate pointer after the last access in each iteration.

The dispatcher has already paid for the opening instruction. Each iteration pays for the source body through the conditional branch. A bare loop pays one final end. A wrapped loop pays for the inner opener and both ends. The interpreter checks for unexpected counter, bound or pointer writes, earlier branches, trapping arithmetic and memory bounds before debiting fuel. Insufficient fuel, uncertain accesses, scheduling and separate execution budgets keep per-instruction execution. See [the counted sum](benchmarks.md#metered-interpreter-loops-in-v0189) for an exact boundary.

The compiler propagates memory requirements through recursive cycles and calls into previously compiled code. Each invocation checks the current binding. Register word loads and stores use the general interpreter’s checked 32-bit accessors for flat memory and words that cross a sparse page boundary. A successful access returns a compact status. Only a failed range check constructs the out-of-bounds diagnostic in the register interpreter.

For private sparse memory zero, the register loop keeps four resident page offsets indexed by the low two bits of the page number. A hit requires the full page number to match. Single and grouped reads and 32-bit stores check the guest range before using an offset. An absent page reads as zero and a zero store leaves it absent. An uninterrupted, aligned i32 sum with a checked range can walk each resident chunk directly and skip holes. Appending a page preserves offsets even if the backing allocation moves. The cache lives only for one register loop invocation, so growth, rollback and host re-entry cannot reuse stale offsets.

Individual and grouped sparse reads use the Goose standard library’s `binary::u32le`. The register loop inlines the checked word access so single loads also benefit from the library’s native word load. The Wasm decoder uses the same readers for 32-bit and 64-bit little-endian immediates after validating their lengths.

Register loads, stores and same-memory `memory.copy` can use private flat or sparse memory zero, including memory64. Copies validate both full ranges before writing. The runtime splits each 64 KiB copy interval at both source and destination page boundaries. It processes overlapping spans in copy order and uses an overlap-safe move within each span. A zero fill or a copy of all zeros leaves absent sparse pages unallocated. Within flat memory, aligned copies move whole words. Unaligned copies handle edge bytes in overlap order. For the middle they move whole words when the offsets match, or combine adjacent source words when the offsets differ. Private flat reads append complete words in little-endian order between the edge bytes. Both copies and fills keep cancellation checks at the original interval boundaries. Shared, synchronized or mapped memory and other Store memory indices use the general interpreter. Memory-independent code needs no binding. Register code can share a page lookup for a sequence of adjacent 32-bit loads when the complete range fits. It keeps individual instructions for branch targets, polling, page crossings and precise traps.

A conditional wrapper can run in registers even when its single direct callee cannot. The wrapper must have no loop, no linear memory access and no global writes before that call. Only this wrapper may restart from its original arguments. Register callers can use it when the operand stack below the call arguments is empty at each affected call site. On the slow path the engine reconstructs the callers' typed locals and control labels from saved return PCs and registers. When the slow callee returns, the dispatcher can reload the caller’s locals and results and resume at its register return address. That preserves prior writes and folded assignments without forcing an enclosing loop to stay in the interpreter. Polling disables this optimization. The [host tests](../src/test_hosts.goose) cover nested recovery, recursive slot limits and migration to sparse memory.

The general interpreter executes adjacent local copies in order with a single stack peak check. It groups consecutive parameterless, result-free blocks that share a stack height. It charges the original peak label count, then materializes only surviving labels before leaving the operand loop or entering another control construct. A branch table can consume a checked `i32.load` directly from a local address. If the load traps, the saved instruction is the load. Metered and observed execution retain the individual instructions.

For private sparse memory, the same loop can share a page lookup across adjacent 32-bit loads into locals or stores from locals. The engine caches run lengths of up to 255 words, allocating one byte per instruction on demand in functions with candidate runs. A run ends when the address local changes or is overwritten, the memory changes, or the offsets stop advancing by four. Each execution checks how many complete words fit in the current page and memory. Crossing words and missing pages that need allocation use the ordinary access path, preserving earlier writes and the exact faulting instruction.

The interpreter can also lower a self-contained loop inside a void block even when the enclosing function makes host calls. The loop must have scalar locals, no calls, no nested control constructs and no branch past the block. The [Store tests](../tests/fixtures/conformance/store_calls.wast) check early exits, a live operand below the block and the effects of stores before a trap. The [host tests](../src/test_hosts.goose) cover indirect dispatch, instance-local and imported globals, interruption and mixed call stacks.

For Linux x64, `build --backend x64 --cache DIR --baseline --incremental` saves relocatable function bodies in a checksummed snapshot. The compiler identity, build configuration and sections outside the code section must match. Goose validates the module on every artifact miss, relocates eligible unchanged bodies, and rebuilds the entry points and linker stubs. It uses a stable stack calling convention. When at least two functions need compilation, the compiler can split the work across the main thread and workers. The default enables parallel work at 128 KiB of input. Explicit `--jobs N` applies even to smaller inputs, subject to available processors and a maximum of 16 lanes. Each worker validates the complete input before emitting its assigned bodies. This adds startup cost. The main thread links in definition order and can regenerate unavailable worker output. Set `WTIME_AOT_TIMINGS=1` to see the lane count and the number of bodies actually linked from workers. The incremental comparison checks eight parallel builds and edits against cold serial output, including execution and traps. Managed GC, exceptions and host tail calls disable reuse. The V2 standalone snapshot stores each body’s read-only data, including aligned SIMD constants and jump tables. It rebases references to that data and resolves relative entries within the body before reuse. Store snapshots retain their existing format.

## Comparing performance

Pass a previous release directory containing `wtime-cli` and `wtime-aot` to `python3 -B scripts/compare.py DIRECTORY`. Use the same host and inputs for both builds. See `--help` for workload and repetition options.

### Profiling a Pen game on Linux x64

Use the same game directory and Pen executable for both runs. Build each library from the same **Pen-adapted** Wasm input with `--backend x64 --cdylib --target-cpu native --jobs 0`. Pen adapts guest imports and exports before passing the module to its external compiler. Capture the input at that boundary. Compiling the raw game file may leave Pen unable to find the required exports.

To include C compilation, give the profiler the adapted module and two or more compiler executables. Each compiler gets an empty cache. The profiler measures elapsed and CPU time, repeats the build, verifies that the artifact path and content match, then runs the resulting library.

The profiler compares the complete packet trees for 120 frames before collecting timings. It pins the benchmark to one CPU and alternates library order. The report keeps all rounds and library hashes. Linux `perf stat` counts user-space events for the entire Pen process, including startup and snapshots. Pen reports guest timing separately. Compare the same number of frames. A slower wall time with similar cycles can reflect scheduling delays.

With `--sample`, a separate run samples cycles at 3 kHz. The JSON maps hot instruction file offsets to sample counts for each library. Use `readelf -WS` to map the file offsets into the text section and `objdump -d -M intel` to inspect the surrounding instructions. Samples can land after the instruction that caused a stall. Confirm the suspected cost by changing one thing and repeating the packet and counter comparison.
